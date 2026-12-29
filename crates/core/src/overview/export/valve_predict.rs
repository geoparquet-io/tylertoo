//! `--valve-scope smooth|zoom` (#768): each tile's valve need, predicted
//! from the export scan, and the floors it puts on the tiles around it.
//! The need is the one the tile's own valve reads, decided per tile as the
//! encoder decides it: a point tile (every member a point) always takes the
//! drop valve, so its need is the share of its members to keep
//! ([`predict_drop_need`]) under either `--size-valve`; under `merge`, any
//! other tile's need is predicted from the gaps of its lines and polygons
//! ([`predict_need`]). The valve converts that gap floor to a target feature
//! count, then groups by place and similar values. A tile whose outlines
//! alone are too large has a third need, how small a piece of its polygons
//! may be ([`predict_piece_need`]). Each has its floor map ([`ValveFloors`]):
//! a point tile reads only drop floors, a tile it merges the other two.
//!
//! The export scan ([`super::scan_all_levels`]) already visits every row's
//! bbox and every tile it lands in. With `smooth` it also follows each
//! tile's own members in input order ([`Scan`]): a member count and whether
//! every member is a point, and once a tile holds 1,023 members the rows
//! they span and, under `merge`, from its 1,024th
//! member on, a half-octave histogram of each line or polygon member's gap
//! to the tile's previous member (the predictor's gap measure,
//! [`super::coalesce_valve::tile_gaps`]). A tile below that holds only its
//! count, as the scan's tile counts do; the rest is checked against the scan's memory budget
//! after every batch, and dropped with a warning when it is over
//! (`--valve-scope tile` from there on).
//!
//! After the scan each tile's need is predicted ([`Scan::predict`]):
//!
//! 1. Size: `count × (raw, gzipped) bytes a member` against the caps in
//!    force, the estimated fit `f`. The bytes a member come from a real
//!    encode of a sample of the tile's own members
//!    ([`super::valve_sample_bytes`]): the footer cannot price attributes
//!    the way MVT does (a value table deduplicated per tile, tags that gzip
//!    to nothing when a column is constant, nested columns written as JSON),
//!    and gzip ratios run 0.2 (Madagascar adm4, 53 columns) to 0.6. Every
//!    point tile and every tile with a histogram is priced by the 256 members the scan kept from
//!    its 1,024th on; those that puts near a cap, by its first 4,096 from
//!    its 1,023rd on. Only tiles estimated
//!    well over (`f < PREDICT_BELOW_FIT`)
//!    get a need: a false positive puts floors on its neighbours, a missed
//!    near-cap tile only skips a small step. A tile whose first sample prices
//!    nothing (most of its rows clip empty) gets a larger sample. If neither
//!    prices it, no need is predicted.
//! 2. Need: a point tile keeps `DROP_KEEP × f` of its members. The predicted
//!    merge floor targets a kept share of `0.8 × f^KEEP_EXP`.
//!    The need is one above the histogram's `1 − keep`
//!    quantile. [`super::coalesce_valve::joined_by_floor`] converts it to
//!    a count to save; gaps do not choose the actual merge groups. The piece
//!    floor is the least area whose polygons, joined, leave outlines and
//!    attributes that fit, by the areas of the sample's polygons.
//!
//! The floors ([`floors`]) are each tile's own need and its neighbours'
//! needs, faded by `1 / --valve-max-step` a ring, one rule for all three.
//! Every tile within reach starts from its floor before its first encode, a
//! tile that would fit on its own too: `merge_to_fit` unions the polygons
//! under its piece floor and starts its ladder at the merge floor, and a point
//! tile first keeps the share of its members its drop floor sets, by rank
//! (`kept_at_floor`). The size ladder after the floor
//! stays the backstop that holds the cap.
//!
//! Sharding: everything a tile's need depends on comes from its own
//! members, in input order, never from row positions or other tiles, and a
//! shard holds every row of the tiles in its range and of their neighbours
//! out to [`MAX_RINGS`]. So a shard computes the floors the full build
//! does for every tile it owns, whatever row groups it pruned. Rows go
//! by their input rows, which a shard keeps.

use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use rayon::prelude::*;

use super::coalesce_valve::{box_centre, gap_to_box, GAP_NONE};
use super::valve::{gzip_outline_share, AIM, DISSOLVE_FROM, TOO_MUCH_OUTLINE};
use super::{
    advertise, for_each_member_key, key_to_xy, member_tiles_bound, ExportOptions, RowBox,
    SizeValve, ValveScope,
};
use crate::tile::TileBounds;

/// Half-octave gap buckets, relative to the tile's pixel: bucket 8 starts at
/// one squared pixel (4096 per tile side), the last at 2^28 px².
pub(crate) const BUCKETS: usize = 64;
const BUCKET_OFFSET: f64 = 8.0;

/// A tile keeps a gap histogram once it holds this many members: bounds the
/// scan's memory at one histogram per this many memberships. A tile over a
/// cap holds tens of thousands; the few gaps it misses before crossing do
/// not move a quantile.
const HIST_MIN_MEMBERS: u64 = 1024;

/// Members in a tile's first price sample.
pub(crate) const PRICE_MEMBERS: usize = 256;

/// #768 predict: members in the larger price sample of a tile its first
/// one ([`PRICE_MEMBERS`]) puts near a cap.
pub(crate) const SAMPLE_MEMBERS: usize = 4096;

/// Predict a need only for tiles estimated below this fit.
const PREDICT_BELOW_FIT: f64 = 0.9;

/// Sample a tile's own bytes a member when its level's put it below this.
const CANDIDATE_FIT: f64 = 2.0;

/// Under drop, a point tile over its cap keeps `DROP_KEEP × fit` of its
/// members: a margin on the estimated fit, so most floored tiles fit on
/// their first encode.
const DROP_KEEP: f64 = 0.9;

/// A drop floor is `KEEP_ALL / share`, the share of a point tile's members
/// it keeps: a floor at or under this keeps them all, twice it keeps half.
/// Halving a floor one ring out (`--valve-max-step 2`) doubles the share.
pub(crate) const KEEP_ALL: u64 = 1 << 20;

/// `keep = 0.8 × fit^KEEP_EXP`: with the true first-encode fit, 1.0 under-
/// predicts NZ by 1.16× and Moldova by 1.5×; 1.2 is within 1.2× of both.
const KEEP_EXP: f64 = 1.2;

type Hist = Box<[u32; BUCKETS]>;

/// Raw and gzipped MVT bytes of one member.
pub(crate) type MemberBytes = (f64, f64);

/// What one member of a tile takes, by a sample of them.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct MemberCost {
    pub(crate) bytes: MemberBytes,
    /// The share of the raw bytes that is outlines.
    pub(crate) outline_share: f64,
    /// Its polygons by area ([`areas`]).
    pub(crate) areas: Areas,
    /// What joining leaves of its outlines, if they are too large.
    pub(crate) joined: Option<OutlinesLeft>,
}

/// What a union of a sample's polygons leaves of the outlines.
#[derive(Clone, Copy, Debug)]
pub(crate) struct OutlinesLeft {
    /// A share `s` of the polygons has `s` to this power of the outlines: half
    /// if a border costs by its length, less if corners are most of it.
    pub(crate) power: f64,
    /// The share left on the coarsest grid.
    pub(crate) coarser: f64,
}

/// Polygons by the octave of their area, from one square of 1/4096 of the
/// tile's side to all of the tile.
pub(crate) type Areas = [u16; 25];

/// The areas of a sample of a tile's members.
pub(super) fn areas(sample: &[super::Member], zoom: u8) -> Areas {
    let mut areas = Areas::default();
    for area in sample.iter().map(|m| geo::Area::unsigned_area(&m.geom)) {
        if area > 0.0 {
            // `as` takes what is smaller than a square for one.
            let octave = (libm::log2(area) - px2_log2(zoom)) as usize;
            areas[octave.min(24)] += 1;
        }
    }
    areas
}

/// The scan state of a tile from its member [`DENSE_FROM`] on; before that a
/// tile holds only its member count ([`Part::counts`]), so the predictor
/// costs a sparse tile what the scan's tile count does. Everything in it
/// depends only on the tile's own members, in input order, so a shard that
/// holds all of a tile's rows (any tile in its range) computes what a
/// monolithic build does, whatever rows around them it pruned.
#[cfg_attr(test, derive(PartialEq))]
struct Dense {
    /// Under merge, from the member that reaches [`HIST_MIN_MEMBERS`] on:
    /// each line or polygon member's gap to the tile's previous member.
    /// `None` until the first such gap: a point tile has none.
    hist: Option<Hist>,
    /// The previous member's bbox centre (world units).
    prev: Option<(f64, f64)>,
    /// The input rows of its first member here, the [`DENSE_FROM`]th, and
    /// of its last.
    span: (u64, u64),
    /// The input rows of the first [`PRICE_MEMBERS`] members from the one
    /// that reaches [`HIST_MIN_MEMBERS`]: the rows it is priced by.
    price_rows: Vec<u64>,
    /// The members after those, up to [`SAMPLE_MEMBERS`] in all with the
    /// [`DENSE_FROM`]th: each one's distance from the one before it, as a
    /// varint. PERF (#922): read back, they are another read of every level.
    more: Vec<u8>,
    more_rows: usize,
    more_last: u64,
    /// The scan had no room for all of them ([`Scan::keep_rows`]).
    cut: bool,
}

/// Bytes [`Dense::more`] grows by.
const MORE_BYTES: usize = 512;

/// A tile turns [`Dense`] at this member: the one before the histogram's
/// first, whose centre the first gap is measured from.
const DENSE_FROM: u64 = HIST_MIN_MEMBERS - 1;

/// One of a level's [`PARTS`] maps: every tile's member count, with
/// [`NON_POINT`] set once it holds a member that is not a point, and the
/// state of those past [`DENSE_FROM`].
#[derive(Default)]
#[cfg_attr(test, derive(PartialEq))]
struct Part {
    counts: HashMap<u64, u64>,
    dense: HashMap<u64, Dense>,
    /// Histograms its dense tiles hold.
    hists: usize,
}

