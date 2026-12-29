//! The merge step of the tile size valve (#745, #939): when a tile is over its
//! size limit, join lines and polygons instead of dropping them, so a coverage
//! keeps drawing its whole area, in colours close to its own.
//!
//! A joined feature has the place in the draw order, the id and all the
//! attributes of one of its members, so which features join decides which
//! colours are wrong. What a feature costs to join is how much of the tile
//! changes, times how far its values are from those it takes ([`Weight::cost`]).
//! The features that cost least go first, wherever they are in the tile:
//!
//! 1. **Join**: polygons that do not touch, and any lines, become one feature.
//!    This saves their tags and erases no border.
//! 2. **Dissolve**, if joining does not make enough room: polygons are unioned
//!    with neighbours, on a coarser grid if the outlines alone are too much.
//!
//! So large features, features unlike all near them, and those that lie over or
//! under one of another value stay on their own for as long as there is room.
//!
//! DIVERGENCE FROM TIPPECANOE (`tile.cpp`, `--coalesce-densest-as-needed`):
//! - Tippecanoe joins a feature to the one before it in the input if their gap
//!   is small, whatever their values, and keeps the first one's attributes. Of
//!   the area in tiles over the limit, a quarter to a half took the colour of
//!   another feature that way (#939).
//! - Tippecanoe unions all it merges. Features that do not touch need none:
//!   they share their tags and keep their outlines (#922).
//! - The members are the tile's own. Tippecanoe measures from the previous
//!   feature of the whole layer (`serial.cpp`), which a shard may not have
//!   read (#854). So a tile's groups do not depend on row groups, partitions
//!   or shards.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, BinaryHeap};
use std::sync::{PoisonError, RwLock, RwLockReadGuard};

use foldhash::HashMap;
use geo::{CoordsIter, Geometry};
use rstar::primitives::{GeomWithData, Rectangle};
use rstar::{Envelope, RTree, AABB};

use super::{Member, SharedProps, TileBounds};
use crate::mvt::{EncodedFeatureGeometry, Packed, PropertyRef};

/// The gap of a member with no predecessor in its tile, or with no bbox.
/// Never below any threshold.
pub(super) const GAP_NONE: u64 = u64::MAX;

/// The gap from the point `from` to a bbox, both in world units: the largest
/// squared distance to one of its corners, saturating below [`GAP_NONE`].
pub(super) fn gap_to_box(from: (f64, f64), b: &TileBounds) -> u64 {
    let mut d2_max = 0.0_f64;
    for x in [b.lng_min, b.lng_max] {
        for y in [b.lat_min, b.lat_max] {
            let (dx, dy) = (x - from.0, y - from.1);
            d2_max = d2_max.max(dx * dx + dy * dy);
        }
    }
    // `as` saturates at `u64::MAX`; keep one below so a real gap never reads
    // as GAP_NONE.
    (d2_max as u64).min(GAP_NONE - 1)
}

/// A bbox's centre: the point the next row's gap is measured from
/// (tippecanoe's index point).
pub(super) fn box_centre(b: &TileBounds) -> (f64, f64) {
    (
        f64::midpoint(b.lng_min, b.lng_max),
        f64::midpoint(b.lat_min, b.lat_max),
    )
}

/// The box a member's gap is measured from and to: its feature's, unclipped,
/// in steps of [`Self::STEP`] world units.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct GapBox([i32; 4]);

impl GapBox {
    /// World units a step: `i32` steps reach the copies of the world a
    /// feature past the date line lies in.
    const STEP: f64 = 4.0;
    /// Of a member whose gap nobody reads, or that has none.
    pub(super) const NONE: Self = Self([i32::MAX, i32::MAX, i32::MIN, i32::MIN]);

    /// Of `geom`, placed on the plane.
    pub(super) fn of(geom: &Geometry<f64>) -> Self {
        use geo::BoundingRect;
        geom.bounding_rect().map_or(Self::NONE, |r| {
            let (min, max) = (r.min(), r.max());
            Self::of_box(&TileBounds::new(min.x, min.y, max.x, max.y))
        })
    }

    pub(super) fn of_box(b: &TileBounds) -> Self {
        Self([b.lng_min, b.lat_min, b.lng_max, b.lat_max].map(|v| (v / Self::STEP) as i32))
    }

    pub(super) fn words(self) -> [i32; 4] {
        self.0
    }

    pub(super) fn from_words(words: [i32; 4]) -> Self {
        Self(words)
    }

    /// Boxes whose [`tile_gaps`] in one layer are `(STEP * step)^2`, the
    /// first excepted: it has none.
    #[cfg(test)]
    pub(super) fn stepping(steps: impl IntoIterator<Item = i32>) -> impl Iterator<Item = Self> {
        steps.into_iter().scan(0, |x, step| {
            *x += step;
            Some(Self([*x, 0, *x, 0]))
        })
    }

    /// Its centre's place along the world's Hilbert curve.
    fn curve_key(self) -> u64 {
        let [x0, y0, x1, y1] = self.0.map(i64::from);
        let cell = |a: i64, b: i64| {
            let from_edge = i64::midpoint(a, b) + (1 << 31);
            (from_edge >> 1).min((1 << 31) - 1) as u32
        };
        crate::pmtiles_writer::xy_to_hilbert(31, cell(x0, x1), cell(y0, y1))
    }

    fn bounds(self) -> Option<TileBounds> {
        let [x0, y0, x1, y1] = self.0.map(|v| f64::from(v) * Self::STEP);
        (self != Self::NONE).then(|| TileBounds::new(x0, y0, x1, y1))
    }
}

/// Each member's gap to the member before it, of any kind, in its layer: the
/// gaps the export scan predicts a tile's floor from ([`joined_by_floor`]).
/// `ordered` is one tile's members in `seq` (input) order.
pub(super) fn tile_gaps(ordered: &[&Member]) -> Vec<u64> {
    let mut prev: Option<(u16, (f64, f64))> = None;
    ordered
        .iter()
        .map(|m| {
            let Some(b) = m.bbox.bounds() else {
                return GAP_NONE;
            };
            let gap = match prev {
                Some((layer, from)) if layer == m.layer => gap_to_box(from, &b),
                _ => GAP_NONE,
            };
            prev = Some((m.layer, box_centre(&b)));
            gap
        })
        .collect()
}

/// Which members can merge into which: only lines with lines and polygons
/// with polygons. Points and geometry collections never merge.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum MergeKind {
    Line,
    Polygon,
}

fn merge_kind(g: &Geometry<f64>) -> Option<MergeKind> {
    match g {
        Geometry::Line(_) | Geometry::LineString(_) | Geometry::MultiLineString(_) => {
            Some(MergeKind::Line)
        }
        Geometry::Polygon(_)
        | Geometry::MultiPolygon(_)
        | Geometry::Rect(_)
        | Geometry::Triangle(_) => Some(MergeKind::Polygon),
        Geometry::Point(_) | Geometry::MultiPoint(_) | Geometry::GeometryCollection(_) => None,
    }
}

pub(super) fn is_polygon(member: &Member) -> bool {
    merge_kind(&member.geom) == Some(MergeKind::Polygon)
}

/// Whether it may join others.
pub(super) fn can_join(m: &Member) -> bool {
    class(m).is_some()
}

/// What `m` joins with: the lines or the polygons of its layer. `None` if it
/// stays on its own.
fn class(m: &Member) -> Option<(u16, MergeKind)> {
    let kind = merge_kind(&m.geom).filter(|_| m.bbox != GapBox::NONE)?;
    Some((m.layer, kind))
}

/// How many features `floor`, a threshold the export scan predicted from the
/// gaps in input order, leaves fewer of.
pub(super) fn joined_by_floor(ordered: &[&Member], floor: u64) -> usize {
    let gaps = tile_gaps(ordered);
    ordered
        .iter()
        .zip(gaps)
        .filter(|(m, gap)| *gap < floor && class(m).is_some())
        .count()
}

/// How many of a tile's features join no other.
pub(super) fn alone(ordered: &[&Member]) -> usize {
    ordered.iter().filter(|m| class(m).is_none()).count()
}

/// The fewest features a tile can be joined to: one of each layer's lines and
/// polygons, or `few` beside features that join nothing.
pub(super) fn least(ordered: &[&Member], few: usize) -> usize {
    let classes: BTreeSet<_> = ordered.iter().filter_map(|m| class(m)).collect();
    match alone(ordered) {
        0 => classes.len(),
        alone => alone + few.min((ordered.len() - alone) / 4).max(classes.len()),
    }
}

/// How far two different texts are apart, a feature with a value and one
/// without it, and two numbers with an eighth of the tile's between them.
const APART: u16 = 256;

/// As [`APART`], of a column that hardly repeats a text: it names features
/// more than kinds of them, and leaves the other columns more room.
const NAMES_APART: u16 = 64;

/// A column of more texts than this hardly repeats one.
const MOST_KINDS: usize = 200;

/// Columns compared at once.
const LANES: usize = 8;

/// A column's values as keys whose difference, up to a cap, is how far the
/// values are apart. 0 is a feature without one.
enum Scale<'a> {
    /// By their ranks in a sorted sample.
    Numbers(Vec<f64>),
    /// By their ranks too, as dates have an order.
    Names(Vec<&'a str>),
    /// Any two are as far apart.
    Kinds(Vec<&'a str>),
}

impl Scale<'_> {
    fn key(&self, value: PropertyRef<'_>) -> u16 {
        let rank = |below: usize, all: usize| APART + (below * 8 * usize::from(APART) / all) as u16;
        let key = match self {
            Self::Numbers(all) => number_of(value)
                .map(|n| rank(all.partition_point(|v| v.total_cmp(&n).is_lt()), all.len())),
            Self::Names(all) => {
                text_of(value).map(|text| rank(all.partition_point(|v| *v < text), all.len()))
            }
            Self::Kinds(all) => text_of(value).map(|text| {
                let at = all.binary_search(&text).unwrap_or(all.len());
                (at + 1) as u16 * APART
            }),
        };
        key.unwrap_or(0)
    }
}

fn text_of(value: PropertyRef<'_>) -> Option<&str> {
    match value {
        PropertyRef::String(s) => Some(s),
        PropertyRef::Bool(b) => Some(if b { "true" } else { "false" }),
        _ => None,
    }
}

fn number_of(value: PropertyRef<'_>) -> Option<f64> {
    match value {
        PropertyRef::Float(v) => Some(v.into()),
        PropertyRef::Double(v) => Some(v),
        PropertyRef::Int(v) => Some(v as f64),
        PropertyRef::UInt(v) => Some(v as f64),
        PropertyRef::String(_) | PropertyRef::Bool(_) => None,
    }
}

/// The keys of each member, row by row, and the cap of each column. Columns
/// of one value in all are left out, and rows filled up to whole [`LANES`].
/// Only features of one layer are compared, so layers share columns.
fn value_keys(ordered: &[&Member]) -> (Vec<u16>, Vec<u16>) {
    const SAMPLE: usize = 1024;
    // How many each layer has, how many came by, and how many were sampled.
    let mut layers: BTreeMap<u16, [usize; 3]> = BTreeMap::new();
    for m in ordered {
        layers.entry(m.layer).or_default()[0] += 1;
    }
    let mut columns: BTreeMap<_, (Vec<f64>, Vec<&str>)> = BTreeMap::new();
    for m in ordered {
        let [all, at, sampled] = layers.entry(m.layer).or_default();
        *at += 1;
        if (*at - 1) % all.div_ceil(SAMPLE) > 0 {
            continue;
        }
        *sampled += 1;
        for (name, value) in m.props.iter() {
            let (numbers, texts) = columns.entry((m.layer, name)).or_default();
            numbers.extend(number_of(value));
            texts.extend(text_of(value));
        }
    }
    // Which layer took a column last, and its cap.
    let mut taken: Vec<(u16, u16)> = Vec::new();
    let mut scales: HashMap<(u16, &str), (usize, Scale<'_>)> = HashMap::default();
    for ((layer, name), (mut numbers, mut texts)) in columns {
        let count = texts.len();
        texts.sort_unstable();
        texts.dedup();
        numbers.sort_unstable_by(f64::total_cmp);
        let one = numbers.first().map(|v| v.to_bits()) == numbers.last().map(|v| v.to_bits());
        let all = numbers.len().max(count) == layers[&layer][2];
        let (scale, cap) = match texts.len() {
            0 if one && all => continue,
            0 => (Scale::Numbers(numbers), APART),
            1 if all => continue,
            kinds if kinds > MOST_KINDS || (kinds > 1 && 2 * kinds > count) => {
                (Scale::Names(texts), NAMES_APART)
            }
            _ => (Scale::Kinds(texts), APART),
        };
        let free = taken.iter().position(|&(by, c)| by != layer && c == cap);
        let column = free.unwrap_or(taken.len());
        taken.resize(taken.len().max(column + 1), (layer, cap));
        taken[column].0 = layer;
        scales.insert((layer, name), (column, scale));
    }
    let mut caps: Vec<u16> = taken.into_iter().map(|(_, cap)| cap).collect();
    caps.resize(caps.len().next_multiple_of(LANES), 0);
    let some: Vec<_> = ordered.chunks(1024).collect();
    let keys = crate::owner_map::owner_map(&some, |some| {
        let mut keys = vec![0; some.len() * caps.len()];
        for (i, m) in some.iter().enumerate() {
            for (name, value) in m.props.iter() {
                if let Some((column, scale)) = scales.get(&(m.layer, name)) {
                    keys[i * caps.len() + column] = scale.key(value);
                }
            }
        }
        keys
    });
    (keys.concat(), caps)
}

/// How much of a tile a feature shows in, is under its own values or others
/// in, and shows over others.
#[derive(Clone, Copy, Default)]
struct Weight {
    shows: u64,
    under_own: u64,
    under: u64,
    over: u64,
}

impl Weight {
    /// What it costs to draw it as a part of one `far` from it, which is drawn
    /// `later` or earlier.
    fn cost(self, far: u32, later: bool) -> u64 {
        // It covers what it was under, or uncovers what it was over: some
        // other values, two columns' worth.
        let (own, moved) = if later {
            (self.under_own, self.under)
        } else {
            (0, self.over)
        };
        let far = u64::from(far);
        self.shows * (far + 1) + own * far + moved * 2 * u64::from(APART)
    }
}

impl std::ops::AddAssign for Weight {
    fn add_assign(&mut self, other: Self) {
        self.shows += other.shows;
        self.under_own += other.under_own;
        self.under += other.under;
        self.over += other.over;
    }
}

/// What tells which features of a tile are alike: their values, and where they
/// lie. Taken once a tile, from its features as drawn.
pub(super) struct Alike {
    keys: Vec<u16>,
    /// How far apart the values of each column can be.
    caps: Vec<u16>,
    /// The layer and kind of a line or polygon: only those of one join.
    class: Vec<Option<(u16, MergeKind)>>,
    boxes: Vec<[i32; 4]>,
    /// Which draw nothing.
    blank: Vec<bool>,
    weight: Vec<Weight>,
    /// What went into what, for the features of a join and whether they were
    /// dissolved: a next pass goes on from there.
    made: BTreeMap<(u16, MergeKind, bool), Made>,
}

/// Features that went into others, in this order.
#[derive(Default)]
struct Made {
    /// The most one cost up to here, the feature, and what it went into.
    steps: Vec<(u64, u32, u32)>,
    /// Which features touch, for a dissolve.
    edges: Vec<(u32, u32)>,
}

/// A join on its way: what each feature went into, and with that, how much
/// each shows.
struct State {
    into: Vec<u32>,
    weight: Vec<Weight>,
}

impl State {
    fn step(&mut self, a: u32, b: u32) {
        self.into[a as usize] = b;
        let more = self.weight[a as usize];
        self.weight[b as usize] += more;
    }

    fn is_left(&self, i: u32) -> bool {
        self.into[i as usize] == i
    }

    /// The feature that has the place of `i`.
    fn last(&self, mut i: u32) -> u32 {
        while !self.is_left(i) {
            i = self.into[i as usize];
        }
        i
    }
}

/// How far a tile is joined.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Level {
    /// So many features are left, or a few more.
    pub(super) keep: usize,
    /// Neighbours are unioned, rather than like features joined.
    pub(super) dissolve: bool,
    /// Unioned further, until each shows about so much, in squared units of
    /// the tile's grid. Without `dissolve` it does nothing.
    pub(super) least: u64,
}

/// Runs of cells held at once, some 16 MB at most: a quarter as many are made.
const MOST_RUNS: usize = 1 << 22;

impl Alike {
    /// Of a tile's members in `seq` order, drawn as `units` on the grid of
    /// `extent`.
    pub(super) fn of(ordered: &[&Member], units: &Packed, extent: u32) -> Self {
        let (keys, caps) = value_keys(ordered);
        let class: Vec<_> = ordered.iter().map(|m| class(m)).collect();
        let boxes = units.boxes();
        let blank = boxes.iter().map(Option::is_none).collect();
        let boxes = boxes.into_iter().map(Option::unwrap_or_default).collect();
        let mut alike = Self {
            keys,
            caps,
            class,
            boxes,
            blank,
            weight: Vec::new(),
            made: BTreeMap::new(),
        };
        alike.weight = alike.weights(units, extent);
        alike
    }