/// The bit of a [`Part::counts`] entry set once the tile holds a member that
/// is not a point: the encoder sends a tile of points alone to the drop
/// valve, under either `--size-valve`. A count is far below 2^63.
const NON_POINT: u64 = 1 << 63;

impl Dense {
    fn from(row: u64) -> Self {
        Self {
            hist: None,
            prev: None,
            span: (row, row),
            price_rows: Vec::with_capacity(PRICE_MEMBERS),
            more: Vec::new(),
            more_rows: 0,
            more_last: 0,
            cut: false,
        }
    }

    /// Keep `row`, the next member past [`Self::price_rows`], if `grow` lets
    /// this hold more bytes.
    fn keep(&mut self, row: u64, grow: impl Fn(u64) -> bool) {
        if self.cut || 1 + PRICE_MEMBERS + self.more_rows >= SAMPLE_MEMBERS {
            return;
        }
        // A varint takes ten bytes at most.
        if self.more.capacity() - self.more.len() < 10 {
            if !grow(MORE_BYTES as u64) {
                self.cut = true;
                self.more = Vec::new();
                return;
            }
            self.more.reserve_exact(MORE_BYTES);
        }
        let last = match self.more_rows {
            0 => self.price_rows[PRICE_MEMBERS - 1],
            _ => self.more_last,
        };
        crate::pmtiles_writer::encode_varint(row - last, &mut self.more);
        self.more_rows += 1;
        self.more_last = row;
    }
}

/// A tile to price with a sample encode: its level, key, the input rows
/// of its [`DENSE_FROM`]th member and its last, and its member count.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct SampleAt {
    pub(crate) level: usize,
    pub(crate) key: u64,
    pub(crate) row: u64,
    pub(crate) last: u64,
    pub(crate) count: u64,
}

/// The predictor's share of the scan: per level, per tile key, the keys
/// split into [`PARTS`] maps so a level's tiles update in parallel.
pub(crate) struct Scan {
    levels: Vec<[Part; PARTS]>,
    /// The dense state outgrew the scan's budget and was dropped
    /// ([`Self::shed`]): only the counts go on, and nothing is predicted.
    shed: bool,
    /// What the scan's budget leaves the predictor ([`Self::set_room`]),
    /// and whether a flush outgrew it: it then stops adding dense state,
    /// and the scan sheds it ([`Self::outgrew`]).
    room: u64,
    over: bool,
    /// Bytes [`Dense::more`] may still take, over all tiles
    /// ([`Self::keep_rows`]).
    /// shortcut: not charged to the export's budget, so that what is shed
    /// stays what it was; charge it if it is let grow past tens of MiB.
    more_room: u64,
    /// The level being read.
    level: usize,
    /// Its rows waiting for [`Self::flush`], and their input rows.
    pending: Vec<Option<RowBox>>,
    pending_input: Vec<u64>,
    /// The boxes of parts that the pending rows hold.
    pending_parts: usize,
    /// Time spent sizing rows ([`Self::flush`]): the predictor's share of
    /// the scan, for the log.
    pub(crate) spent: std::time::Duration,
}

/// A row as [`Scan::flush`] sizes it: its bbox, whether it is a point, and
/// its input row.
type SizedRow = (RowBox, bool, u64);

fn sized_row(b: RowBox, input: u64) -> SizedRow {
    let point = b.all.lng_min == b.all.lng_max && b.all.lat_min == b.all.lat_max;
    (b, point, input)
}

/// Rows one [`Scan::flush`] sizes: what one pass over the levels holds.
/// PERF: large, so each flush's fork-join over a level's maps has work
/// enough for the pool (France points: 64Ki rows a flush kept the
/// predictor near three cores).
pub(crate) const FLUSH_ROWS: usize = 1 << 18;

/// Maps a level's tiles are split into, by key.
const PARTS: usize = 64;

/// The map of [`Scan::levels`] that holds `key`.
fn part(key: u64) -> usize {
    (key.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 58) as usize
}

/// Rows a flush fans out per task.
const FAN_ROWS: usize = 4096;

/// `(key, first, last, any row not a point)`: a stretch of consecutive rows in
/// one tile. Hilbert-sorted rows stay in a tile for long stretches, so a map
/// lookup serves many members.
type Run = (u64, u32, u32, bool);

/// One run of rows' members, per map of a level.
type Fanned = [Vec<Run>; PARTS];

/// Add row `i`'s membership of `key` to `runs`: to one of the last few, as
/// rows on an edge alternate between tiles.
fn extend_runs(runs: &mut Vec<Run>, key: u64, i: u32, point: bool) {
    let recent = runs.iter_mut().rev().take(4);
    match recent.into_iter().find(|r| r.0 == key && r.2 + 1 == i) {
        Some(r) => {
            r.2 = i;
            r.3 |= !point;
        }
        None => runs.push((key, i, i, !point)),
    }
}

/// Consecutive rows of a level and the tiles they reach: the part of
/// [`Scan::size`] that needs no other rows.
pub(crate) struct FannedRows {
    rows: Vec<SizedRow>,
    runs: Vec<Run>,
}

impl FannedRows {
    /// Of `rows`, each one's box and input row, in input order. `None` if they
    /// may have more than [`FAN_MEMBERS`] / 2 members, too many to hold for
    /// several batches at once.
    pub(super) fn of(
        rows: impl Iterator<Item = (RowBox, u64)>,
        zoom: u8,
        opts: &ExportOptions,
    ) -> Option<Self> {
        let rows: Vec<SizedRow> = rows.map(|(b, input)| sized_row(b, input)).collect();
        let (mut runs, mut members) = (Vec::new(), 0);
        for (i, (b, point, _)) in (0..).zip(&rows) {
            members += member_tiles_bound(b, zoom, opts);
            if members > FAN_MEMBERS / 2 {
                return None;
            }
            for_each_member_key(b, zoom, opts, |key| extend_runs(&mut runs, key, i, *point));
        }
        Some(Self { rows, runs })
    }

    pub(super) fn len(&self) -> usize {
        self.rows.len()
    }

    /// Grow `bounds` by every row.
    pub(super) fn advertise(&self, bounds: &mut Option<TileBounds>) {
        for (bbox, ..) in &self.rows {
            advertise(bounds, &bbox.all);
        }
    }
}

/// Most members one window of [`Scan::flush`] fans out at a level, before
/// they are folded into the level's maps: 24 bytes each, so about 12 MiB a
/// level. Without it a flush held every row's members at once, and a few
/// hundred world-spanning rows are millions of members at z6.
const FAN_MEMBERS: u64 = 2 * FLUSH_ROWS as u64;

/// `rows` cut into consecutive windows of at most [`FAN_MEMBERS`] members
/// at `zoom` ([`member_tiles_bound`]), each at least one row.
fn fan_windows(rows: &[SizedRow], zoom: u8, opts: &ExportOptions) -> Vec<Range<usize>> {
    let tiles: Vec<u64> = rows
        .par_iter()
        .with_min_len(2048)
        .map(|r| member_tiles_bound(&r.0, zoom, opts))
        .collect();
    let (mut out, mut start, mut held) = (Vec::new(), 0, 0);
    for (i, t) in tiles.into_iter().enumerate() {
        if i > start && held + t > FAN_MEMBERS {
            out.push(start..i);
            (start, held) = (i, 0);
        }
        held += t;
    }
    out.push(start..rows.len());
    out
}

/// Resident bytes a dense tile's price rows and a gap histogram hold.
const PRICE_ROWS_BYTES: u64 = (PRICE_MEMBERS * std::mem::size_of::<u64>()) as u64;
const HIST_BYTES: u64 = std::mem::size_of::<[u32; BUCKETS]>() as u64;

/// log2 of one squared pixel at `zoom`, in squared world units.
fn px2_log2(zoom: u8) -> f64 {
    2.0 * (32.0 - f64::from(zoom) - 12.0)
}
/// The least whole number of squared world units not under one squared pixel.
fn one_px2(zoom: u8) -> u64 {
    libm::exp2(px2_log2(zoom).max(0.0)) as u64
}

/// A piece floor that joins nothing one can see: a pixel of 1/512 of a tile's
/// side.
fn no_piece(zoom: u8) -> u64 {
    64 * one_px2(zoom)
}

/// A tile, `(zoom, x, y)`.
pub(crate) type Key = (u8, u32, u32);

/// Each tile's predicted need, by the valve that reads it.
#[derive(Debug, Default, Clone, PartialEq)]
pub(crate) struct Needs {
    /// Merge thresholds of the tiles the merge valve fits (`--size-valve
    /// merge`, a tile not all points).
    pub(crate) merge: HashMap<Key, u64>,
    /// Drop floors of point tiles, under either valve.
    pub(crate) drop: HashMap<Key, u64>,
    /// Piece floors of the tiles the merge valve dissolves borders in
    /// ([`predict_piece_need`]).
    pub(crate) pieces: HashMap<Key, u64>,
    /// Tiles that could be over a cap but that neither sample priced: most
    /// of their rows reach them by bbox but clip empty there.
    pub(crate) unpriced: usize,
}

impl Needs {
    pub(crate) fn len(&self) -> usize {
        self.merge.len() + self.drop.len()
    }
}

/// One valve's starting thresholds: each tile's own, keyed `(zoom, x, y)`,
/// or under `--valve-scope zoom` its zoom's. A tile starts from the larger.
#[derive(Debug, Default, Clone, PartialEq)]
pub(crate) struct Floors {
    pub(crate) tiles: HashMap<Key, u64>,
    pub(crate) zooms: HashMap<u8, u64>,
    /// The tiles predicted over their cap on their own, whose needs the
    /// floors come from. A tile thinned only by a neighbour's floor is not
    /// an oversized tile.
    pub(crate) own: HashSet<Key>,
}