    /// Of each feature, in units of its grid: inside the tile alone, as the
    /// next one shows what is in the buffer.
    fn weights(&self, units: &Packed, extent: u32) -> Vec<Weight> {
        /// A tile of more layers of polygons than this is not painted, which
        /// takes one thread. What lies over what is then not known.
        const MOST_DEEP: i64 = 256;
        // A grid finer than 2^16 is measured on one of that, or sums overflow.
        let finer = extent.ilog2().saturating_sub(16);
        let grid = i64::from(extent >> finer);
        let size = |i: usize| {
            let [x0, y0, x1, y1] = self.boxes[i].map(|v| (i64::from(v) >> finer).clamp(0, grid));
            (x1 - x0, y1 - y0)
        };
        let polygons = |i: &usize| matches!(self.class[*i], Some((_, MergeKind::Polygon)));
        let mut polygons: Vec<usize> = (0..self.class.len()).filter(polygons).collect();
        // Each layer is painted on its own: what a map shows of one does not
        // hang on what lies over it in another.
        polygons.sort_by_key(|&i| self.class[i]);
        let area: i64 = polygons.iter().map(|&i| size(i).0 * size(i).1).sum();
        let deep = area / grid.pow(2) > MOST_DEEP;

        let mut painted: Vec<Option<Weight>> = vec![None; self.class.len()];
        // The feature last drawn in each cell of the tile, and if it covers
        // other values there.
        let mut top = vec![(u32::MAX, false); EncodedFeatureGeometry::CELLS];
        // A feature has fewer runs in a row of cells than bytes.
        let most_runs = |i: usize| (size(i).1 * 256 / grid + 1) as usize * units.size(i);
        let mut left = if deep { &[][..] } else { &polygons[..] };
        while !left.is_empty() {
            let mut runs = 0;
            let n = left.iter().take_while(|&&i| {
                let room = runs < MOST_RUNS;
                runs += most_runs(i);
                room
            });
            let (some, after) = left.split_at(n.count());
            left = after;
            let runs = crate::owner_map::owner_map(some, |&i| units.get(i).cells(extent));
            for (&i, cell) in some.iter().zip(runs).flat_map(|(i, runs)| {
                let cells = runs.into_iter().flatten();
                cells.map(move |cell| (i, cell))
            }) {
                let (under, covers) = top[cell];
                let j = under as usize;
                if i == j {
                    continue;
                }
                let mut other = false;
                let of_layer = |j: &usize| self.class.get(*j) == Some(&self.class[i]);
                let hidden = Some(j).filter(of_layer).and_then(|j| painted[j].as_mut());
                if let Some(hidden) = hidden {
                    other = self.values(under) != self.values(i as u32);
                    hidden.shows -= 1;
                    hidden.over -= u64::from(covers);
                    hidden.under += u64::from(other);
                    hidden.under_own += u64::from(!other);
                }
                let weight = painted[i].get_or_insert_default();
                weight.shows += 1;
                weight.over += u64::from(other);
                top[cell] = (i as u32, other);
            }
        }

        // What is in the middle of no cell, or has too long an outline to
        // tell, is as large as its box. On a grid coarser than the cells one
        // counts as a unit.
        let cell = (grid as u64 / 256).max(1).pow(2);
        let weigh = |(i, painted): (usize, Option<Weight>)| {
            let (width, height) = size(i);
            let most = match self.class[i] {
                Some((_, MergeKind::Line)) => width + height,
                _ => width * height,
            } as u64;
            painted.map_or(
                Weight {
                    shows: most / 2,
                    ..Weight::default()
                },
                |cells| Weight {
                    shows: (cells.shows * cell).min(most),
                    under_own: cells.under_own * cell,
                    under: cells.under * cell,
                    over: cells.over * cell,
                },
            )
        };
        let mut weights: Vec<_> = painted.into_iter().enumerate().map(weigh).collect();
        // It takes over the larger `painted`.
        weights.shrink_to_fit();
        weights
    }

    fn values(&self, i: u32) -> &[u16] {
        &self.keys[i as usize * self.caps.len()..][..self.caps.len()]
    }

    /// How far two sets of values are apart.
    fn far(&self, a: &[u16], b: &[u16]) -> u32 {
        // Arrays and no checked sums, for the loop to be one of vectors.
        let of = |values| <[u16]>::as_chunks::<LANES>(values).0.iter();
        let mut sums = [0_u16; LANES];
        for ((a, b), cap) in of(a).zip(of(b)).zip(of(&self.caps)) {
            for lane in 0..LANES {
                let apart = a[lane].abs_diff(b[lane]).min(cap[lane]);
                sums[lane] = sums[lane].saturating_add(apart);
            }
        }
        sums.into_iter().map(u32::from).sum()
    }

    /// Whether the boxes of two features do.
    fn meet(&self, a: usize, b: usize) -> bool {
        let ([ax, ay, au, av], [bx, by, bu, bv]) = (self.boxes[a], self.boxes[b]);
        ax <= bu && bx <= au && ay <= bv && by <= av
    }

    /// Twice the centre of a feature.
    fn centre(&self, i: u32) -> [i64; 2] {
        let [x0, y0, x1, y1] = self.boxes[i as usize].map(i64::from);
        [x0 + x1, y0 + y1]
    }

    /// The tile's features in groups to join, as `level` asks, first the one
    /// whose place and values each has. What `touching` makes, one for each
    /// part of the tile, tells if two of them whose boxes meet share a point on
    /// the grid they are drawn on.
    pub(super) fn groups<T: FnMut(usize, usize) -> bool>(
        &mut self,
        level: Level,
        touching: impl Fn() -> T + Sync,
    ) -> Vec<Vec<usize>> {
        let mut classes: BTreeMap<(u16, MergeKind), Vec<u32>> = BTreeMap::new();
        let mut groups: Vec<Vec<usize>> = Vec::new();
        for (class, i) in self.class.iter().zip(0..) {
            match class {
                Some(class) => classes.entry(*class).or_default().push(i),
                None => groups.push(vec![i as usize]),
            }
        }
        let all: usize = classes.values().map(Vec::len).sum();
        let keep = level.keep.saturating_sub(groups.len());
        for ((layer, kind), some) in classes {
            let left = (keep * some.len() / all).max(1);
            let whole = !level.dissolve || level.least == 0;
            if left >= some.len() && whole {
                groups.extend(some.into_iter().map(|i| vec![i as usize]));
                continue;
            }
            let of = (layer, kind, level.dissolve);
            let mut made = self.made.remove(&of).unwrap_or_default();
            groups.extend(match kind {
                MergeKind::Polygon if level.dissolve => {
                    self.unite(&some, (left, level.least), &mut made, &touching)
                }
                MergeKind::Polygon => self.join(&some, left, &mut made, Some(&touching)),
                MergeKind::Line => self.join(&some, left, &mut made, None::<&fn() -> T>),
            });
            self.made.insert(of, made);
        }
        for group in &mut groups {
            if let Some(draws) = group.iter().position(|&i| !self.blank[i]) {
                if self.blank[group[0]] {
                    group.swap(0, draws);
                }
            }
        }
        groups.sort_unstable_by_key(|group| group[0]);
        groups
    }

    /// `some` as `left` groups, or a few more. If `touching`, none holds two
    /// that touch.
    fn join<T: FnMut(usize, usize) -> bool>(
        &self,
        some: &[u32],
        left: usize,
        made: &mut Made,
        touching: Option<&(impl Fn() -> T + Sync)>,
    ) -> Vec<Vec<usize>> {
        /// How many groups a feature can go to, and how many it tries.
        const GROUPS_A_PART: usize = 32;
        const TRIES: usize = 16;
        let (state, dearest) = self.thin(some, left, &mut made.steps);
        let (mut shown, rest): (Vec<_>, Vec<_>) = some.iter().partition(|&&i| state.is_left(i));
        let parts = shown.len().div_ceil(GROUPS_A_PART);
        let mut parts: Vec<_> = self
            .cut(&mut shown, parts)
            .into_iter()
            .map(|shown| (shown, Vec::new()))
            .collect();
        let mut place = vec![(0, 0); self.class.len()];
        for (part, (shown, _)) in parts.iter().enumerate() {
            for (at, &i) in shown.iter().enumerate() {
                place[i as usize] = (part, at);
            }
        }
        for i in rest {
            let (part, at) = place[state.last(i) as usize];
            parts[part].1.push((i, at));
        }
        let groups = crate::owner_map::owner_map(&parts, |(shown, rest)| {
            let mut touch = touching.map(|touching| touching());
            let mut groups: Vec<_> = shown.iter().map(|&i| vec![i as usize]).collect();
            for &(i, first) in rest {
                let weight = self.weight[i as usize];
                let cost = |to: u32| {
                    let far = self.far(self.values(i), self.values(to));
                    weight.cost(far, to > i)
                };
                let mut free = |at: &usize| {
                    let touch = &mut touch;
                    !groups[*at].iter().any(|&j| {
                        touch
                            .as_mut()
                            .is_some_and(|touch| self.meet(j, i as usize) && touch(j, i as usize))
                    })
                };
                let first = Some(first).filter(|&at| cost(shown[at]) <= dearest);
                let at = first.filter(&mut free).or_else(|| {
                    let near = shown.iter().zip(0..).map(|(&to, at)| (cost(to), at));
                    let mut near: Vec<_> = near.filter(|near| near.0 <= dearest).collect();
                    near.sort_unstable();
                    near.into_iter().map(|near| near.1).take(TRIES).find(free)
                });
                match at {
                    Some(at) => groups[at].push(i as usize),
                    None => groups.push(vec![i as usize]),
                }
            }
            groups
        });
        groups.concat()
    }

    /// `some` after the first `steps`, up to `left` of them.
    fn state(&self, some: usize, left: usize, steps: &[(u64, u32, u32)]) -> (State, u64) {
        let mut state = State {
            into: (0..self.class.len() as u32).collect(),
            weight: self.weight.clone(),
        };
        let steps = &steps[..steps.len().min(some - left)];
        steps.iter().for_each(|&(_, a, b)| state.step(a, b));
        (state, steps.last().map_or(0, |step| step.0))
    }

    /// Lets all but `left` of `some` go into others, and gives the most one of
    /// them costs: the ones whose loss changes least of what the tile shows go
    /// first.
    fn thin(&self, some: &[u32], left: usize, steps: &mut Vec<(u64, u32, u32)>) -> (State, u64) {
        /// Features compared with each other.
        const PART: usize = 64;
        let (mut state, mut dearest) = self.state(some.len(), left, steps);
        steps.reserve_exact((some.len() - left).saturating_sub(steps.len()));
        let mut some = some.to_vec();
        some.retain(|&i| state.is_left(i));
        while some.len() > left {
            let parts = some.len().div_ceil(PART);
            let parts = self.cut(&mut some, parts);
            // Twice its share, as some have more that cost little.
            let most = 2 * (some.len() - left) / parts.len() + 1;
            let gone = crate::owner_map::owner_map(&parts, |part| {
                self.thin_part(part, most, &state.weight)
            });
            let mut gone = gone.concat();
            gone.sort_unstable();
            gone.truncate(some.len() - left);
            for (cost, _, a, b) in gone {
                dearest = cost.max(dearest);
                steps.push((dearest, a, b));
                state.step(a, b);
            }
            some.retain(|&i| state.is_left(i));
        }
        // Not needed again, and as large as a tile.
        state.weight = Vec::new();
        (state, dearest)
    }

    /// Which of `part` go first, up to `most` of them: the cost of the
    /// dearest so far, how many went before, the feature, and what it goes
    /// into.
    fn thin_part(
        &self,
        part: &[u32],
        most: usize,
        weight: &[Weight],
    ) -> Vec<(u64, usize, u32, u32)> {
        const LEFT: usize = 16;
        let mut weight: Vec<_> = part.iter().map(|&i| weight[i as usize]).collect();
        let centres: Vec<_> = part.iter().map(|&i| self.centre(i)).collect();
        // Column by column, to compare one with all others at once.
        let columns: Vec<(u16, Vec<u16>)> = (self.caps.iter().enumerate())
            .filter(|(_, cap)| **cap > 0)
            .map(|(c, cap)| (*cap, part.iter().map(|&i| self.values(i)[c]).collect()))
            .collect();
        let mut far = vec![0_u16; part.len()];
        // What it costs to join `a` to the best of `there`, how far that lies,
        // which it is, and how far apart their values are.
        let mut nearest_of = |a: usize, there: &[usize], weight: Weight| {
            far.fill(0);
            for (cap, column) in &columns {
                let own = column[a];
                for (far, value) in far.iter_mut().zip(column) {
                    *far = far.saturating_add(value.abs_diff(own).min(*cap));
                }
            }
            let ([x, y], mut best) = (centres[a], (u64::MAX, 0, 0, 0));
            // The cost goes up evenly with how far the values are.
            let costs = [false, true].map(|later| {
                let none = weight.cost(0, later);
                (none, weight.cost(1, later) - none)
            });
            for &b in there {
                let (none, each) = costs[usize::from(b > a)];
                let cost = none + each * u64::from(far[b]);
                if cost <= best.0 && b != a {
                    let [u, v] = centres[b];
                    best = best.min((cost, x.abs_diff(u) + y.abs_diff(v), b, far[b].into()));
                }
            }
            best
        };
        let mut there: Vec<usize> = (0..part.len()).collect();
        let mut nearest: Vec<_> = there
            .iter()
            .map(|&a| nearest_of(a, &there, weight[a]))
            .collect();
        let costs = nearest.iter().zip(0..).map(|(n, a)| Reverse((n.0, a)));
        let mut next: BinaryHeap<_> = costs.collect();
        let mut gone = Vec::with_capacity(part.len());
        let mut dearest = 0;
        while gone.len() < most && there.len() > (part.len() / LEFT).max(1) {
            let Some(Reverse((was, a))) = next.pop() else {
                break;
            };
            let (cost, _, b, _) = nearest[a];
            if there.binary_search(&b).is_err() {
                nearest[a] = nearest_of(a, &there, weight[a]);
            } else if was == cost {
                there.retain(|&i| i != a);
                let more = weight[a];
                weight[b] += more;
                let (_, _, to, far) = nearest[b];
                nearest[b].0 = weight[b].cost(far, to > b);
                dearest = cost.max(dearest);
                gone.push((dearest, gone.len(), part[a], part[b]));
                continue;
            }
            next.push(Reverse((nearest[a].0, a)));
        }
        gone
    }

    /// `some` as `left` groups of neighbours: again and again, the features
    /// whose loss changes least go into one they touch. Then so do those that
    /// show less than `least`, if two are as far apart as most that touch.
    fn unite<T: FnMut(usize, usize) -> bool>(
        &self,
        some: &[u32],
        (left, least): (usize, u64),
        made: &mut Made,
        touching: &(impl Fn() -> T + Sync),
    ) -> Vec<Vec<usize>> {
        if made.edges.is_empty() {
            made.edges = self.neighbours(some, touching);
        }
        let (mut state, _) = self.state(some.len(), left, &made.steps);
        let mut count = some.iter().filter(|&&i| state.is_left(i)).count();
        made.steps.reserve_exact(count.saturating_sub(left));
        let mut edges = Vec::new();
        if count > left || least > 0 {
            edges.clone_from(&made.edges);
        }
        // How far apart values are is by the tile's own: its median makes
        // costs of two tiles compare.
        let cheap = if least > 0 && !edges.is_empty() {
            let far = |&(a, b): &(u32, u32)| u64::from(self.far(self.values(a), self.values(b)));
            let mut far: Vec<_> = edges.iter().map(far).collect();
            let middle = far.len() / 2;
            least.saturating_mul(1 + *far.select_nth_unstable(middle).1)
        } else {
            0
        };
        while count > left || cheap > 0 {
            for (a, b) in &mut edges {
                let of = (state.last(*a), state.last(*b));
                (*a, *b) = (of.0.min(of.1), of.0.max(of.1));
            }
            edges.retain(|(a, b)| a != b);
            edges.sort_unstable();
            edges.dedup();
            let some: Vec<_> = edges.chunks(4096).collect();
            let costs = crate::owner_map::owner_map(&some, |some| {
                let costs = some.iter().map(|&(a, b)| {
                    let far = self.far(self.values(a), self.values(b));
                    let cost = |a: u32, b| (state.weight[a as usize].cost(far, b > a), a, b);
                    [cost(a, b), cost(b, a)]
                });
                costs.collect::<Vec<_>>()
            });
            let mut best = vec![(u64::MAX, 0, 0); self.class.len()];
            for cost in costs.into_iter().flatten().flatten() {
                let best = &mut best[cost.1 as usize];
                *best = cost.min(*best);
            }
            best.retain(|best| best.0 < u64::MAX);
            best.sort_unstable();
            // Only the last rounds have to choose well.
            let most = if count > 4 * left {
                best.len()
            } else {
                best.len() / 2
            };
            let most = if count > left {
                most.clamp(1, count - left)
            } else {
                best.partition_point(|best| best.0 < cheap)
            };
            if most == 0 || best.is_empty() {
                break;
            }
            let mut grew = vec![false; self.class.len()];
            for (cost, a, b) in best.into_iter().take(most) {
                if !grew[a as usize] && state.is_left(b) {
                    grew[b as usize] = true;
                    state.step(a, b);
                    made.steps.push((cost, a, b));
                    count -= 1;
                }
            }
        }
        let mut groups: BTreeMap<u32, Vec<usize>> = BTreeMap::new();
        for &i in some {
            let shown = state.last(i);
            let group = groups.entry(shown).or_insert_with(|| vec![shown as usize]);
            if shown != i {
                group.push(i as usize);
            }
        }
        groups.into_values().collect()
    }

    /// Which of `some` touch, and each with the next along the Hilbert curve,
    /// for one that touches nothing.
    fn neighbours<T: FnMut(usize, usize) -> bool>(
        &self,
        some: &[u32],
        touching: &(impl Fn() -> T + Sync),
    ) -> Vec<(u32, u32)> {
        /// How many of those near it a feature is a neighbour of. Only one
        /// in a stack has more of its size or larger.
        const MOST_NEAR: usize = 32;
        let envelope = |i: u32| {
            let [x0, y0, x1, y1] = self.boxes[i as usize].map(i64::from);
            AABB::from_corners([x0, y0], [x1, y1])
        };
        let boxes = some.iter().map(|&i| {
            let around = envelope(i);
            GeomWithData::new(
                Rectangle::from_corners(around.lower(), around.upper()),
                (around.area(), i),
            )
        });
        let tree = RTree::bulk_load(boxes.collect());
        // Near ones together, whose outlines a thread then has at hand.
        let mut line = some.to_vec();
        line.sort_by_cached_key(|&i| {
            let at = |v: i64| (v + (1 << 20)).clamp(0, (1 << 22) - 1) as u32;
            let [x, y] = self.centre(i).map(at);
            (crate::pmtiles_writer::xy_to_hilbert(22, x, y), i)
        });
        let parts: Vec<_> = line.chunks(256).collect();
        let edges = crate::owner_map::owner_map(&parts, |part| {
            let mut touch = touching();
            let mut edges = Vec::new();
            for &a in *part {
                let around = envelope(a);
                let near = tree.locate_in_envelope_intersecting(&around);
                // Each pair once, from the smaller, as a large one has many.
                let near = near.take(MOST_NEAR).map(|b| b.data);
                let larger = near.filter(|&b| b > (around.area(), a));
                edges.extend(
                    larger
                        .map(|(_, b)| (a, b))
                        .filter(|&(a, b)| touch(a as usize, b as usize)),
                );
            }
            edges
        });
        let mut edges = edges.concat();
        edges.extend(line.windows(2).map(|w| (w[0], w[1])));
        edges
    }