impl Floors {
    /// The floor of tile `(zoom, x, y)`; 0 for none.
    pub(crate) fn get(&self, (zoom, x, y): Key) -> u64 {
        let own = self.tiles.get(&(zoom, x, y)).copied().unwrap_or(0);
        own.max(self.zooms.get(&zoom).copied().unwrap_or(0))
    }

    fn is_empty(&self) -> bool {
        self.tiles.is_empty() && self.zooms.values().all(|&f| f == 0)
    }

    fn len(&self) -> usize {
        self.tiles.len() + self.zooms.len()
    }

    fn resident_bytes(&self) -> u64 {
        (self.tiles.capacity() + self.zooms.capacity() + self.own.capacity()) as u64
            * FLOOR_ENTRY_BYTES
    }
}

/// Every tile's starting valve thresholds, one map for each valve a tile can
/// take: the encoder sends a tile of points to the drop valve under either
/// `--size-valve`, so a point tile reads a kept share ([`Self::drop`]); a
/// tile the merge valve fits reads a merge gap ([`Self::merge`]).
#[derive(Debug, Default, Clone, PartialEq)]
pub(crate) struct ValveFloors {
    pub(crate) merge: Floors,
    pub(crate) drop: Floors,
    /// The merge valve unions a polygon that shows less than this, in squared
    /// world units, with one it touches.
    pub(crate) pieces: Floors,
}

/// One tile's floors ([`ValveFloors::for_tile`]).
#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub(crate) struct TileFloor {
    /// Its merge floor, read when the merge valve fits it.
    pub(crate) merge: u64,
    /// Its drop floor, read when it is a point tile.
    pub(crate) drop: u64,
    /// Its piece floor, in squares of 1/4096 of its side.
    pub(crate) pieces: u64,
    /// It was predicted over its cap on its own ([`Floors::own`]).
    pub(crate) own: bool,
}

impl ValveFloors {
    /// Tile `key`'s floors; 0 for none.
    pub(crate) fn for_tile(&self, key: Key) -> TileFloor {
        TileFloor {
            merge: self.merge.get(key),
            drop: self.drop.get(key),
            pieces: self.pieces.get(key) / one_px2(key.0),
            own: [&self.merge, &self.drop, &self.pieces]
                .iter()
                .any(|floors| floors.own.contains(&key)),
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.merge.is_empty() && self.drop.is_empty() && self.pieces.is_empty()
    }

    pub(crate) fn len(&self) -> usize {
        self.merge.len() + self.drop.len() + self.pieces.len()
    }

    /// Bytes the floors hold through the export ([`FLOOR_ENTRY_BYTES`] a
    /// tile floor).
    pub(crate) fn resident_bytes(&self) -> u64 {
        self.merge.resident_bytes() + self.drop.resident_bytes() + self.pieces.resident_bytes()
    }
}

/// The most Chebyshev rings a tile's need reaches (#768). A floor fades by
/// `1 / --valve-max-step` a ring and stops where it no longer constrains a
/// tile ([`no_op_floor`]); at the default step of 2 a drop floor is back to
/// keep-all within 8 rings for any tile keeping 1/256 of its points or more.
///
/// A shard holds every row within `shard::SHARD_READ_MARGIN_TILES` pivot
/// tiles of its range, which must cover this many rings plus a tile buffer
/// (at most one tile) at the pivot zoom, the widest tiles a shard owns.
pub(crate) const MAX_RINGS: i64 = 8;
const _: () = assert!(
    (MAX_RINGS + 1) as f64 <= crate::shard::SHARD_READ_MARGIN_TILES,
    "a shard must read every row of the tiles its valve floors reach"
);

/// Resident bytes of one floor in [`Floors::tiles`], with the map's slack: a
/// 24-byte entry, its control byte, at most half the table empty.
pub(crate) const FLOOR_ENTRY_BYTES: u64 = 52;

/// The floor at or under which a valve does nothing at `zoom`: under drop
/// [`KEEP_ALL`] (it keeps every point); under merge one squared tile grid
/// unit (4096 to a tile), below which only features that quantize onto one
/// grid point would merge.
pub(crate) fn no_op_floor(valve: SizeValve, zoom: u8) -> u64 {
    match valve {
        SizeValve::Drop => KEEP_ALL,
        SizeValve::Merge => libm::exp2(px2_log2(zoom)) as u64,
    }
}

/// The floors `need` puts on the tiles, one fade rule for both valves: each
/// tile's own need, and each need times `factor` a Chebyshev ring at the
/// same zoom, the largest where they overlap. A need reaches out while its
/// faded value still constrains a tile (above `stop` at its zoom), at most
/// [`MAX_RINGS`]: a need too large to fade back to `stop` by then at
/// `factor` fades at the even, steeper factor that does, so its reach ends
/// without a cliff. Columns wrap across the antimeridian, as the tiles a
/// feature draws in do; rows stop at the poles. `None` once the map would
/// hold more than `max_floors`: it does not fit the export's memory.
pub(crate) fn floors(
    need: &HashMap<Key, u64>,
    factor: f64,
    stop: impl Fn(u8, u64) -> u64,
    max_floors: usize,
) -> Option<HashMap<Key, u64>> {
    let mut out: HashMap<Key, u64> = HashMap::new();
    for (&(z, x, y), &m) in need {
        let n = 1i64 << z;
        let stop = stop(z, m);
        let reach = libm::pow(stop.max(1) as f64 / m as f64, 1.0 / (MAX_RINGS + 1) as f64);
        let factor = factor.min(reach);
        for d in 0..=MAX_RINGS {
            let v = (m as f64 * factor.powi(d as i32)) as u64;
            if v <= stop {
                break;
            }
            // The ring's tiles: its top and bottom rows, then its sides.
            let ring = (-d..=d)
                .flat_map(|dx| [(dx, -d), (dx, d)])
                .chain((1 - d..d).flat_map(|dy| [(-d, dy), (d, dy)]));
            for (dx, dy) in ring {
                let (tx, ty) = ((i64::from(x) + dx).rem_euclid(n), i64::from(y) + dy);
                if ty < 0 || ty >= n {
                    continue;
                }
                let e = out.entry((z, tx as u32, ty as u32)).or_insert(0);
                *e = (*e).max(v);
            }
            if out.len() > max_floors {
                return None;
            }
        }
    }
    Some(out)
}

/// The histogram bucket of `gap` at `zoom`.
pub(crate) fn bucket(gap: u64, zoom: u8) -> usize {
    let b = 2.0 * (libm::log2(gap.max(1) as f64) - px2_log2(zoom)) + BUCKET_OFFSET;
    b.floor().clamp(0.0, (BUCKETS - 1) as f64) as usize
}

/// The gap at quantile `q` of `hist`, interpolated geometrically inside its
/// bucket; `None` for an empty histogram.
pub(crate) fn quantile(hist: &[u32; BUCKETS], q: f64, zoom: u8) -> Option<u64> {
    let total: u64 = hist.iter().map(|&c| u64::from(c)).sum();
    if total == 0 {
        return None;
    }
    let rank = q.clamp(0.0, 1.0) * total as f64;
    let mut below = 0.0;
    for (b, &c) in hist.iter().enumerate() {
        let c = f64::from(c);
        if c > 0.0 && below + c >= rank {
            let t = ((rank - below) / c).clamp(0.0, 1.0);
            let log2 = (b as f64 + t - BUCKET_OFFSET) / 2.0 + px2_log2(zoom);
            return Some(libm::exp2(log2) as u64);
        }
        below += c;
    }
    None
}

/// Adds members to a level's maps, and charges what that allocates as it does,
/// so it stops at the budget's room rather than after the rows (superagent,
/// #913).
#[expect(
    clippy::disallowed_types,
    reason = "#768: one flush's dense-state charge, shared by its parallel tasks; no diagnostic globals"
)]
struct Follow {
    zoom: u8,
    /// Under drop only a point tile has a need, and no gap counts.
    drop: bool,
    shed: bool,
    base: u64,
    room: u64,
    more_room: u64,
    added: AtomicU64,
    more: AtomicU64,
    over: AtomicBool,
}

impl Follow {
    fn charge(&self, bytes: u64) {
        if self.base + self.added.fetch_add(bytes, Ordering::Relaxed) + bytes > self.room {
            self.over.store(true, Ordering::Relaxed);
        }
    }

    fn grow(&self, bytes: u64) -> bool {
        let room = self.more.fetch_add(bytes, Ordering::Relaxed) + bytes <= self.more_room;
        if !room {
            self.more.fetch_sub(bytes, Ordering::Relaxed);
        }
        room
    }

    /// Add the members `first..=last` of `rows` to tile `key` of `part`.
    fn run(&self, part: &mut Part, &(key, first, last, lines): &Run, rows: &[SizedRow]) {
        let entry = part.counts.entry(key).or_insert(0);
        let before = *entry & !NON_POINT;
        *entry += u64::from(last - first) + 1;
        if lines {
            *entry |= NON_POINT;
        }
        let (count, lines) = (*entry & !NON_POINT, *entry & NON_POINT != 0);
        if self.shed || count < DENSE_FROM || self.over.load(Ordering::Relaxed) {
            return;
        }
        if self.drop && lines {
            // Under drop a tile that is not all points has
            // no need: the drop valve fits it alone.
            part.dense.remove(&key);
            return;
        }
        // The members before the tile's `DENSE_FROM`th need
        // only their count.
        let skip = DENSE_FROM.saturating_sub(before + 1) as u32;
        let t = part.dense.entry(key).or_insert_with(|| {
            self.charge(std::mem::size_of::<(u64, Dense)>() as u64 + 1 + PRICE_ROWS_BYTES);
            Dense::from(rows[(first + skip) as usize].2)
        });
        for (n, i) in (before + 1 + u64::from(skip)..).zip(first + skip..=last) {
            let (b, point, row) = &rows[i as usize];
            t.span.1 = *row;
            if n >= HIST_MIN_MEMBERS {
                if t.price_rows.len() < PRICE_MEMBERS {
                    t.price_rows.push(*row);
                } else {
                    t.keep(*row, |bytes| self.grow(bytes));
                }
            }
            if self.drop {
                continue;
            }
            // A point's gap never counts: points never merge.
            let gap = match t.prev {
                Some(p) if !*point => gap_to_box(p, &b.all),
                _ => GAP_NONE,
            };
            t.prev = Some(box_centre(&b.all));
            if n >= HIST_MIN_MEMBERS && gap != GAP_NONE {
                let hist = t.hist.get_or_insert_with(|| {
                    self.charge(HIST_BYTES);
                    part.hists += 1;
                    Box::new([0; BUCKETS])
                });
                hist[bucket(gap, self.zoom)] += 1;
            }
        }
    }
}