    /// `some` halved into `parts` by place, each in order.
    fn cut(&self, some: &mut [u32], parts: usize) -> Vec<Vec<u32>> {
        if parts <= 1 || some.len() <= 1 {
            some.sort_unstable();
            return vec![some.to_vec()];
        }
        let spread = |axis: usize| {
            let places = || some.iter().map(|&i| self.centre(i)[axis]);
            places().max().unwrap_or(0) - places().min().unwrap_or(0)
        };
        let axis = usize::from(spread(1) > spread(0));
        let middle = some.len() / 2;
        some.select_nth_unstable_by_key(middle, |&i| (self.centre(i)[axis], i));
        let before = (parts * middle + some.len() / 2) / some.len();
        let before = before.clamp(1, parts - 1);
        let (a, b) = some.split_at_mut(middle);
        let mut all = self.cut(a, before);
        all.append(&mut self.cut(b, parts - before));
        all
    }
}

/// A tile feature after merging: a kept member and the members whose parts it
/// now carries besides its own.
pub(super) struct Merged<'a> {
    pub(super) target: &'a Member,
    /// Where its members' geometries are, if not on them.
    pub(super) source: Option<&'a Source>,
    ordered: &'a [&'a Member],
    /// How many members were merged into this one.
    pub(super) absorbed: usize,
    /// The members its geometry is made of, as indices into the `ordered` slice
    /// it is made from: the kept member, then each merged one in the order its
    /// parts are appended (#758).
    pub(super) members: Vec<usize>,
}

impl<'a> Merged<'a> {
    /// The features of `ordered`, a tile's members in `seq` order, joined as
    /// `groups` say. The first of each is kept.
    pub(super) fn all(ordered: &'a [&'a Member], groups: Vec<Vec<usize>>) -> Vec<Self> {
        #[cfg(test)]
        crate::valve_counter::note(|c| c.coalesce_calls += 1);
        let merged = groups.into_iter().map(|members| Self {
            target: ordered[members[0]],
            source: None,
            ordered,
            absorbed: members.len() - 1,
            members,
        });
        merged.collect()
    }

    /// If it can be joined to others.
    pub(super) fn joins(&self) -> bool {
        class(self.target).is_some()
    }

    /// Each on its own.
    pub(super) fn none(ordered: &'a [&'a Member]) -> Vec<Self> {
        Self::all(ordered, (0..ordered.len()).map(|i| vec![i]).collect())
    }

    /// Its members along the Hilbert curve, so that a union of some at a time
    /// takes neighbours.
    pub(super) fn near_first(&self) -> Vec<usize> {
        let mut members = self.members.clone();
        members.sort_by_cached_key(|&i| self.ordered[i].bbox.curve_key());
        members
    }

    pub(super) fn is_polygon(&self) -> bool {
        is_polygon(self.target)
    }

    /// Encode its geometry for a tile. The parts are never concatenated: on
    /// a coarse tile of a coverage that held most of the tile's coordinates a
    /// second time.
    pub(super) fn encode(
        &self,
        tb: &TileBounds,
        extent: u32,
        diagnostics: &crate::diagnostics::Diagnostics,
    ) -> EncodedFeatureGeometry {
        let source = self.source.map(Source::read);
        let geom = |&i: &usize| match &source {
            Some(geoms) => &geoms[i],
            None => &self.ordered[i].geom,
        };
        if self.absorbed == 0 {
            return EncodedFeatureGeometry::encode(geom(&self.members[0]), tb, extent, diagnostics);
        }
        let parts = self.members.iter().map(geom);
        EncodedFeatureGeometry::encode_merged(parts, tb, extent, diagnostics)
    }

    /// The width and height of its members, together. By their boxes: a pass
    /// may have released their geometries.
    pub(super) fn size(&self) -> f64 {
        let boxes = self.members.iter().map(|&i| self.ordered[i].bbox.0);
        let all = boxes.fold(GapBox::NONE.0, |a, b| {
            [
                a[0].min(b[0]),
                a[1].min(b[1]),
                a[2].max(b[2]),
                a[3].max(b[3]),
            ]
        });
        let b = GapBox(all).bounds();
        b.map_or(0.0, |b| b.lng_max - b.lng_min + b.lat_max - b.lat_min)
    }

    /// Same count as the concatenated geometry, without deep copies just
    /// to decide whether encoding is large enough to parallelize.
    pub(super) fn coords_count(&self) -> usize {
        if let Some(source) = self.source {
            return self
                .members
                .iter()
                .map(|&i| source.coords[i] as usize)
                .sum();
        }
        if self.absorbed == 0 {
            return self.target.geom.coords_count();
        }
        self.members
            .iter()
            .map(|&i| match &self.ordered[i].geom {
                Geometry::Rect(_) => 5,
                Geometry::Triangle(_) => 4,
                g => g.coords_count(),
            })
            .sum()
    }

    pub(super) fn props(&self) -> &SharedProps {
        &self.target.props
    }
}

/// The geometries of a tile of polygons, taken off its members so that they
/// can go once a pass has drawn them: the passes after work on what it drew,
/// and an open tile held 16 bytes for each of its millions of source points.
pub(super) struct Source {
    geoms: RwLock<Vec<Geometry<f64>>>,
    coords: Vec<u32>,
}

impl Source {
    /// The coordinates a tile holds from which it is worth it: 32 MiB. A usual
    /// tile fits at once and would only pay for the move. Unit tests take all.
    const HEAVY: usize = if cfg!(test) { 1 } else { 1 << 21 };

    /// Those of `members`, in `seq` order if `sort`, which keep an empty
    /// polygon each. `None`, and nothing taken, if they hold little, or some
    /// are not polygons: those are drawn again from their source.
    pub(super) fn take(members: &mut [Member], sort: bool) -> Option<Self> {
        let mut members: Vec<&mut Member> = members.iter_mut().collect();
        if sort {
            members.sort_unstable_by_key(|m| m.seq);
        }
        let polygons =
            |m: &&mut Member| matches!(m.geom, Geometry::Polygon(_) | Geometry::MultiPolygon(_));
        let coords = || members.iter().map(|m| m.geom.coords_count());
        if !members.iter().all(polygons) || coords().sum::<usize>() < Self::HEAVY {
            return None;
        }
        let empty = || Geometry::Polygon(geo::Polygon::new(geo::LineString::new(vec![]), vec![]));
        let coords = coords().map(|n| n as u32).collect();
        let geoms = members
            .iter_mut()
            .map(|m| std::mem::replace(&mut m.geom, empty()));
        Some(Self {
            geoms: RwLock::new(geoms.collect()),
            coords,
        })
    }