impl Scan {
    pub(crate) fn new(levels: usize) -> Self {
        Self {
            levels: (0..levels)
                .map(|_| std::array::from_fn(|_| Part::default()))
                .collect(),
            shed: false,
            room: u64::MAX,
            over: false,
            more_room: 0,
            level: 0,
            pending: Vec::new(),
            pending_input: Vec::new(),
            pending_parts: 0,
            spent: std::time::Duration::ZERO,
        }
    }

    /// Bytes the dense state holds, beyond the tile counts `tile` holds
    /// too: charged to the export's budget. O(maps): checked against the
    /// scan's budget after every batch.
    pub(crate) fn resident_bytes(&self) -> u64 {
        let tile = std::mem::size_of::<(u64, Dense)>() as u64 + 1;
        self.levels
            .iter()
            .flatten()
            .map(|p| {
                p.dense.capacity() as u64 * tile
                    + p.dense.len() as u64 * PRICE_ROWS_BYTES
                    + p.hists as u64 * HIST_BYTES
            })
            .sum()
    }

    /// Bytes the tile counts hold, which every export has once it is scanned.
    pub(super) fn count_bytes(&self) -> u64 {
        let tile = std::mem::size_of::<(u64, u64)>() as u64 + 1;
        let tiles = self.levels.iter().flatten().map(|p| p.counts.capacity());
        tiles.sum::<usize>() as u64 * tile
    }

    /// The bytes the scan's budget leaves the predictor, set before each
    /// batch: a flush stops adding dense state past it.
    pub(crate) fn set_room(&mut self, room: u64) {
        self.room = room;
    }

    /// Keep the rows of the tiles' larger samples, in up to `bytes`. A tile
    /// they do not fit for is sampled from the file.
    pub(crate) fn keep_rows(&mut self, bytes: u64) {
        self.more_room = bytes;
    }

    /// A flush outgrew [`Self::set_room`]: the scan sheds the predictor.
    pub(crate) fn outgrew(&self) -> bool {
        self.over
    }

    /// Drop every tile's dense state, keeping the counts the export scan
    /// takes from here: the predictor outgrew the scan's budget, and the
    /// export goes on as under `--valve-scope tile`.
    pub(crate) fn shed(&mut self) {
        self.shed = true;
        for p in self.levels.iter_mut().flatten() {
            p.dense = HashMap::new();
            p.hists = 0;
        }
    }

    pub(crate) fn is_shed(&self) -> bool {
        self.shed
    }

    /// Whether `self` and `other` count and predict the same.
    #[cfg(test)]
    pub(super) fn same_state(&self, other: &Self) -> bool {
        self.levels == other.levels && self.shed == other.shed
    }

    /// Leave out the levels that `keep` does not name, once all are flushed.
    pub(crate) fn retain_levels(&mut self, keep: impl Fn(usize) -> bool) {
        let mut level = 0..;
        self.levels.retain(|_| level.next().is_some_and(&keep));
    }

    /// Every level's tiles and their member counts: the export scan's tile
    /// counts, which it takes from here when it predicts. Each map is freed
    /// as it is copied, so the two are never both whole.
    /// The counts of the tiles it predicts for stay.
    pub(crate) fn take_tile_counts(&mut self) -> Vec<std::collections::BTreeMap<u64, usize>> {
        self.levels
            .iter_mut()
            .map(|parts| {
                let mut out = std::collections::BTreeMap::new();
                for p in parts {
                    let counts = std::mem::take(&mut p.counts);
                    let own = |k: &u64| p.dense.contains_key(k);
                    p.counts = (counts.iter().filter(|(k, _)| own(k)))
                        .map(|(&k, &c)| (k, c))
                        .collect();
                    out.extend(
                        counts
                            .into_iter()
                            .map(|(k, c)| (k, (c & !NON_POINT) as usize)),
                    );
                }
                out
            })
            .collect()
    }

    /// One batch of `level`'s rows, in input order: each one's box (`None`:
    /// it has none) and input row. A level's batches come one after another.
    pub(crate) fn batch(
        &mut self,
        level: usize,
        rows: &[Option<RowBox>],
        input: &[u64],
        zooms: &[u8],
        opts: &ExportOptions,
    ) {
        if self.level != level {
            self.flush(zooms, opts);
            self.level = level;
        }
        // PERF (#922): enough rows to flush at once are sized where they lie.
        if self.pending.is_empty() && rows.len() > FLUSH_ROWS / 2 && rows.len() <= FLUSH_ROWS {
            self.size(rows, input, zooms, opts);
            return;
        }
        for (rows, input) in rows.chunks(FLUSH_ROWS).zip(input.chunks(FLUSH_ROWS)) {
            let parts: usize = rows.iter().flatten().map(|r| r.parts().len()).sum();
            if self.pending.len() + rows.len() > FLUSH_ROWS || self.pending_parts > FLUSH_ROWS {
                self.flush(zooms, opts);
            }
            self.pending_parts += parts;
            self.pending.extend_from_slice(rows);
            self.pending_input.extend_from_slice(input);
        }
    }

    /// Size the pending rows.
    pub(crate) fn flush(&mut self, zooms: &[u8], opts: &ExportOptions) {
        let mut rows = std::mem::take(&mut self.pending);
        let mut input = std::mem::take(&mut self.pending_input);
        if !rows.is_empty() {
            self.size(&rows, &input, zooms, opts);
        }
        rows.clear();
        input.clear();
        self.pending_parts = 0;
        (self.pending, self.pending_input) = (rows, input);
    }

    /// Size `pending`, the input rows `input`, into the open level's maps, in
    /// input order, so a tile's state follows its own members one by one.
    fn size(
        &mut self,
        pending: &[Option<RowBox>],
        input: &[u64],
        zooms: &[u8],
        opts: &ExportOptions,
    ) {
        let t = std::time::Instant::now();
        let rows: Vec<SizedRow> = pending
            .par_iter()
            .enumerate()
            .with_min_len(2048)
            .filter_map(|(i, r)| Some(sized_row(r.clone()?, input[i])))
            .collect();
        // A window of rows at a time: per run of rows, each map's
        // (key, row) members in input order; then each map follows its members
        // in that order. A tile's state depends only on its members' order,
        // not on where runs or windows break.
        let zoom = zooms[self.level];
        let follow = self.follow(zoom, opts);
        let level = &mut self.levels[self.level];
        for window in fan_windows(&rows, zoom, opts) {
            let start = window.start;
            let fanned: Vec<Fanned> = rows[window]
                .par_chunks(FAN_ROWS)
                .enumerate()
                .map(|(c, run)| {
                    let mut out: Fanned = std::array::from_fn(|_| Vec::new());
                    for (i, (b, point, _)) in run.iter().enumerate() {
                        let i = (start + c * FAN_ROWS + i) as u32;
                        for_each_member_key(b, zoom, opts, |key| {
                            extend_runs(&mut out[part(key)], key, i, *point);
                        });
                    }
                    out
                })
                .collect();
            level.par_iter_mut().enumerate().for_each(|(p, part)| {
                for run in fanned.iter().flat_map(|run| &run[p]) {
                    follow.run(part, run, &rows);
                }
            });
        }
        self.settle(follow);
        self.spent += t.elapsed();
    }

    /// The next rows of `level`, on this thread alone.
    pub(super) fn add(
        &mut self,
        level: usize,
        fanned: &FannedRows,
        zoom: u8,
        opts: &ExportOptions,
    ) {
        let t = std::time::Instant::now();
        let follow = self.follow(zoom, opts);
        for run in &fanned.runs {
            follow.run(&mut self.levels[level][part(run.0)], run, &fanned.rows);
        }
        self.settle(follow);
        self.spent += t.elapsed();
    }

    /// One scan of all levels, level `j` of which only `scans[j % len]` saw.
    pub(super) fn of_levels(mut scans: Vec<Self>) -> Option<Self> {
        let n = scans.len();
        let mut all = scans.pop()?;
        for (j, level) in all.levels.iter_mut().enumerate() {
            if let Some(scan) = scans.get_mut(j % n) {
                std::mem::swap(level, &mut scan.levels[j]);
            }
        }
        for scan in scans {
            all.over |= scan.over;
            all.spent += scan.spent;
        }
        Some(all)
    }

    #[expect(
        clippy::disallowed_types,
        reason = "#768: one flush's dense-state charge, shared by its parallel tasks; no diagnostic globals"
    )]
    fn follow(&self, zoom: u8, opts: &ExportOptions) -> Follow {
        Follow {
            zoom,
            drop: opts.size_valve == SizeValve::Drop,
            shed: self.shed || self.over,
            base: self.resident_bytes(),
            room: self.room,
            more_room: self.more_room,
            added: AtomicU64::new(0),
            more: AtomicU64::new(0),
            over: AtomicBool::new(false),
        }
    }

    fn settle(&mut self, follow: Follow) {
        self.over |= follow.over.into_inner();
        self.more_room -= follow.more.into_inner();
    }

    /// The tiles that can be predicted over (those with a gap histogram), in
    /// `(level, key)` order: each is priced by a sample of its own members,
    /// never by another tile's, so the price is the same in any shard.
    pub(crate) fn priced(&self) -> Vec<SampleAt> {
        self.select(|_, _| true)
    }

    /// The input rows `at` (one of [`Self::priced`]) is first priced by.
    pub(crate) fn price_rows(&self, at: &SampleAt) -> &[u64] {
        let dense = self.levels[at.level][part(at.key)].dense.get(&at.key);
        dense.map_or(&[], |t| &t.price_rows)
    }

    /// The input rows of `at`'s larger sample: its first [`SAMPLE_MEMBERS`]
    /// from the [`DENSE_FROM`]th on. `None` if the scan did not keep them.
    pub(crate) fn sample_rows(&self, at: &SampleAt) -> Option<Vec<u64>> {
        let t = self.levels[at.level][part(at.key)].dense.get(&at.key)?;
        if t.cut {
            return None;
        }
        let mut rows = Vec::with_capacity(1 + t.price_rows.len() + t.more_rows);
        rows.push(t.span.0);
        rows.extend_from_slice(&t.price_rows);
        let (mut rest, mut row) = (t.more.as_slice(), rows[rows.len() - 1]);
        while let Some((step, n)) = crate::pmtiles_writer::decode_varint(rest) {
            row += step;
            rows.push(row);
            rest = &rest[n..];
        }
        Some(rows)
    }

    /// The tiles worth a larger sample: estimated under `CANDIDATE_FIT` at
    /// their first sample's bytes a member, or that sample priced nothing
    /// (its rows clipped empty): the larger one reads 16 times the rows.
    pub(crate) fn candidates(
        &self,
        bytes: &HashMap<(usize, u64), MemberCost>,
        opts: &ExportOptions,
    ) -> Vec<SampleAt> {
        let caps = caps(opts);
        self.select(|s, count| {
            bytes
                .get(&(s.level, s.key))
                .is_none_or(|c| fit(count, c.bytes, caps) < CANDIDATE_FIT)
        })
    }

    /// Tile `key`'s members at `level`.
    #[cfg(test)]
    fn count(&self, level: usize, key: u64) -> u64 {
        self.levels[level][part(key)]
            .counts
            .get(&key)
            .map_or(0, |&c| c & !NON_POINT)
    }

    /// Each dense tile that can be predicted over, its level, key, member
    /// count and whether it is a point tile: a point tile (the drop valve
    /// thins it, under either valve), or one with a gap histogram (an
    /// empty one predicts nothing, so it is not worth pricing).
    fn dense(&self) -> impl Iterator<Item = (usize, u64, &Dense, u64, bool)> + '_ {
        self.levels
            .iter()
            .enumerate()
            .flat_map(move |(level, parts)| {
                parts.iter().flat_map(move |p| {
                    p.dense.iter().filter_map(move |(&key, t)| {
                        let c = p.counts[&key];
                        let points = c & NON_POINT == 0;
                        let gaps = t.hist.as_ref().is_some_and(|h| h.iter().any(|&n| n > 0));
                        (points || gaps).then_some((level, key, t, c & !NON_POINT, points))
                    })
                })
            })
    }

    fn select(&self, keep: impl Fn(&SampleAt, u64) -> bool) -> Vec<SampleAt> {
        let mut out: Vec<SampleAt> = self
            .dense()
            .map(|(level, key, t, count, _)| (sample_at(level, key, t, count), count))
            .filter(|(s, count)| keep(s, *count))
            .map(|(s, _)| s)
            .collect();
        out.sort_by_key(|s| (s.level, s.key));
        out
    }

    /// Needs of the tiles predicted over, each priced at its own sampled
    /// `(raw, gzipped)` bytes a member, by the valve that fits it: a point
    /// tile's drop floor, under either valve; under merge, any other tile's
    /// merge threshold. A tile neither sample priced is counted
    /// ([`Needs::unpriced`]), not predicted.
    pub(crate) fn predict(
        &self,
        zooms: &[u8],
        bytes: &HashMap<(usize, u64), MemberCost>,
        opts: &ExportOptions,
    ) -> Needs {
        let caps = caps(opts);
        let mut out = Needs::default();
        for (level, key, t, count, points) in self.dense() {
            let Some(&cost) = bytes.get(&(level, key)) else {
                out.unpriced += 1;
                continue;
            };
            let zoom = zooms[level];
            let (map, need) = if points {
                (&mut out.drop, predict_drop_need(count, cost.bytes, caps))
            } else {
                let hist = t
                    .hist
                    .as_deref()
                    .expect("dense() keeps a non-point tile by its gaps");
                (
                    &mut out.merge,
                    predict_need(hist, count, zoom, cost.bytes, caps),
                )
            };
            let (x, y) = key_to_xy(key, zoom);
            if let Some(need) = need {
                map.insert((zoom, x, y), need);
            }
            if !points {
                let need = predict_piece_need(count, &cost, zoom, caps);
                out.pieces.extend(need.map(|need| ((zoom, x, y), need)));
            }
        }
        out
    }
}

/// The floors `needs` sets under `opts.valve_scope`, each valve's from its
/// own needs: none under [`ValveScope::Tile`]; under `zoom` each zoom's
/// largest need for every tile at it; under `smooth` [`floors`], faded by
/// `1 / opts.valve_max_step` a ring. `None` when the floors would hold
/// more than `max_floors` tiles.
pub(crate) fn valve_floors(
    needs: &Needs,
    opts: &ExportOptions,
    max_floors: usize,
) -> Option<ValveFloors> {
    let of = |need: &HashMap<Key, u64>, stop: &dyn Fn(u8, u64) -> u64, max_floors: usize| {
        let own = need.keys().copied().collect();
        Some(match opts.valve_scope {
            ValveScope::Tile => Floors::default(),
            ValveScope::Zoom => {
                let mut zooms: HashMap<u8, u64> = HashMap::new();
                for (&(z, _, _), &m) in need {
                    let e = zooms.entry(z).or_insert(0);
                    *e = (*e).max(m);
                }
                Floors {
                    zooms,
                    own,
                    ..Floors::default()
                }
            }
            ValveScope::Smooth => Floors {
                tiles: floors(need, opts.valve_max_step.recip(), stop, max_floors)?,
                own,
                ..Floors::default()
            },
        })
    };
    let no_op = |valve| move |zoom, _| no_op_floor(valve, zoom);
    let merge = of(&needs.merge, &no_op(SizeValve::Merge), max_floors)?;
    let left = max_floors.saturating_sub(merge.tiles.len());
    let drop = of(&needs.drop, &no_op(SizeValve::Drop), left)?;
    let left = left.saturating_sub(drop.tiles.len());
    let fades = libm::pow(opts.valve_max_step.recip(), (MAX_RINGS + 1) as f64);
    // A smaller need than one can see fades as far, for polygons as small.
    let no_piece = |zoom, need: u64| no_piece(zoom).min((need as f64 * fades) as u64);
    let pieces = of(&needs.pieces, &no_piece, left)?;
    Some(ValveFloors {
        merge,
        drop,
        pieces,
    })
}

fn sample_at(level: usize, key: u64, t: &Dense, count: u64) -> SampleAt {
    SampleAt {
        level,
        key,
        row: t.span.0,
        last: t.span.1,
        count,
    }
}

type Caps = (Option<usize>, Option<usize>);

fn caps(opts: &ExportOptions) -> Caps {
    (
        opts.tile_size_limit.filter(|&l| l > 0),
        opts.compressed_tile_size_limit.filter(|&l| l > 0),
    )
}

/// The estimated fit of `count` members at `(raw, gzipped)` bytes each.
fn fit(count: u64, (raw_member, gz_member): MemberBytes, (raw, gz): Caps) -> f64 {
    let n = count as f64;
    let mut fit = f64::INFINITY;
    if let Some(l) = raw {
        fit = fit.min(l as f64 / (n * raw_member));
    }
    if let Some(l) = gz {
        fit = fit.min(l as f64 / (n * gz_member));
    }
    fit
}

/// One tile's predicted merge threshold, or `None` when it is predicted to
/// fit (or within the margin of fitting).
pub(crate) fn predict_need(
    hist: &[u32; BUCKETS],
    count: u64,
    zoom: u8,
    bytes: MemberBytes,
    caps: Caps,
) -> Option<u64> {
    let fit = fit(count, bytes, caps);
    if fit >= PREDICT_BELOW_FIT {
        return None;
    }
    let keep = (0.8 * libm::pow(fit, KEEP_EXP)).min(0.8);
    // The valve's threshold is one above the quantile gap.
    quantile(hist, 1.0 - keep, zoom).map(|g| g.saturating_add(1))
}

/// The attributes and outlines of a tile, raw and gzipped, in limits.
fn parts_in_limits(count: u64, cost: &MemberCost, (raw, gz): Caps) -> [(f64, f64); 2] {
    let of = |limit: Option<usize>, bytes: f64, outlines: f64| {
        let size = limit.map_or(0.0, |limit| count as f64 * bytes / limit as f64);
        (size * (1.0 - outlines), size * outlines)
    };
    let gz_share = gzip_outline_share(cost.outline_share);
    [
        of(raw, cost.bytes.0, cost.outline_share),
        of(gz, cost.bytes.1, gz_share),
    ]
}

/// Whether the merge valve will dissolve borders in a tile of `count` such
/// members.
pub(super) fn dissolves(count: u64, cost: &MemberCost, opts: &ExportOptions) -> bool {
    opts.size_valve == SizeValve::Merge
        && cost.areas.iter().any(|&n| n > 0)
        && parts_in_limits(count, cost, caps(opts))
            .iter()
            .any(|&(_, outlines)| outlines > DISSOLVE_FROM)
}