    fn read(&self) -> RwLockReadGuard<'_, Vec<Geometry<f64>>> {
        self.geoms.read().unwrap_or_else(PoisonError::into_inner)
    }

    /// Give them back: every member is drawn.
    pub(super) fn release(&self) {
        #[cfg(test)]
        crate::valve_counter::note(|c| c.released += self.read().len());
        drop(std::mem::take(
            &mut *self.geoms.write().unwrap_or_else(PoisonError::into_inner),
        ));
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use geo::{
        coord, line_string, point, polygon, LineString, MultiLineString, MultiPolygon, Polygon,
        Rect,
    };

    use super::*;

    fn gap_to_rect(from: (f64, f64), rect: &Rect<f64>) -> u64 {
        {
            let (min, max) = (rect.min(), rect.max());
            gap_to_box(from, &TileBounds::new(min.x, min.y, max.x, max.y))
        }
    }

    fn member(seq: u64, geom: Geometry<f64>, layer: u16) -> Member {
        Member {
            key: 0,
            seq,
            rank: super::super::point_rank(seq),
            bbox: GapBox::of(&geom),
            geom,
            props: SharedProps::new(vec![(Arc::from("n"), crate::mvt::PropertyValue::UInt(seq))]),
            id: Some(seq * 10),
            layer,
        }
    }

    fn square(x: f64) -> Geometry<f64> {
        Geometry::Polygon(polygon![
            (x: x, y: 0.0), (x: x + 1.0, y: 0.0), (x: x + 1.0, y: 1.0), (x: x, y: 1.0), (x: x, y: 0.0)
        ])
    }

    fn line(x: f64) -> Geometry<f64> {
        Geometry::LineString(line_string![(x: x, y: 0.0), (x: x + 1.0, y: 1.0)])
    }

    /// The one multi-geometry `m` draws: the target's parts, then every absorbed
    /// member's. The encoder's reference: it never builds it.
    fn concat_geometry(m: &Merged<'_>) -> Geometry<f64> {
        let target = &m.target.geom;
        if m.absorbed == 0 {
            return target.clone();
        }
        let absorbed = m.members[1..].iter().map(|&i| m.ordered[i]);
        match merge_kind(target) {
            Some(MergeKind::Polygon) => {
                let mut polys: Vec<Polygon<f64>> = Vec::new();
                push_polygons(target, &mut polys);
                for m in absorbed {
                    push_polygons(&m.geom, &mut polys);
                }
                Geometry::MultiPolygon(MultiPolygon(polys))
            }
            Some(MergeKind::Line) => {
                let mut lines: Vec<LineString<f64>> = Vec::new();
                push_lines(target, &mut lines);
                for m in absorbed {
                    push_lines(&m.geom, &mut lines);
                }
                Geometry::MultiLineString(MultiLineString(lines))
            }
            // Points and collections are never merge targets.
            None => target.clone(),
        }
    }

    fn push_polygons(g: &Geometry<f64>, out: &mut Vec<Polygon<f64>>) {
        match g {
            Geometry::Polygon(p) => out.push(p.clone()),
            Geometry::MultiPolygon(mp) => out.extend(mp.0.iter().cloned()),
            Geometry::Rect(r) => out.push(r.to_polygon()),
            Geometry::Triangle(t) => out.push(t.to_polygon()),
            _ => {}
        }
    }

    fn push_lines(g: &Geometry<f64>, out: &mut Vec<LineString<f64>>) {
        match g {
            Geometry::LineString(l) => out.push(l.clone()),
            Geometry::MultiLineString(ml) => out.extend(ml.0.iter().cloned()),
            Geometry::Line(l) => out.push(LineString::from(vec![l.start, l.end])),
            _ => {}
        }
    }

    /// A merged feature encodes to what its concatenated geometry does:
    /// polygons that overlap, touch, have a hole or vanish on the grid, and
    /// lines of one part, of many, and too short to draw.
    #[test]
    fn a_merged_feature_encodes_as_its_concatenation() {
        let tb = TileBounds::new(0., 0., 64., 64.);
        let shift = |g: Geometry<f64>, x: f64| {
            use geo::MapCoords;
            g.map_coords(|c| coord! { x: c.x * 4. + x, y: c.y * 4. + 7. })
        };
        let hole = Geometry::Polygon(Polygon::new(
            LineString::from(vec![(0., 0.), (9., 0.), (9., 9.), (0., 9.), (0., 0.)]),
            vec![LineString::from(vec![
                (3., 3.),
                (6., 3.),
                (6., 6.),
                (3., 3.),
            ])],
        ));
        let tiny = Geometry::Rect(geo::Rect::new((40., 40.), (40.0001, 40.0001)));
        let polygons = [
            shift(square(0.), 1.),
            shift(square(0.), 3.),
            Geometry::MultiPolygon(MultiPolygon(vec![])),
            hole,
            tiny.clone(),
            Geometry::MultiPolygon(MultiPolygon(
                [shift(square(0.), 20.), shift(square(0.), 24.)]
                    .map(|g| Polygon::try_from(g).unwrap())
                    .to_vec(),
            )),
        ];
        let part = LineString::from(vec![(5., 5.), (9., 30.), (2., 1.)]);
        let point = LineString::from(vec![(5., 5.)]);
        let lines = [
            shift(line(0.), 1.),
            Geometry::MultiLineString(MultiLineString(vec![part.clone(), point.clone(), part])),
            Geometry::LineString(point.clone()),
            Geometry::Line(geo::Line::new((1., 2.), (3., 4.))),
        ];
        let empty = || Geometry::MultiPolygon(MultiPolygon(vec![]));
        for (geoms, drawn) in [
            (polygons.to_vec(), true),
            (lines.to_vec(), true),
            (vec![tiny.clone(), tiny], false),
            (
                vec![
                    Geometry::LineString(point.clone()),
                    Geometry::LineString(point),
                ],
                false,
            ),
            (vec![empty(), empty()], false),
        ] {
            let ms: Vec<Member> = (0..).zip(geoms).map(|(i, g)| member(i, g, 0)).collect();
            let ordered: Vec<&Member> = ms.iter().collect();
            let merged = Merged::all(&ordered, vec![(0..ordered.len()).collect()]);
            assert_eq!(merged.len(), 1);
            let silent = &crate::diagnostics::Diagnostics::silent();
            let whole = concat_geometry(&merged[0]);
            let want = EncodedFeatureGeometry::encode(&whole, &tb, 4096, silent);
            let got = merged[0].encode(&tb, 4096, silent);
            assert_eq!(matches!(got, EncodedFeatureGeometry::Parts(_)), drawn);
            assert_eq!(got, want);
        }
    }

    #[test]
    fn mutation_regression_merged_coords_count() {
        // An unabsorbed Rect has four coordinates; once concatenated it is
        // represented by a closed five-coordinate polygon ring.
        let ms = [
            member(0, Geometry::Rect(geo::Rect::new((0., 0.), (1., 1.))), 0),
            member(
                1,
                Geometry::Triangle(geo::Triangle::new(
                    coord! { x: 2., y: 0. },
                    coord! { x: 3., y: 0. },
                    coord! { x: 2., y: 1. },
                )),
                0,
            ),
            member(2, square(4.), 0),
        ];
        let ordered: Vec<_> = ms.iter().collect();
        let separate = Merged::none(&ordered);
        assert_eq!(
            separate
                .iter()
                .map(Merged::coords_count)
                .collect::<Vec<_>>(),
            [4, 3, 5]
        );
        let merged = Merged::all(&ordered, vec![(0..ordered.len()).collect()]);
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].absorbed, 2);
        assert_eq!(merged[0].coords_count(), 14);
        assert_eq!(concat_geometry(&merged[0]).coords_count(), 14);
    }

    #[test]
    fn mutation_regression_tile_feature_coords_count_forwards() {
        use super::super::TileFeature;

        fn count<T: TileFeature>(feature: T) -> usize {
            feature.coords_count()
        }

        let ms = [member(0, line(0.), 0), member(1, line(2.), 0)];
        let ordered: Vec<_> = ms.iter().collect();
        for (group, expected) in [(vec![0], 2), (vec![0, 1], 4)] {
            let merged = Merged::all(&ordered, vec![group]);
            assert_eq!(TileFeature::coords_count(&merged[0]), expected);
            assert_eq!(count(&merged[0]), expected);
        }
    }

    #[test]
    fn gap_is_the_farthest_corner_squared() {
        let from = (0.0, 0.0);
        let near = Rect::new(coord! { x: 0.0, y: 0.0 }, coord! { x: 3.0, y: 4.0 });
        assert_eq!(gap_to_rect(from, &near), 25);
        let far = Rect::new(coord! { x: -30.0, y: -40.0 }, coord! { x: 3.0, y: 4.0 });
        assert_eq!(gap_to_rect(from, &far), 2500);
    }

    #[test]
    fn gap_saturates_below_gap_none() {
        const H: f64 = crate::world::HALF_WORLD;
        let from = (-H, H);
        let world = Rect::new(coord! { x: -H, y: -H }, coord! { x: H, y: H });
        // dx² + dy² is 2^65 here, past u64.
        assert_eq!(gap_to_rect(from, &world), GAP_NONE - 1);
    }

    /// The gaps of features `x`, 400 units wide, in one tile.
    fn gaps_at(xs: &[(f64, u16)]) -> Vec<u64> {
        let ms: Vec<Member> = xs
            .iter()
            .map(|&(x, layer)| {
                let rect = Rect::new(coord! { x: x, y: 0.0 }, coord! { x: x + 400.0, y: 400.0 });
                member(0, rect.into(), layer)
            })
            .collect();
        tile_gaps(&ms.iter().collect::<Vec<_>>())
    }

    #[test]
    fn a_gap_runs_from_the_member_before_in_the_layer() {
        let gap = |from: f64, x: f64| {
            let b = TileBounds::new(x, 0.0, x + 400.0, 400.0);
            gap_to_box((from + 200.0, 200.0), &b)
        };
        assert_eq!(
            gaps_at(&[(0.0, 0), (1000.0, 0), (-800.0, 0), (0.0, 1), (4000.0, 1)]),
            [
                GAP_NONE,
                gap(0.0, 1000.0),
                gap(1000.0, -800.0),
                GAP_NONE,
                gap(0.0, 4000.0)
            ]
        );
    }

    /// A feature past the date line keeps its place, two worlds out.
    #[test]
    fn a_box_past_the_world_keeps_its_place() {
        let far = 1.5 * crate::world::WORLD;
        assert_eq!(
            gaps_at(&[(far, 0), (far + 1000.0, 0)]),
            gaps_at(&[(0.0, 0), (1000.0, 0)])
        );
    }

    #[test]
    fn a_member_without_a_box_has_no_gap_and_is_no_predecessor() {
        let mut a = member(0, square(0.0), 0);
        let b = member(1, square(8.0), 0);
        a.bbox = GapBox::NONE;
        assert_eq!(tile_gaps(&[&b, &a, &b])[1], GAP_NONE);
        assert_eq!(tile_gaps(&[&b, &a, &b])[2], tile_gaps(&[&b, &b])[1]);
    }

    use crate::mvt::PropertyValue;

    /// The members of a tile, drawn, and how its valve groups them.
    struct Tile {
        ms: Vec<Member>,
        units: Packed,
    }

    impl Tile {
        /// Of features at places in tile units, each with its attributes.
        fn new(
            features: impl IntoIterator<Item = (Geometry<f64>, u16, Vec<(&'static str, PropertyValue)>)>,
        ) -> Self {
            let mut units = Packed::default();
            let ms = features
                .into_iter()
                .zip(0..)
                .map(|((geom, layer, props), i)| {
                    let mut m = member(i, geom, layer);
                    let tb = TileBounds::new(0., 0., 4096., 4096.);
                    let silent = &crate::diagnostics::Diagnostics::silent();
                    units.push(&EncodedFeatureGeometry::encode(&m.geom, &tb, 4096, silent));
                    m.props = SharedProps::new(
                        props.into_iter().map(|(k, v)| (Arc::from(k), v)).collect(),
                    );
                    m
                });
            let ms = ms.collect();
            Self { ms, units }
        }

        fn touch(&self) -> impl FnMut(usize, usize) -> bool + '_ {
            let mut touching = crate::mvt::Touching::new(&self.units);
            move |a, b| touching.touch(a, b)
        }

        fn groups(&self, keep: usize, dissolve: bool) -> Vec<Vec<usize>> {
            let ordered: Vec<&Member> = self.ms.iter().collect();
            let mut alike = Alike::of(&ordered, &self.units, 4096);
            let level = Level {
                keep,
                dissolve,
                least: 0,
            };
            alike.groups(level, || self.touch())
        }
    }

    fn cell(x: usize, y: usize, side: usize) -> Geometry<f64> {
        let at = |x: usize, y: usize| coord! { x: (x * side) as f64, y: (y * side) as f64 };
        Rect::new(at(x, y), at(x + 1, y + 1)).to_polygon().into()
    }

    /// A coverage of `n` by `n` cells, each of the kind `kind` names.
    fn coverage(
        n: usize,
        kind: impl Fn(usize, usize) -> Vec<(&'static str, PropertyValue)>,
    ) -> Tile {
        let cells = (0..n * n).map(|i| (i % n, i / n));
        Tile::new(cells.map(|(x, y)| (cell(x, y, 4096 / n), 0, kind(x, y))))
    }

    fn mixed(x: usize, y: usize) -> u64 {
        xxhash_rust::xxh3::xxh3_64(&(x * 1_000 + y).to_le_bytes())
    }

    /// Every feature is in one group, those of a group are of one layer and
    /// kind, and no two polygons of one touch. What does not join is alone.
    #[test]
    fn every_feature_is_in_one_group_that_can_be_drawn() {
        for keep in [0, 1, 100, 700, 5_000] {
            let kinds = |x: usize, y: usize| {
                let (geom, layer) = (cell(x, y, 100), (y % 2) as u16);
                match mixed(x, y) % 8 {
                    0 => (Geometry::Point(point!(x: 5.0, y: 5.0)), layer),
                    1 | 2 => (line((x * 100) as f64), layer),
                    3 => (Geometry::GeometryCollection(vec![geom].into()), layer),
                    _ => (geom, layer),
                }
            };
            let tile = Tile::new((0..1_600).map(|i| {
                let (geom, layer) = kinds(i % 40, i / 40);
                let value = PropertyValue::UInt(mixed(i, 1) % 9);
                (geom, layer, vec![("value", value)])
            }));
            let groups = tile.groups(keep, false);
            let mut touch = tile.touch();
            let class = |i: usize| (merge_kind(&tile.ms[i].geom), tile.ms[i].layer);
            for group in &groups {
                assert!(group.iter().all(|&i| class(i) == class(group[0])));
                assert!(group.len() == 1 || class(group[0]).0.is_some());
                if class(group[0]).0 == Some(MergeKind::Polygon) {
                    for (n, &a) in group.iter().enumerate() {
                        assert!(!group[..n].iter().any(|&b| touch(b, a)), "{keep}");
                    }
                }
            }
            assert!(groups.windows(2).all(|w| w[0][0] < w[1][0]));
            let mut all = groups.concat();
            all.sort_unstable();
            assert!(all.into_iter().eq(0..1_600));
            assert!(keep < 1_600 || groups.len() == 1_600);
        }
    }

    /// Joined to a tenth, features keep their own kind, or a number near
    /// theirs, whichever columns of ids lie beside it (#939).
    #[test]
    fn like_features_join() {
        let tile = coverage(64, |x, y| {
            vec![
                ("id", PropertyValue::UInt((y * 64 + x) as u64)),
                ("name", PropertyValue::String(format!("{x} {y}"))),
                (
                    "kind",
                    PropertyValue::String(format!("{}", mixed(x, y) % 4)),
                ),
            ]
        });
        let kind = |i: usize| mixed(i % 64, i / 64) % 4;
        let groups = tile.groups(400, false);
        assert!(groups.len() < 800, "{}", groups.len());
        let wrong = groups
            .iter()
            .flat_map(|g| g.iter().filter(|&&i| kind(i) != kind(g[0])));
        assert!(wrong.count() < 64 * 64 / 50);
        let price = |x: usize, y: usize| (mixed(x, y) % 100_000) as f64;
        // Hardly two have the same price, in whole numbers or as text either.
        let whole = |v: f64| PropertyValue::Int(v as i64);
        let text = |v: f64| PropertyValue::String(format!("{v:05}"));
        for value in [PropertyValue::Double as fn(f64) -> _, whole, text] {
            let tile = coverage(64, |x, y| vec![("price", value(price(x, y)))]);
            let groups = tile.groups(400, false);
            let of = |i: usize| price(i % 64, i / 64);
            let off = groups
                .iter()
                .flat_map(|g| g.iter().map(|&i| (of(i) - of(g[0])).abs()));
            let mean = off.sum::<f64>() / 4096.0;
            assert!(mean < 12_000.0, "{mean}");
        }
    }

    /// Polygons under the floor join until each piece shows as much, and larger
    /// ones stay as they are, whatever else is in their tile (#768).
    #[test]
    fn a_piece_floor_joins_what_shows_less_and_nothing_else() {
        let half = |i: usize| match i {
            // The left half in cells of 64 a side, the right in cells of 512.
            0..2048 => cell(i % 32, i / 32, 64),
            _ => cell(4 + (i - 2048) % 4, (i - 2048) / 4, 512),
        };
        let tile = Tile::new((0..2048 + 32).map(|i| (half(i), 0, vec![])));
        let ordered: Vec<&Member> = tile.ms.iter().collect();
        let level = Level {
            keep: ordered.len(),
            dissolve: true,
            least: 5 * 64 * 64,
        };
        let groups = Alike::of(&ordered, &tile.units, 4096).groups(level, || tile.touch());
        let (small, large): (Vec<_>, Vec<_>) = groups.iter().partition(|g| g[0] < 2048);
        assert!(small.iter().all(|g| g.len() >= 5), "{small:?}");
        assert!(small.len() > 2048 / 40, "{}", small.len());
        assert!(large.iter().filter(|g| g.len() == 1).count() >= 24);
        let mut all = groups.concat();
        all.sort_unstable();
        assert!(all.into_iter().eq(0..2080));
    }

    /// Features that all touch each other are each looked at a few times.
    #[test]
    fn a_stack_of_features_is_grouped_in_few_steps() {
        let tile = Tile::new((0..4_000).map(|i| {
            (
                cell(1, 1, 100),
                0,
                vec![("kind", PropertyValue::UInt(i % 7))],
            )
        }));
        let ordered: Vec<&Member> = tile.ms.iter().collect();
        let mut alike = Alike::of(&ordered, &tile.units, 4096);
        for (dissolve, most) in [(false, 16), (true, 256)] {
            #[expect(clippy::disallowed_types, reason = "#939: counts this test's calls")]
            let asked = std::sync::atomic::AtomicUsize::new(0);
            let level = Level {
                keep: 10,
                dissolve,
                least: 0,
            };
            let groups = alike.groups(level, || {
                |_, _| {
                    asked.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    true
                }
            });
            assert_eq!(groups.len(), if dissolve { 10 } else { 4_000 });
            let asked = asked.into_inner();
            assert!(asked <= most * 4_000, "{asked}");
        }
    }

    /// The groups of a tile do not hang on the order of its columns' values in
    /// memory, nor on which member is asked about first.
    #[test]
    fn a_tile_is_grouped_alike_each_time() {
        let kind = |x, y| vec![("kind", PropertyValue::UInt(mixed(x, y) % 7))];
        let first = coverage(40, kind).groups(200, false);
        assert!((0..5).all(|_| coverage(40, kind).groups(200, false) == first));
    }

    /// A joined feature has the place and values of the member that shows
    /// most. One that covers others, or lies under them, is that member, or it
    /// would trade places with them; over its own values it need not be.
    #[test]
    fn what_shows_most_and_what_overlaps_keeps_its_place() {
        let text = |v: &str| vec![("kind", PropertyValue::String(v.to_owned()))];
        let over = |value: &'static str| {
            let land = (0..1_600).map(|i| (cell(i % 40, i / 40, 100), 0, text("land")));
            // The last covers less than any of the land.
            let rest = [(0., 2_000.), (2_050., 2_210.), (3_010., 3_090.)].map(|(from, to)| {
                let rect = Rect::new((from, from), (to, to)).to_polygon();
                (rect.into(), 0, text(value))
            });
            Tile::new(land.chain(rest)).groups(400, false)
        };
        let shown = |groups: &[Vec<usize>], i: usize| groups.iter().any(|g| g[0] == i);
        let (water, land) = (over("water"), over("land"));
        assert!((1_600..1_603).all(|i| shown(&water, i)));
        assert!(shown(&land, 1_600) && !shown(&land, 1_602));
        // It hides the first of the land.
        assert!(!shown(&land, 0));
    }

    /// A feature that touches all it is like stays on its own: in one unlike
    /// it, it would show as that.
    #[test]
    fn a_feature_joins_none_that_costs_more_than_those_already_gone() {
        let kind = |i: usize| if i < 100 { "a" } else { "b" };
        let tile = Tile::new((0..101).map(|i| {
            let at = usize::from(i == 100) * 3;
            let value = PropertyValue::String(kind(i).to_owned());
            (cell(at, at, 500), 0, vec![("kind", value)])
        }));
        let groups = tile.groups(2, false);
        assert!(groups.contains(&vec![100]), "{groups:?}");
        assert_eq!(groups.len(), 101);
    }

    /// To draw a feature later uncovers it, and earlier what it covers: that is
    /// wrong whatever their values are.
    #[test]
    fn what_trades_places_costs() {
        let [under, over] = [(7, 0), (0, 7)].map(|(under, over)| Weight {
            shows: 1,
            under,
            over,
            ..Weight::default()
        });
        assert!(under.cost(0, true) > 1_000 && under.cost(0, false) == 1);
        assert!(over.cost(0, false) > 1_000 && over.cost(0, true) == 1);
    }

    /// What lies in the buffer shows in the next tile, not in this one.
    #[test]
    fn only_what_shows_in_the_tile_weighs() {
        let tile = Tile::new([-1.0, 1.0].map(|at| {
            let rect = Rect::new((at * 40.0, 0.0), (at * 40.0 + 30.0, 30.0));
            (rect.to_polygon().into(), 0, vec![])
        }));
        let ordered: Vec<&Member> = tile.ms.iter().collect();
        let alike = Alike::of(&ordered, &tile.units, 4096);
        assert_eq!(
            alike.weight.iter().map(|w| w.shows > 0).collect::<Vec<_>>(),
            [false, true]
        );
    }

    /// Features that join nothing leave the others some room, a quarter of
    /// them at the most (#939). Without any, all of a layer can be one.
    #[test]
    fn points_leave_polygons_room() {
        let some = |points: u64, polygons: u64| -> Vec<Member> {
            let point = |i| member(i, Geometry::Point(point!(x: 5.0, y: 5.0)), 0);
            let polygon = |i| member(i, square(i as f64), 0);
            (0..points)
                .map(point)
                .chain((0..polygons).map(polygon))
                .collect()
        };
        let least = |points, polygons| {
            let ms = some(points, polygons);
            super::least(&ms.iter().collect::<Vec<_>>(), 500)
        };
        assert_eq!(least(0, 4_000), 1);
        assert_eq!(least(3_000, 4_000), 3_500);
        assert_eq!(least(3_000, 400), 3_100);
    }

    /// A flag that is set or missing tells as much as one of two values.
    #[test]
    fn a_missing_value_counts_as_another() {
        let groups = |set: PropertyValue, other: Option<PropertyValue>| {
            let tile = coverage(40, |x, y| {
                let value = match mixed(x, y) % 10 {
                    0 => Some(set.clone()),
                    _ => other.clone(),
                };
                value.map(|v| ("flag", v)).into_iter().collect()
            });
            let ordered: Vec<&Member> = tile.ms.iter().collect();
            let level = Level {
                keep: 200,
                dissolve: false,
                least: 0,
            };
            Alike::of(&ordered, &tile.units, 4096).groups(level, || tile.touch())
        };
        let text = |t: &str| PropertyValue::String(t.to_owned());
        let two = groups(text("yes"), Some(text("no")));
        assert!(two == groups(text("yes"), None));
        assert!(two == groups(PropertyValue::UInt(1), None));
    }

    /// Each layer is styled on its own: neither the type of another's column of
    /// the same name nor what lies over it there changes how it joins.
    #[test]
    fn a_layer_joins_by_its_own_values() {
        let kind = |i: usize| mixed(i % 40 / 4, i / 40 / 4) % 4;
        let of = |other: Option<PropertyValue>, size: f64| {
            let land = (0..1_600).map(|i| {
                let value = PropertyValue::UInt(kind(i));
                (cell(i % 40, i / 40, 100), 0, vec![("kind", value)])
            });
            let over = (0..1_600).map(|i| {
                let at = [(i % 40) as f64, (i / 40) as f64].map(|v| v * 100.0);
                let rect = Rect::new((at[0], at[1]), (at[0] + size, at[1] + size));
                let value = other.clone().unwrap_or(PropertyValue::UInt(kind(i)));
                (rect.to_polygon().into(), 1, vec![("kind", value)])
            });
            let groups = Tile::new(land.chain(over)).groups(400, false);
            let land = groups.iter().filter(|g| g[0] < 1_600);
            land.flat_map(|g| g.iter().filter(|&&i| kind(i) != kind(g[0])))
                .count()
        };
        assert!(of(None, 10.0) < 32);
        assert!(of(None, 100.0) < 32);
        assert!(of(Some(PropertyValue::String("a".to_owned())), 10.0) < 32);
    }

    /// One that draws nothing gives its ID and values to none that does.
    #[test]
    fn what_draws_leads_what_does_not() {
        let tile = Tile::new((0..1_600).map(|i| {
            let geom = cell(i % 40, i / 40, if i % 3 == 0 { 0 } else { 100 });
            (
                geom,
                0,
                vec![("kind", PropertyValue::UInt(mixed(i, 1) % 5))],
            )
        }));
        for dissolve in [false, true] {
            for group in tile.groups(100, dissolve) {
                assert!(group[0] % 3 != 0 || group.iter().all(|i| i % 3 == 0));
            }
        }
    }

    /// Nor does a coarse grid make them weigh nothing.
    #[test]
    fn a_polygon_weighs_on_any_grid() {
        // From the top of the tile, where the grid begins.
        let tile = Tile::new((0..64).map(|i| (cell(i % 8, 511 - i / 8, 8), 0, vec![])));
        let ordered: Vec<&Member> = tile.ms.iter().collect();
        for extent in [64, 128, 200, 256] {
            let alike = Alike::of(&ordered, &tile.units, extent);
            assert!(alike.weight.iter().all(|w| w.shows > 0), "{extent}");
        }
    }

    /// A next pass over a tile takes over what the last one found, and joins as
    /// it would have on its own.
    #[test]
    fn a_next_pass_goes_on_from_the_last() {
        let kind = |x, y| vec![("kind", PropertyValue::UInt(mixed(x, y) % 7))];
        let tile = coverage(40, kind);
        let ordered: Vec<&Member> = tile.ms.iter().collect();
        for dissolve in [false, true] {
            let mut alike = Alike::of(&ordered, &tile.units, 4096);
            let mut groups = |keep| {
                let level = Level {
                    keep,
                    dissolve,
                    least: 0,
                };
                alike.groups(level, || tile.touch())
            };
            let fewer = groups(200);
            let more = groups(500);
            assert!(more.len() >= 500 && more.len() > fewer.len());
            assert!(dissolve || more == tile.groups(500, dissolve));
            assert_eq!(groups(200), fewer);
            assert!(groups(100).len() < fewer.len());
        }
    }

    /// Polygons are unioned with neighbours, along the borders of what is
    /// alike and not of a grid (#939).
    #[test]
    fn a_tile_dissolves_into_places_of_its_own_shape() {
        // Bands of four rows, slanted.
        let band = |i: usize| (i / 64 + i % 64 / 3) / 4 % 5;
        let tile = coverage(64, |x, y| {
            let kind = PropertyValue::String(band(y * 64 + x).to_string());
            vec![("kind", kind)]
        });
        let groups = tile.groups(40, true);
        assert_eq!(groups.len(), 40);
        assert!(groups.iter().flatten().count() == 64 * 64);
        let wrong = groups
            .iter()
            .flat_map(|g| g.iter().filter(|&&i| band(i) != band(g[0])));
        assert_eq!(wrong.count(), 0);
    }

    #[test]
    fn a_tile_that_draws_nothing_is_grouped() {
        assert!(Tile::new([]).groups(1, false).is_empty());
        let empty = || Geometry::Polygon(Polygon::new(LineString::new(vec![]), vec![]));
        let tile = Tile::new((0..9).map(|_| (empty(), 0, vec![])));
        assert_eq!(tile.groups(3, false).concat().len(), 9);
    }

    #[test]
    fn a_floor_joins_no_points() {
        let ms = [
            square(0.0),
            square(1.0),
            Geometry::Point(point!(x: 0.0, y: 0.0)),
        ]
        .map(|geom| member(0, geom, 0));
        let ordered: Vec<&Member> = ms.iter().collect();
        assert_eq!(joined_by_floor(&ordered, GAP_NONE), 1);
    }
}