/// One tile's predicted piece floor, or `None` if its borders need not be
/// dissolved: joining polygons saves all but their outlines, and those fit.
///
/// The least floor whose outlines and attributes fit, by the areas of the
/// sample: polygons under it join into pieces of [`PIECE`] floors, the others
/// stay. Attributes go with the number of pieces, outlines as [`OutlinesLeft`]
/// tells.
pub(crate) fn predict_piece_need(
    count: u64,
    cost: &MemberCost,
    zoom: u8,
    (raw, gz): Caps,
) -> Option<u64> {
    /// The mean piece the polygons under a floor become, in floors.
    const PIECE: f64 = 2.0;
    /// The mean area in an octave, by its least.
    const MEAN: f64 = 1.4;
    let sizes = parts_in_limits(count, cost, (raw, gz));
    let left = cost.joined?;
    let sizes = sizes.map(|(attributes, outlines)| {
        let coarser = outlines > TOO_MUCH_OUTLINE;
        (
            attributes,
            outlines * if coarser { left.coarser } else { 1.0 },
        )
    });
    // The pieces, and the area of all, with the octaves under `floor` joined.
    let drawn = |floor: usize| {
        let (mut pieces, mut joined, mut rest) = (0.0, 0.0, 0.0);
        for (octave, &n) in cost.areas.iter().enumerate() {
            let area = f64::from(n) * MEAN * libm::exp2(octave as f64);
            if octave < floor {
                joined += area;
            } else {
                pieces += f64::from(n);
                rest += area;
            }
        }
        let piece = PIECE * libm::exp2(floor as f64);
        (pieces + joined / piece, joined + rest)
    };
    let (whole, area) = drawn(0);
    if whole == 0.0 {
        return None;
    }
    // Polygons overlap little: together they are no larger than the tile,
    // whatever the sample's are.
    let too_large = (area / whole * count as f64 / libm::exp2(24.0)).max(1.0);
    let size = |floor: usize| {
        let share = drawn(floor).0 / whole;
        let size = |&(attributes, outlines): &(f64, f64)| {
            attributes * share + outlines * libm::pow(share, left.power)
        };
        sizes.iter().map(size).fold(0.0, f64::max)
    };
    let mut before = size(0);
    if before <= AIM {
        return None;
    }
    for floor in 1..=cost.areas.len() {
        let now = size(floor);
        if now <= AIM {
            let part = ((before - AIM) / (before - now)).clamp(0.0, 1.0);
            let need = libm::exp2((floor - 1) as f64 + part) / too_large;
            return Some((need * one_px2(zoom) as f64) as u64).filter(|&n| n > one_px2(zoom));
        }
        before = now;
    }
    None
}

/// #768: one point tile's predicted drop floor, under either valve:
/// `KEEP_ALL / (DROP_KEEP × fit)`, the floor that keeps `DROP_KEEP × fit` of
/// its members, or `None` when it is predicted to fit.
pub(crate) fn predict_drop_need(count: u64, bytes: MemberBytes, caps: Caps) -> Option<u64> {
    let fit = fit(count, bytes, caps);
    (fit < PREDICT_BELOW_FIT).then_some((KEEP_ALL as f64 / (DROP_KEEP * fit)) as u64)
}

#[cfg(test)]
/// Points 1e-6..9.7e-5 degrees apart along rows 0.1 degrees wide, from
/// lon/lat 10: inside z10 tile (540, 483).
pub(crate) fn dense_points(n: u32) -> Vec<Option<RowBox>> {
    use super::plane::lonlat::boxed;
    let (mut x, mut y) = (0.0, 0.0);
    (0..n)
        .map(|i| {
            x += 1e-6 * f64::from(1 + (i * 7919) % 97);
            if x > 0.1 {
                (x, y) = (0.0, y + 1e-4);
            }
            Some(boxed(10.0 + x, 10.0 + y, 10.0 + x, 10.0 + y).into())
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::super::plane::lonlat::boxed;
    use super::*;

    #[test]
    fn bucket_and_quantile_round_trip() {
        let zoom = 7;
        let mut hist = [0u32; BUCKETS];
        // 100 gaps of 2^30, 100 of 2^34.
        hist[bucket(1 << 30, zoom)] += 100;
        hist[bucket(1 << 34, zoom)] += 100;
        let lo = quantile(&hist, 0.25, zoom).unwrap();
        let hi = quantile(&hist, 0.75, zoom).unwrap();
        // Within the half-octave bucket of each.
        assert!((1u64 << 30..1u64 << 31).contains(&lo), "{lo}");
        assert!((1u64 << 34..1u64 << 35).contains(&hi), "{hi}");
        assert_eq!(quantile(&[0; BUCKETS], 0.5, zoom), None);
    }

    #[test]
    fn need_only_for_tiles_well_over_and_grows_with_density() {
        let zoom = 10;
        let mut hist = [0u32; BUCKETS];
        for (i, c) in hist.iter_mut().enumerate().skip(20).take(20) {
            *c = 100 + i as u32;
        }
        let caps = (Some(2 * 1024 * 1024), None);
        // 100 bytes a member raw, 20 gzipped: 20,971 fill the raw cap.
        let bytes = (100.0, 20.0);
        assert_eq!(predict_need(&hist, 19_000, zoom, bytes, caps), None);
        let mild = predict_need(&hist, 30_000, zoom, bytes, caps).unwrap();
        let hard = predict_need(&hist, 120_000, zoom, bytes, caps).unwrap();
        assert!(hard > 2 * mild, "{mild} {hard}");
        // The compressed cap binds when it is the tighter one, at the
        // measured gzip bytes: 25,600 fill 500 KiB at 20 bytes, 12,800 at 40.
        let gz = (Some(2 * 1024 * 1024), Some(500 * 1024));
        assert_eq!(predict_need(&hist, 15_000, zoom, bytes, gz), None);
        assert!(predict_need(&hist, 15_000, zoom, (100.0, 40.0), gz).is_some());
    }

    /// Small features inside one z10 tile, spaced so their gaps vary.
    fn inside(i: u32) -> RowBox {
        let x = 10.0 + f64::from(i % 300) * 1e-4;
        let y = 10.0 + f64::from(i / 300) * 1e-5;
        boxed(x, y, x + 1e-5, y + 1e-5).into()
    }

    fn far(i: u32) -> RowBox {
        let x = -60.0 + f64::from(i % 50) * 1e-3;
        boxed(x, -30.0, x + 1e-4, -29.9999).into()
    }

    /// Every row of `rows` in one batch, numbered from 0.
    fn feed(scan: &mut Scan, rows: &[Option<RowBox>], zooms: &[u8], opts: &ExportOptions) {
        let input: Vec<u64> = (0..rows.len() as u64).collect();
        scan.batch(0, rows, &input, zooms, opts);
    }

    /// One scan of a level's rows, the first the input's first, at z10.
    fn scan_of(rows: &[Option<RowBox>]) -> Scan {
        let (zooms, opts) = ([10u8], ExportOptions::default());
        let mut scan = Scan::new(1);
        let input: Vec<u64> = (0..rows.len() as u64).collect();
        // Uneven batches, as a reader makes them.
        for (rows, input) in rows.chunks(7_000).zip(input.chunks(7_000)) {
            scan.batch(0, rows, input, &zooms, &opts);
        }
        scan.flush(&zooms, &opts);
        scan
    }

    fn cost(raw: f64, gzip: f64) -> MemberCost {
        MemberCost {
            bytes: (raw, gzip),
            ..Default::default()
        }
    }

    fn key_of(b: RowBox) -> u64 {
        let mut key = None;
        for_each_member_key(&b, 10, &ExportOptions::default(), |k| key = Some(k));
        key.unwrap()
    }

    #[test]
    fn a_tile_is_sampled_from_its_first_dense_member_and_only_near_a_cap() {
        let opts = ExportOptions::default();
        // 500 members of the tile, 100 rows elsewhere, then 70,000 members.
        let mut rows: Vec<_> = (0..500).map(|i| Some(inside(i))).collect();
        rows.extend((0..100).map(|i| Some(far(i))));
        rows.extend((500..70_500).map(|i| Some(inside(i))));
        let scan = scan_of(&rows);
        let key = key_of(inside(0));
        // Only the dense tile holds a histogram.
        let priced = scan.priced();
        assert_eq!(
            priced,
            vec![SampleAt {
                level: 0,
                key,
                // The tile's 1,023rd member.
                row: 1_122,
                last: 70_599,
                count: 70_500,
            }]
        );
        // The far tile, under a thousand members, holds only its count.
        let held = |f: fn(&Part) -> usize| scan.levels[0].iter().map(f).sum::<usize>();
        assert_eq!((held(|p| p.counts.len()), held(|p| p.dense.len())), (2, 1));
        // 70,500 members at 100 bytes raw: 3.4x the 2 MiB cap.
        let over = HashMap::from([((0, key), cost(100.0, 20.0))]);
        assert_eq!(scan.candidates(&over, &opts), priced);
        assert_eq!(scan.predict(&[10], &over, &opts).len(), 1);
        // At 20 bytes raw and 5 gzipped it is near the cap but fits; at 2 it
        // is not worth a larger sample.
        let near = HashMap::from([((0, key), cost(20.0, 5.0))]);
        assert_eq!(scan.candidates(&near, &opts), priced);
        assert_eq!(scan.predict(&[10], &near, &opts).len(), 0);
        let small = HashMap::from([((0, key), cost(2.0, 0.5))]);
        assert!(scan.candidates(&small, &opts).is_empty());
    }

    /// 4,096 cells that fill a tile, each 64 squares a side, all outline: they
    /// join if they take more than the limit, into larger pieces the more
    /// they take, and of a quarter of the world area one zoom further.
    #[test]
    fn outlines_over_the_limit_ask_for_pieces_larger_than_the_polygons() {
        let mut areas = Areas::default();
        areas[12] = 1023;
        let cost = MemberCost {
            bytes: (100.0, 20.0),
            outline_share: 1.0,
            areas,
            joined: Some(OutlinesLeft {
                power: 0.5,
                coarser: 0.7,
            }),
        };
        let need = |zoom, limits: f64| {
            let raw = Some((4096.0 * 100.0 / limits) as usize);
            predict_piece_need(4096, &cost, zoom, (raw, None))
        };
        assert_eq!(need(9, 0.8), None);
        let cell = 4096 * one_px2(9);
        let needs = [1.8, 3.0, 6.0, 12.0].map(|limits| need(9, limits).unwrap());
        assert!(needs[0] > cell && needs[0] < 4 * cell, "{needs:?}");
        // By this power outlines go with the root of the pieces: half of
        // them, four times
        // the area.
        for pair in needs[1..].windows(2) {
            let more = pair[1] as f64 / pair[0] as f64;
            assert!((2.5..6.0).contains(&more), "{needs:?}");
        }
        assert_eq!(
            need(10, 3.0).unwrap().abs_diff(needs[1] / 4) / one_px2(10),
            0
        );
        // Attributes are joined away without a floor.
        let tags = MemberCost {
            outline_share: 0.1,
            joined: None,
            ..cost
        };
        assert_eq!(
            predict_piece_need(4096, &tags, 9, (Some(100_000), None)),
            None
        );
    }

    /// A data shard holds every row of the tiles in its range, in the same
    /// order, but prunes row groups elsewhere, so the band rows around them
    /// and where any fixed-size flush falls both move. A tile's state, its
    /// sample and its need must not.
    #[test]
    fn a_tiles_prediction_is_the_same_whatever_rows_a_shard_pruned() {
        let opts = ExportOptions::default();
        // Row identities: tile members are their index, far rows 1,000,000+.
        let tile = |i: u32| (i, Some(inside(i)));
        let other = |i: u32| (1_000_000 + i, Some(far(i)));
        let mut full: Vec<(u32, Option<RowBox>)> = (0..40_000).map(other).collect();
        for i in 0..30_000 {
            full.push(tile(i));
            if i % 3 == 0 {
                full.push(other(50_000 + i));
            }
        }
        full.extend((100_000..140_000).map(other));
        // The shard pruned the first block and half the last.
        let shard: Vec<_> = full
            .iter()
            .filter(|&&(id, _)| !(1_000_000..1_040_000).contains(&id) && id < 1_120_000)
            .cloned()
            .collect();
        assert!(shard.len() < full.len());
        let key = key_of(inside(0));
        let at = |rows: &[(u32, Option<RowBox>)]| {
            let scan = scan_of(&rows.iter().map(|r| r.1.clone()).collect::<Vec<_>>());
            let t = &scan.levels[0][part(key)].dense[&key];
            let s: Vec<_> = scan.priced().into_iter().filter(|s| s.key == key).collect();
            assert_eq!(s.len(), 1);
            let bytes = HashMap::from([((0, key), cost(100.0, 20.0))]);
            (
                scan.count(0, key),
                t.hist.clone().expect("the tile's gaps"),
                // The sampled rows, by identity.
                rows[s[0].row as usize].0,
                scan.price_rows(&s[0])
                    .iter()
                    .map(|&r| rows[r as usize].0)
                    .collect::<Vec<_>>(),
                scan.predict(&[10], &bytes, &opts),
            )
        };
        let (a, b) = (at(&full), at(&shard));
        assert_eq!(a.0, 30_000);
        assert!(a.1.iter().any(|&c| c > 0));
        assert_eq!(a.2, 1022, "sampled from the member the tile turns dense at");
        assert_eq!(
            a.3,
            (1023..1023 + PRICE_MEMBERS as u32).collect::<Vec<_>>(),
            "priced from the member that starts the histogram"
        );
        assert_eq!(a.4.len(), 1);
        assert_eq!(a, b);
    }

    /// #768: a point tile's need is the floor that keeps `DROP_KEEP × fit`
    /// of its members under either valve, since the encoder sends a tile of
    /// points to the drop valve under both; the same on any pool.
    #[test]
    fn a_point_tiles_need_is_a_kept_share_under_either_valve() {
        let zooms = [10u8];
        let rows = dense_points(70_000);
        let key = key_of(rows[0].clone().unwrap());
        let bytes = HashMap::from([((0, key), cost(100.0, 20.0))]);
        let need = |opts: &ExportOptions, threads: usize| {
            let pool = rayon::ThreadPoolBuilder::new()
                .num_threads(threads)
                .build()
                .unwrap();
            pool.install(|| {
                let mut scan = Scan::new(1);
                feed(&mut scan, &rows, &zooms, opts);
                scan.flush(&zooms, opts);
                (scan.priced().len(), scan.predict(&zooms, &bytes, opts))
            })
        };
        let drop = ExportOptions {
            size_valve: SizeValve::Drop,
            ..ExportOptions::default()
        };
        let (priced, got) = need(&drop, 4);
        assert_eq!(priced, 1);
        assert!(got.merge.is_empty());
        assert_eq!((priced, got.clone()), need(&drop, 1));
        assert_eq!(
            need(&ExportOptions::default(), 4),
            (priced, got.clone()),
            "the default merge valve thins a point tile by the same share"
        );
        // 70,000 members at 100 bytes: fit 0.30 of the 2 MiB cap.
        let f = fit(70_000, (100.0, 20.0), caps(&drop));
        let share = KEEP_ALL as f64 / got.drop[&(10, 540, 483)] as f64;
        assert!((share / (DROP_KEEP * f) - 1.0).abs() < 1e-6, "{share} {f}");
    }

    /// #768: a tile holding any member that is not a point is the merge
    /// valve's under merge, so its need is a merge threshold, and under drop
    /// it has none; one point among them makes it no point tile.
    #[test]
    fn a_tile_not_all_points_takes_a_merge_need_and_none_under_drop() {
        let zooms = [10u8];
        let mut rows: Vec<_> = (0..70_000).map(|i| Some(inside(i))).collect();
        rows[5] = dense_points(1).remove(0);
        let key = key_of(inside(0));
        let bytes = HashMap::from([((0, key), cost(100.0, 20.0))]);
        let predict = |opts: &ExportOptions| {
            let mut scan = Scan::new(1);
            feed(&mut scan, &rows, &zooms, opts);
            scan.flush(&zooms, opts);
            scan.predict(&zooms, &bytes, opts)
        };
        let merge = predict(&ExportOptions::default());
        assert!(merge.drop.is_empty());
        assert_eq!(merge.merge.len(), 1);
        let drop = predict(&ExportOptions {
            size_valve: SizeValve::Drop,
            ..ExportOptions::default()
        });
        assert_eq!(drop.len(), 0, "{drop:?}");
    }

    /// #768: one fade rule: a need fades by the factor a ring and reaches
    /// out while it still constrains a tile, at most `MAX_RINGS`.
    #[test]
    fn floors_fade_by_the_factor_and_reach_while_they_constrain() {
        let need = HashMap::from([((7, 10, 10), 256u64), ((7, 30, 30), 64), ((8, 0, 0), 5)]);
        let f = floors(&need, 0.5, |_, _| 1, usize::MAX).unwrap();
        assert_eq!(f[&(7, 10, 10)], 256, "a tile starts at its own need");
        assert_eq!(f[&(7, 11, 10)], 128);
        assert_eq!(f[&(7, 9, 9)], 128, "a diagonal neighbour is one ring out");
        assert_eq!(f[&(7, 13, 7)], 32, "three rings out");
        // 64 fades to 2 at ring 5; ring 6 would be the stop, 1.
        assert_eq!(f[&(7, 35, 30)], 2);
        assert_eq!(f.get(&(7, 36, 30)), None);
        assert_eq!(f[&(8, 1, 0)], 2);
        assert_eq!(f[&(8, 255, 0)], 2, "a column wraps across the antimeridian");
        assert_eq!(f.get(&(8, 0, 255)), None, "rows stop at the pole");
        assert!(f.keys().all(|&(z, x, y)| x < 1 << z && y < 1 << z));
        // The reach stops where the floor no longer constrains: a need of
        // 64 above a stop of 8 reaches 2 rings at half a ring (32, 16).
        let stopped = floors(
            &HashMap::from([((9, 100, 100), 64)]),
            0.5,
            |_, _| 8,
            usize::MAX,
        )
        .unwrap();
        assert_eq!(stopped.len(), 25, "{stopped:?}");
        assert_eq!(stopped[&(9, 102, 98)], 16);
        // A need too large to fade back to the stop within MAX_RINGS at its
        // factor (1,000 stops at 0.8 is 168 eight rings out) fades at the even,
        // steeper factor that ends at the stop one ring past the reach: no
        // cliff at its edge.
        let r = MAX_RINGS as u32;
        let far = floors(
            &HashMap::from([((12, 100, 100), 1_000_000)]),
            0.8,
            |_, _| 1_000,
            usize::MAX,
        )
        .unwrap();
        assert!(far.contains_key(&(12, 100 + r, 100)));
        assert!(!far.contains_key(&(12, 101 + r, 100)));
        assert_eq!(far.len(), (2 * r as usize + 1).pow(2));
        let ring = |d: u32| far[&(12, 100 + d, 100)] as f64;
        let step = 1_000f64.powf(1.0 / f64::from(r + 1));
        for d in 1..=r {
            let got = ring(d - 1) / ring(d);
            assert!(
                (got - step).abs() < 0.05 * step,
                "ring {d}: {got} vs {step}"
            );
        }
        assert!(
            ring(r) <= 1_000.0 * step * 1.05,
            "the edge steps to the stop by {}",
            ring(r) / 1_000.0
        );
        // Floors past the memory they may hold are refused, not truncated.
        assert!(floors(&need, 0.5, |_, _| 0, 10).is_none());
    }

    /// #768: the scopes: `tile` sets none, `zoom` the zoom's largest need
    /// on every tile, `smooth` the fade at `1 / --valve-max-step`, stopping
    /// at each valve's own no-op floor.
    #[test]
    fn valve_scopes_set_their_floors() {
        let need = Needs {
            drop: HashMap::from([((7, 10, 10), 64 * KEEP_ALL), ((8, 0, 0), 5)]),
            ..Needs::default()
        };
        let opts = |valve_scope, size_valve, valve_max_step| ExportOptions {
            valve_scope,
            size_valve,
            valve_max_step,
            ..ExportOptions::default()
        };
        let tile = valve_floors(&need, &opts(ValveScope::Tile, SizeValve::Drop, 2.0), 0);
        assert_eq!(tile, Some(ValveFloors::default()));
        let zoom = valve_floors(&need, &opts(ValveScope::Zoom, SizeValve::Drop, 2.0), 0).unwrap();
        assert_eq!(
            zoom.drop.get((7, 99, 3)),
            64 * KEEP_ALL,
            "every tile, the zoom's max"
        );
        assert_eq!(zoom.drop.get((8, 9, 9)), 5);
        assert_eq!(zoom.drop.get((9, 0, 0)), 0);
        assert!(zoom.for_tile((7, 10, 10)).own && !zoom.for_tile((7, 99, 3)).own);
        let drop = valve_floors(
            &need,
            &opts(ValveScope::Smooth, SizeValve::Drop, 2.0),
            usize::MAX,
        )
        .unwrap();
        // 64x keep-all halves back to keep-all in 6 rings; the 5 sets nothing.
        assert_eq!(drop.drop.get((7, 15, 10)), 2 * KEEP_ALL);
        assert_eq!(drop.drop.get((7, 16, 10)), 0);
        assert_eq!(drop.drop.get((8, 0, 0)), 0);
        assert_eq!(
            drop.for_tile((7, 15, 10)).merge,
            0,
            "a drop need sets no merge floor"
        );
        let gentle = valve_floors(
            &need,
            &opts(ValveScope::Smooth, SizeValve::Drop, 1.25),
            usize::MAX,
        )
        .unwrap();
        // At 1.25 a ring, 64x would still keep 1/10 eight rings out, so it
        // fades at the even 64^(1/9) a ring that ends at keep-all.
        let even = (64 * KEEP_ALL) as f64 / 64f64.powf(1.0 / 9.0);
        assert_eq!(gentle.drop.get((7, 11, 10)), even as u64);
        assert!(gentle.drop.get((7, 18, 10)) > KEEP_ALL);
        assert_eq!(gentle.drop.get((7, 19, 10)), 0);
        assert!(gentle.drop.tiles.len() > drop.drop.tiles.len());
        // A merge need's stop is one squared grid unit at the zoom.
        let unit = no_op_floor(SizeValve::Merge, 7);
        let merge = valve_floors(
            &Needs {
                merge: HashMap::from([((7, 10, 10), unit * 4)]),
                ..Needs::default()
            },
            &opts(ValveScope::Smooth, SizeValve::Merge, 2.0),
            usize::MAX,
        )
        .unwrap();
        assert_eq!(merge.merge.get((7, 11, 10)), unit * 2);
        assert_eq!(merge.merge.get((7, 12, 10)), 0);
        assert!(merge.drop.is_empty());
    }

    /// A tile's state follows its own members in file order, whether a
    /// flush fans its rows out in one window or in many (superagent, #913):
    /// rows spanning thousands of tiles each are cut into windows, and come
    /// out as if fed one row at a time.
    #[test]
    fn wide_rows_fan_out_in_windows_with_the_same_state() {
        let (zooms, opts) = ([8u8], ExportOptions::default());
        let rows: Vec<Option<RowBox>> = (0..2_000u32)
            .map(|i| {
                let x = f64::from(i % 7);
                let b = if i % 2 == 0 {
                    boxed(-30.0 + x, -20.0, 30.0 + x, 20.0)
                } else {
                    boxed(x, 1.0, x + 1e-4, 1.0001)
                };
                Some(b.into())
            })
            .collect();
        let members: u64 = rows
            .iter()
            .flatten()
            .map(|b| member_tiles_bound(b, 8, &opts))
            .sum();
        assert!(
            members > 2 * FAN_MEMBERS,
            "{members}: the flush must cut windows"
        );
        let mut whole = Scan::new(1);
        feed(&mut whole, &rows, &zooms, &opts);
        whole.flush(&zooms, &opts);
        let mut by_row = Scan::new(1);
        for (i, row) in rows.chunks(1).enumerate() {
            by_row.batch(0, row, &[i as u64], &zooms, &opts);
            by_row.flush(&zooms, &opts);
        }
        assert!(!whole.priced().is_empty());
        assert_eq!(whole.priced(), by_row.priced());
        assert_eq!(whole.take_tile_counts(), by_row.take_tile_counts());
    }

    /// #922: rows followed a batch at a time on one thread leave the state a
    /// scan's parallel flushes do, and rows that reach too many tiles to hold
    /// are not fanned out at all.
    #[test]
    fn rows_fanned_out_by_batch_leave_a_flushs_state() {
        let (opts, zoom) = (ExportOptions::default(), 10);
        // A dense tile, one that shares its edge, a far one, and a wide row.
        let rows: Vec<_> = (0..20_000)
            .map(|i| match i % 11 {
                0 => far(i),
                1 => inside(i / 3),
                _ if i == 9_000 => boxed(-20.0, -20.0, 20.0, 20.0).into(),
                _ => inside(i),
            })
            .collect();
        for valve in [SizeValve::Merge, SizeValve::Drop] {
            let opts = ExportOptions {
                size_valve: valve,
                ..opts.clone()
            };
            let mut flushed = Scan::new(1);
            let mut fanned = Scan::new(1);
            for scan in [&mut flushed, &mut fanned] {
                scan.keep_rows(1 << 20);
            }
            let input: Vec<u64> = (0..).step_by(2).take(rows.len()).collect();
            // Drop follows tiles of points alone.
            let point = |b: &RowBox| {
                let b = &b.all;
                TileBounds::new(b.lng_min, b.lat_min, b.lng_min, b.lat_min).into()
            };
            let rows: Vec<_> = match valve {
                SizeValve::Merge => rows.clone(),
                SizeValve::Drop => rows.iter().map(point).collect(),
            };
            let all: Vec<_> = rows.iter().cloned().map(Some).collect();
            flushed.batch(0, &all, &input, &[zoom], &opts);
            flushed.flush(&[zoom], &opts);
            for (rows, input) in rows.chunks(777).zip(input.chunks(777)) {
                let rows = rows.iter().cloned().zip(input.iter().copied());
                fanned.add(0, &FannedRows::of(rows, zoom, &opts).unwrap(), zoom, &opts);
            }
            assert!(!flushed.levels[0].iter().all(|p| p.dense.is_empty()));
            assert!(fanned.same_state(&flushed), "{valve:?}");
        }
        let world = || boxed(-180.0, -85.0, 180.0, 85.0).into();
        assert!(FannedRows::of([(world(), 0), (world(), 1)].into_iter(), 9, &opts).is_none());
    }

    /// The bound a flush windows by never undercounts the members a row
    /// fans to: inside the world, past 180°.
    #[test]
    fn member_tiles_bound_covers_every_member() {
        let opts = ExportOptions::default();
        let boxes = [
            boxed(10.0, 10.0, 10.0, 10.0),
            boxed(-30.0, -20.0, 30.0, 20.0),
            boxed(179.9, 0.0, 200.0, 1.0),
            boxed(-180.0, -85.0, 180.0, 85.0),
        ];
        let parts = |boxes: &[TileBounds]| {
            let rects = boxes.iter().map(|b| {
                let (min, max) = ((b.lng_min, b.lat_min), (b.lng_max, b.lat_max));
                geo::Geometry::Rect(geo::Rect::new(min, max))
            });
            RowBox::of(&geo::Geometry::GeometryCollection(rects.collect()), 9).unwrap()
        };
        // Few parts, and parts that lie on one another.
        let on_another = [
            boxed(-3.0, -2.0, 3.0, 2.0),
            boxed(-2.0, -3.0, 2.0, 3.0),
            boxed(179.9, 60.0, 200.0, 61.0),
        ];
        let rows = [parts(&boxes[..3]), parts(&on_another)];
        assert!(rows.iter().all(|r| r.parts().len() == 3));
        for b in boxes.map(RowBox::from).into_iter().chain(rows) {
            for zoom in [0u8, 3, 6, 9] {
                let mut n = 0u64;
                for_each_member_key(&b, zoom, &opts, |_| n += 1);
                let bound = member_tiles_bound(&b, zoom, &opts);
                assert!(n <= bound, "{b:?} z{zoom}: {n} members, bound {bound}");
                // The sampler's one-key test agrees with the enumeration.
                let mut keys = HashSet::new();
                for_each_member_key(&b, zoom, &opts, |k| {
                    keys.insert(k);
                });
                let side = 1u32 << zoom;
                for (x, y) in (0..side.min(64)).flat_map(|x| (0..side.min(64)).map(move |y| (x, y)))
                {
                    let k = super::super::tile_key(x, y, zoom);
                    assert_eq!(
                        super::super::scan::is_member_key(&b, zoom, &opts, k),
                        keys.contains(&k),
                        "{b:?} z{zoom} {x},{y}"
                    );
                }
            }
        }
    }

    /// World-covering rows make every tile dense at once: a flush stops
    /// adding dense state at the budget's room, not after (superagent,
    /// #913), and says so for the scan to shed.
    #[test]
    fn a_flush_stops_adding_dense_state_at_its_room() {
        let (zooms, opts) = ([6u8], ExportOptions::default());
        let rows = vec![Some(boxed(-179.0, -80.0, 179.0, 80.0).into()); 1_100];
        let held = |room: u64| {
            let mut scan = Scan::new(1);
            scan.set_room(room);
            feed(&mut scan, &rows, &zooms, &opts);
            scan.flush(&zooms, &opts);
            (scan.outgrew(), scan.resident_bytes())
        };
        let (over, all) = held(u64::MAX);
        assert!(!over);
        let room = all / 16;
        let (over, bounded) = held(room);
        assert!(over, "{all} bytes unbounded, room {room}");
        assert!(
            bounded < all / 4,
            "{bounded} bytes held, room {room} of {all}"
        );
    }
}
