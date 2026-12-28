//! Level-assignment engine (task P1): grid cell-winner thinning.
//!
//! This is a **pure** algorithm with no parquet/arrow/geo dependencies and no
//! dependency on other `overview` submodules. It answers a single question:
//! *at which levels does each feature survive?*
//!
//! # Model
//!
//! Given a coarse→fine list of level GSDs (ground sample distances, in meters,
//! per spec §5.2) and a bounding box + geometry kind per feature, the engine
//! assigns every feature a `min_level`: the **coarsest** level at which it
//! appears. It is drawn at that level and every finer one
//! ([`Assignment::drawn_at_level`]), and stored once, among the rows that
//! enter at it ([`Assignment::entering_at_level`]).
//!
//! # Algorithm (spec §5, cogp-rs reference)
//!
//! For each level, coarse→fine:
//! 1. Derive a grid cell size from the level GSD scaled by a per-kind
//!    **thinning factor** (points thin most, polygons least).
//! 2. Take each feature's representative point (bbox center — see divergence
//!    note below) and drop it into its grid cell.
//! 3. Keep exactly **one winner per occupied cell**, chosen by a strict,
//!    deterministic lexicographic priority:
//!    `(sort_key, bbox-diagonal², stable hash of index, index)`.
//! 4. A **visibility gate** makes a line/polygon *ineligible* at a level unless
//!    its bbox diagonal is at least `visibility_factor × gsd(level)`. Points are
//!    always eligible.
//!
//! A feature's `min_level` is the first (coarsest) level at which it wins a
//! cell. A feature that never wins a cell (e.g. a small line gated out until
//! the finest level, or one always out-competed) is assigned the **finest**
//! level, guaranteeing every feature is present at the canonical level (spec
//! §2.3).
//!
//! # Memory
//!
//! On top of the feature table ([`FeatureTable`]) and one level byte per
//! feature, the phase holds one winner grid at a time, `O(occupied cells)`. A
//! cell is a bare row number: its key and its winner's priority are read back
//! from the table (#930). The levels are built one after another, each across
//! the whole pool. Building them at once, as #264 did, held every level's grid
//! together, which set the whole-convert peak on simple geometry (#295, #306).
//!
//! The **density budget** ([`apply_density_budget`]) works in the same level
//! bytes. What it adds is per level and freed after it: the super-cell tags of
//! the level's candidates and of the features it keeps already. It holds no
//! priority table (#565): every field of a `Priority` is a pure function of
//! three of the row's columns, so `priority_order` derives both sides per
//! comparison.
//!
//! # Parallelism & determinism
//!
//! Two decompositions, both **scheduling only** — each produces the
//! assignment a fully serial build would, byte for byte:
//!
//! 1. **Within a level** (#534): the feature range is split across threads,
//!    each thread buckets its contestants by grid **shard**, and the shards
//!    are then reduced in parallel into one table each — disjoint, so
//!    lock-free (see `for_each_winner`). Every cell sees its contests in
//!    ascending position, so it keeps the serial build's winner even for
//!    priority-identical twins.
//! 2. **Inside the density budget** (#534): the per-level candidate scan and
//!    the super-cell partition/sort are element-wise over the dataset and go
//!    wide. The admission **fold** itself does NOT: it threads a running
//!    `kept_count` coarse→fine and stays strictly serial, as does
//!    `newcomer_allocs`. Every sort is by a strict total order
//!    (`priority_order`: `Priority::beats` plus a position tie-break), so its
//!    output is unique.
//!
//! `engine_matches_brute_force` holds both stages to a one-row-at-a-time
//! oracle over random inputs, configurations and grid shapes;
//! `oracle_fixture_reproduces_main` runs a 150k-feature adversarial fixture
//! above the parallel-sort cutoff under pools of 1/2/7/16 threads. The
//! CLI-level `thread_count_determinism` test covers the end-to-end artifact.
//!
//! # DIVERGENCE FROM TIPPECANOE / cogp-rs
//!
//! We use the **bbox center** as a feature's representative point (v1). A
//! centroid or a first-vertex would be closer to cartographic convention for
//! irregular polygons/lines; bbox center is cheap, needs no geometry decode,
//! and is adequate for thinning at overview scales. Revisit if quality gating
//! (plan V2) shows artifacts.

use std::cmp::Ordering;
use std::hash::BuildHasher;
use std::ops::Range;

use hashbrown::hash_table::{Entry, HashTable};
use rayon::prelude::*;

pub use super::simplify::Representation;

/// Geometry kind, for per-kind thinning and visibility gating.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum FeatureKind {
    Point,
    Line,
    Polygon,
}

impl FeatureKind {
    /// Stable discriminant so per-kind grids never collide on cell integers.
    /// Also the on-column encoding in [`FeatureTable`].
    #[inline]
    fn discriminant(self) -> u8 {
        match self {
            FeatureKind::Point => 0,
            FeatureKind::Line => 1,
            FeatureKind::Polygon => 2,
        }
    }

    /// Inverse of [`FeatureKind::discriminant`]. Only ever called on a byte
    /// this module wrote, so an unknown value is a bug, not input: debug
    /// builds (and so every test) assert on it, and release builds read it
    /// back as `Point` rather than panicking in the hottest loop there is.
    #[inline]
    fn from_discriminant(d: u8) -> Self {
        debug_assert!(d <= 2, "unknown FeatureKind discriminant {d}");
        match d {
            1 => FeatureKind::Line,
            2 => FeatureKind::Polygon,
            _ => FeatureKind::Point,
        }
    }
}

/// Direction in which a larger vs smaller `sort_key` is preferred.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SortDirection {
    /// Larger `sort_key` wins (e.g. population, importance). Default.
    Desc,
    /// Smaller `sort_key` wins (e.g. rank where 1 is best).
    Asc,
}

impl SortDirection {
    /// The CLI / Python spelling, the inverse of [`FromStr`](std::str::FromStr).
    pub fn as_str(self) -> &'static str {
        match self {
            SortDirection::Desc => "desc",
            SortDirection::Asc => "asc",
        }
    }
}

/// The spelling [`SortDirection::as_str`] gives.
impl std::fmt::Display for SortDirection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for SortDirection {
    type Err = String;

    /// Parse the CLI / Python spelling (desc|asc), case-sensitively.
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "desc" => Ok(SortDirection::Desc),
            "asc" => Ok(SortDirection::Asc),
            other => Err(format!("invalid sort direction '{other}' (desc|asc)")),
        }
    }
}

/// A single input feature for level assignment.
///
/// Deliberately geometry-free: the caller supplies only the bbox, the kind, and
/// an optional sort key. `index` is an opaque caller-owned identifier echoed
/// back in the output (typically the row's position in the source file).
#[derive(Debug, Clone, Copy)]
pub struct AssignFeature {
    /// Opaque, caller-owned feature identifier (echoed in output).
    ///
    /// Level assignment does not require uniqueness, but clustering does:
    /// point features passed to
    /// [`build_cluster_tables`](super::cluster::build_cluster_tables) must
    /// have unique indices, because cluster tables are keyed by `index` and
    /// [`verify_sum_invariant`](super::cluster::verify_sum_invariant) rejects
    /// a level where a clustered row shares its index with another.
    pub index: usize,
    /// `[xmin, ymin, xmax, ymax]` in Web Mercator meters.
    pub bbox: [f64; 4],
    /// Geometry kind for thinning / visibility.
    pub kind: FeatureKind,
    /// Optional priority key; features *with* a key always out-rank features
    /// without one (nulls lose).
    pub sort_key: Option<f64>,
    /// Optional attribute-driven **entry level** (#364): the coarsest level
    /// index at which this feature may appear, from a magnitude ladder
    /// ([`super::ladder`]).
    ///
    /// `Some(l)` is authoritative in both directions — the feature appears at
    /// every level from `l` inward and at none before it, exempt from the
    /// visibility gate and from cell-winner thinning throughout. It is
    /// therefore excluded from the winner grids entirely: an exempt feature
    /// must not also occupy a cell and suppress a feature that does have to
    /// compete for one.
    ///
    /// `None` means "no ladder opinion" — the ordinary gate and thinning
    /// decide, so a partially populated ladder column degrades to the existing
    /// behaviour rather than hiding rows.
    pub entry_level: Option<u8>,
}

impl AssignFeature {
    /// Bbox center — the representative point used for grid placement.
    #[inline]
    pub(super) fn center(&self) -> (f64, f64) {
        let [xmin, ymin, xmax, ymax] = self.bbox;
        ((xmin + xmax) * 0.5, (ymin + ymax) * 0.5)
    }

    /// Squared bbox diagonal length, in (coordinate-unit)². Used both as a
    /// priority component and, against a squared gate, for visibility.
    #[inline]
    fn diag_sq(&self) -> f64 {
        let [xmin, ymin, xmax, ymax] = self.bbox;
        let dx = xmax - xmin;
        let dy = ymax - ymin;
        dx * dx + dy * dy
    }

    /// The compact row this feature reduces to once the table has it (#543).
    #[inline]
    pub(super) fn row(&self) -> FeatureRow {
        FeatureRow {
            index: self.index,
            center: self.center(),
            diag_sq: self.diag_sq(),
            sort_key: self.sort_key.unwrap_or(f64::NAN),
            kind: self.kind,
            entry_level: self.entry_level,
        }
    }
}

/// One [`FeatureTable`] row, materialized for one read.
///
/// The table is column-major; this is the struct-of-registers view the inner
/// loops want. It is `Copy`, lives for the length of one placement or one
/// priority derivation, and is **never collected into a `Vec`** — doing so
/// would rebuild exactly the array-of-structs table #543 removed.
#[derive(Debug, Clone, Copy)]
pub(super) struct FeatureRow {
    pub(super) index: usize,
    pub(super) center: (f64, f64),
    pub(super) diag_sq: f64,
    /// The raw sort key, with **non-finite meaning "no key"**. That is the
    /// encoding [`Priority::new`] already collapsed `Option<f64>` into (#428:
    /// `Some(NaN)`, `Some(±inf)` and `None` are one state), so dropping the
    /// discriminant loses nothing — see [`FeatureTable`].
    pub(super) sort_key: f64,
    pub(super) kind: FeatureKind,
    pub(super) entry_level: Option<u8>,
}

impl FeatureRow {
    /// Bbox center — the representative point used for grid placement.
    #[inline]
    fn center(&self) -> (f64, f64) {
        self.center
    }

    /// Squared bbox diagonal length, in (coordinate-unit)².
    #[inline]
    fn diag_sq(&self) -> f64 {
        self.diag_sq
    }
}

/// The `entry_level` column's "no ladder opinion" sentinel (#364/#543).
///
/// `u8::MAX` is free: a level index is `< num_levels`, `num_levels` is capped
/// at [`super::convert::MAX_LEVELS`] = 255, so the finest index is at most
/// 254 and 255 names no level. [`FeatureTable::push`] clamps an out-of-range
/// `Some(255)` (reachable only through the public API) to 254, which every
/// consumer already treats identically — both are `.min(finest)`-ed to the
/// finest level, and both are "laddered" for the purpose of the grid bypass.
pub(super) const NO_ENTRY_LEVEL: u8 = u8::MAX;

/// The pass-1 feature table: the **column-major** store of what level
/// assignment needs per input row (#543 item 2).
///
/// # Why this shape
///
/// This table is resident from pass 1's scan through the whole assign phase,
/// and it is the coarse job's irreducible memory floor: at 1.58 B rows the
/// array-of-`AssignFeature` version measured 64 B/row ≈ 94 GiB, which is what
/// OOM-killed a 192 GiB coarse job (#543). Three things shrink it, and none of
/// them changes a single assignment:
///
/// 1. **Derived-once geometry.** Assignment never wants the bbox; it wants the
///    bbox *center* (grid placement) and the *squared diagonal* (visibility
///    gate + priority component 2). Both were recomputed from `[f64; 4]` on
///    every level's pass. Computing them once at scan time and storing the
///    results is 24 B/row instead of 32 and is **bit-identical**: the same two
///    expressions on the same `f64` inputs, just evaluated earlier. The raw
///    bbox is still needed by the #188/#429 tallies, which is why those now
///    run *during* the scan (`super::convert::BboxTally`) while the bbox is in
///    hand, rather than over a retained table afterwards.
/// 2. **Sentinels instead of `Option`s.** `Option<f64>` costs 16 B — `f64` has
///    no spare bit pattern for a niche, so the discriminant takes a full
///    aligned word. `Priority::new` already mapped `Some(non-finite)` and
///    `None` onto one state (#428), so a non-finite `f64` is a lossless
///    encoding of the whole `Option`. `Option<u8>`'s 2 B become 1 via
///    `NO_ENTRY_LEVEL`. This is the same trade #565 made inside `Priority`.
/// 3. **Columns, not structs.** Array-of-structs pays alignment padding per
///    row (the fields above sum to 42 B but `size_of` would round to 48);
///    columns pay none. Columns also let the *optional* fields cost nothing
///    at all when the job does not use them: `index` is allocated only once a
///    row is skipped (#930), `sort_key` only once a finite key is set
///    (`--sort-key`/`--class-rank`, or a ranking auto-detected from the
///    schema: Overture road classes, places `confidence`), and `entry_level`
///    only once a ladder value is (`--entry-zoom`).
///
/// | layout | bytes/row |
/// |---|---|
/// | `Vec<AssignFeature>` (before #543) | 64 |
/// | this table, every column | 42 |
/// | this table, sort key only (explicit or auto-detected) | 33 |
/// | this table, no optional column | 25 |
///
/// # What was deliberately NOT narrowed
///
/// The four `f64` columns stay `f64`. `center_x`/`center_y` feed
/// `(c / cell_size).floor() as i64`, and at Web Mercator magnitudes (|x| up to
/// ~2.0e7) an `f32` ulp is ≈ 2 m — larger than the finest levels' cell sizes,
/// so cells would merge and winners would move. `diag_sq` and `sort_key` are
/// priority components 1 and 2 of a **strict total order**: rounding either to
/// `f32` manufactures ties that fall through to the hash tiebreak, changing
/// which feature wins a cell on real data. Those are winner changes, not
/// rounding noise, and #543 asks for a smaller table, not a different
/// assignment. Further shrinking is therefore a spill/stream question, not a
/// width question.
///
/// # Invariant
///
/// Every column is either empty or exactly [`FeatureTable::len`] long.
#[derive(Debug, Default, Clone)]
pub struct FeatureTable {
    /// Caller-owned identifier: the input ROW index. **Empty** = every row's
    /// position in this table, which holds until the streaming engine skips a
    /// row (null/unusable geometry, `--bbox`/`--filter`).
    index: Vec<usize>,
    center_x: Vec<f64>,
    center_y: Vec<f64>,
    diag_sq: Vec<f64>,
    /// [`FeatureKind::discriminant`] per row.
    kind: Vec<u8>,
    /// Non-finite = no key. **Empty** = no row has one (see the type doc).
    sort_key: Vec<f64>,
    /// [`NO_ENTRY_LEVEL`] = no ladder opinion. **Empty** = no row has one.
    entry_level: Vec<u8>,
}

/// Update a lazily materialized column, retaining its empty representation
/// until a row has a value and using `missing` for all other rows.
fn set_optional_column<T: Copy>(
    column: &mut Vec<T>,
    rows: usize,
    i: usize,
    value: Option<T>,
    missing: T,
) {
    match value {
        Some(value) => {
            if column.is_empty() {
                column.resize(rows, missing);
            }
            column[i] = value;
        }
        None if !column.is_empty() => column[i] = missing,
        None => {}
    }
}

impl FeatureTable {
    /// Bytes per row the always-present columns cost: `center_x` +
    /// `center_y` + `diag_sq` (8 each) + `kind` (1) = **25**.
    /// Derived from the element widths rather than written down, so it cannot
    /// drift from the columns above.
    pub const BASE_BYTES_PER_ROW: u64 =
        (3 * std::mem::size_of::<f64>() + std::mem::size_of::<u8>()) as u64;

    /// Bytes per row with every optional column materialized:
    /// [`Self::BASE_BYTES_PER_ROW`] + `index` (8) + `sort_key` (8) +
    /// `entry_level` (1) = **42**. This is the figure `convert::PASS1_BYTES_PER_ROW`
    /// pins, because a preflight must not under-estimate.
    pub const MAX_BYTES_PER_ROW: u64 = Self::BASE_BYTES_PER_ROW
        + (std::mem::size_of::<(usize, f64)>() + std::mem::size_of::<u8>()) as u64;

    pub fn new() -> Self {
        Self::default()
    }

    /// Pre-size the always-present columns for `rows` rows. The optional
    /// columns stay unallocated — they are sized when (if) they are first
    /// written.
    pub fn with_capacity(rows: usize) -> Self {
        Self {
            index: Vec::new(),
            center_x: Vec::with_capacity(rows),
            center_y: Vec::with_capacity(rows),
            diag_sq: Vec::with_capacity(rows),
            kind: Vec::with_capacity(rows),
            sort_key: Vec::new(),
            entry_level: Vec::new(),
        }
    }

    /// Reserve exactly `rows` more rows in the always-present columns, or
    /// report the first allocation failure. Capacity only — a table that
    /// cannot be reserved still fills correctly by growth (#543: the streaming
    /// engine pre-sizes when the footers give an exact row count, because
    /// growing by `push` costs a transient ~2× at the last doubling).
    ///
    /// All or nothing: when a later column fails, the columns already
    /// reserved are shrunk back to their previous capacity. Otherwise the
    /// fallback-to-growth path would hold several full-size columns reserved
    /// while the rest doubled, which is the transient this reservation exists
    /// to avoid.
    ///
    /// # Errors
    ///
    /// Returns the allocator's error for the first column it cannot reserve.
    pub fn try_reserve_exact(
        &mut self,
        rows: usize,
    ) -> Result<(), std::collections::TryReserveError> {
        let before = self.column_capacities();
        let reserved = (|| {
            self.center_x.try_reserve_exact(rows)?;
            self.center_y.try_reserve_exact(rows)?;
            self.diag_sq.try_reserve_exact(rows)?;
            self.kind.try_reserve_exact(rows)
        })();
        if reserved.is_err() {
            let [center_x, center_y, diag_sq, kind] = before;
            self.center_x.shrink_to(center_x);
            self.center_y.shrink_to(center_y);
            self.diag_sq.shrink_to(diag_sq);
            self.kind.shrink_to(kind);
        }
        reserved
    }

    /// Capacities of the always-present columns, in declaration order.
    fn column_capacities(&self) -> [usize; 4] {
        [
            self.center_x.capacity(),
            self.center_y.capacity(),
            self.diag_sq.capacity(),
            self.kind.capacity(),
        ]
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.kind.len()
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.kind.is_empty()
    }

    /// Append one feature, reducing its bbox to center + squared diagonal.
    pub fn push(&mut self, feat: &AssignFeature) {
        let (cx, cy) = feat.center();
        self.push_indices(std::iter::once(feat.index));
        self.center_x.push(cx);
        self.center_y.push(cy);
        self.diag_sq.push(feat.diag_sq());
        self.kind.push(feat.kind.discriminant());
        // The optional columns stay unallocated until a row actually has a
        // value; the column is then backfilled for the rows already pushed.
        // A non-finite key is normalized to NaN on the way in, so "missing"
        // has ONE representation in the column whichever door it came through
        // (#428: `Some(NaN)`, `Some(±inf)` and `None` are one state anyway).
        let key = feat.sort_key.filter(|k| k.is_finite());
        if self.sort_key.is_empty() {
            if let Some(k) = key {
                self.sort_key = vec![f64::NAN; self.len() - 1];
                self.sort_key.push(k);
            }
        } else {
            self.sort_key.push(key.unwrap_or(f64::NAN));
        }
        if self.entry_level.is_empty() {
            if let Some(e) = feat.entry_level {
                self.entry_level = vec![NO_ENTRY_LEVEL; self.len() - 1];
                self.entry_level.push(clamp_entry_level(e));
            }
        } else {
            self.entry_level
                .push(feat.entry_level.map_or(NO_ENTRY_LEVEL, clamp_entry_level));
        }
    }

    /// Name the rows about to be appended, materializing the `index` column
    /// at the first one that is not its position.
    fn push_indices(&mut self, indices: impl Iterator<Item = usize> + Clone) {
        let before = self.len();
        if self.index.is_empty() && indices.clone().enumerate().all(|(i, x)| x == before + i) {
            return;
        }
        if self.index.is_empty() {
            // Best effort, as `try_reserve_rows` is: without it the column
            // grows as rows arrive.
            let _ = self
                .index
                .try_reserve_exact(self.kind.capacity().max(before));
            self.index.extend(0..before);
        }
        self.index.extend(indices);
    }

    /// Materialize row `i`.
    #[inline]
    pub(super) fn row(&self, i: usize) -> FeatureRow {
        FeatureRow {
            index: self.index(i),
            center: (self.center_x[i], self.center_y[i]),
            diag_sq: self.diag_sq[i],
            sort_key: self.sort_key.get(i).copied().unwrap_or(f64::NAN),
            kind: FeatureKind::from_discriminant(self.kind[i]),
            entry_level: self.entry_level(i),
        }
    }

    #[inline]
    pub(super) fn center(&self, i: usize) -> (f64, f64) {
        (self.center_x[i], self.center_y[i])
    }

    /// Row `i`'s [`Priority`], read from the three columns it depends on
    /// (`sort_key`, `diag_sq`, `index`) rather than through [`Self::row`],
    /// which would also load the center, kind and entry level. Every priority
    /// comparison — the cell-winner contest, the density budget's sorts, the
    /// cluster stage — is a random access into the table, where each column
    /// read is its own cache line, so the columns not read are misses not
    /// taken. Identical to `Priority::new(self.row(i), dir)` by construction.
    #[inline]
    pub(super) fn priority(&self, i: usize, dir: SortDirection) -> Priority {
        Priority::from_parts(
            self.sort_key.get(i).copied().unwrap_or(f64::NAN),
            self.diag_sq[i],
            self.index(i),
            dir,
        )
    }

    #[inline]
    pub fn kind(&self, i: usize) -> FeatureKind {
        FeatureKind::from_discriminant(self.kind[i])
    }

    /// Row `i`'s sort key, or `None` when it has none. A non-finite stored
    /// key reads back as `None`: that is the state `Priority::new` already
    /// collapsed `Some(non-finite)` into (#428).
    #[inline]
    pub fn sort_key(&self, i: usize) -> Option<f64> {
        self.sort_key.get(i).copied().filter(|k| k.is_finite())
    }

    #[inline]
    pub fn entry_level(&self, i: usize) -> Option<u8> {
        match self.entry_level.get(i).copied() {
            None | Some(NO_ENTRY_LEVEL) => None,
            Some(e) => Some(e),
        }
    }

    /// Row `i`'s caller-owned identifier (see the `index` field note: NOT
    /// always its position).
    #[inline]
    pub fn index(&self, i: usize) -> usize {
        self.index.get(i).copied().unwrap_or(i)
    }

    /// [`Self::index`] of every row, in table order.
    pub fn indices(&self) -> impl Iterator<Item = usize> + Clone + '_ {
        (0..self.len()).map(|i| self.index(i))
    }

    /// Set (or clear) row `i`'s sort key, materializing the column on the
    /// first finite key. The streaming engine fills this after the scan, once
    /// the ranking tier resolves.
    pub fn set_sort_key(&mut self, i: usize, key: Option<f64>) {
        set_optional_column(
            &mut self.sort_key,
            self.kind.len(),
            i,
            key.filter(|k| k.is_finite()),
            f64::NAN,
        );
    }

    /// Set (or clear) row `i`'s entry level, materializing the column on the
    /// first ladder value.
    pub fn set_entry_level(&mut self, i: usize, entry: Option<u8>) {
        set_optional_column(
            &mut self.entry_level,
            self.kind.len(),
            i,
            entry.map(clamp_entry_level),
            NO_ENTRY_LEVEL,
        );
    }

    /// The `entry_level` column, or an empty slice when no row has one.
    #[inline]
    pub(super) fn entry_levels(&self) -> &[u8] {
        &self.entry_level
    }

    /// Append every row of `other`, adding `index_base` to each index. Used to
    /// merge a chunk's scan into the pass's table, rebasing chunk-local row
    /// indices to global ones.
    pub fn append_rebased(&mut self, other: &FeatureTable, index_base: usize) {
        let before = self.len();
        self.push_indices(other.indices().map(|i| i + index_base));
        self.center_x.extend_from_slice(&other.center_x);
        self.center_y.extend_from_slice(&other.center_y);
        self.diag_sq.extend_from_slice(&other.diag_sq);
        self.kind.extend_from_slice(&other.kind);
        if !other.sort_key.is_empty() {
            if self.sort_key.is_empty() {
                self.sort_key = vec![f64::NAN; before];
            }
            self.sort_key.extend_from_slice(&other.sort_key);
        } else if !self.sort_key.is_empty() {
            self.sort_key.resize(self.len(), f64::NAN);
        }
        if !other.entry_level.is_empty() {
            if self.entry_level.is_empty() {
                self.entry_level = vec![NO_ENTRY_LEVEL; before];
            }
            self.entry_level.extend_from_slice(&other.entry_level);
        } else if !self.entry_level.is_empty() {
            self.entry_level.resize(self.len(), NO_ENTRY_LEVEL);
        }
    }

    /// Bytes the columns' `len()` rows occupy: each column's length times its
    /// element width. This is the layout's cost, not an allocation figure —
    /// capacity slack is excluded, so it cannot show a column that was grown
    /// by doubling. [`Self::allocated_bytes`] is the allocation figure. Zero
    /// for an empty table.
    pub fn heap_bytes(&self) -> u64 {
        self.memory_bytes().0
    }

    /// Heap bytes allocated by the columns, including capacity slack.
    pub fn allocated_bytes(&self) -> u64 {
        self.memory_bytes().1
    }

    fn memory_bytes(&self) -> (u64, u64) {
        fn footprint<T>(column: &Vec<T>) -> (u64, u64) {
            let width = std::mem::size_of::<T>();
            (
                (column.len() * width) as u64,
                (column.capacity() * width) as u64,
            )
        }
        [
            footprint(&self.index),
            footprint(&self.center_x),
            footprint(&self.center_y),
            footprint(&self.diag_sq),
            footprint(&self.kind),
            footprint(&self.sort_key),
            footprint(&self.entry_level),
        ]
        .into_iter()
        .fold((0, 0), |(used, allocated), (len, cap)| {
            (used + len, allocated + cap)
        })
    }

    /// What this table actually costs per row: [`Self::BASE_BYTES_PER_ROW`]
    /// plus whichever optional columns it materialized.
    pub fn bytes_per_row(&self) -> u64 {
        let optional = |present: bool, width: usize| if present { width as u64 } else { 0 };
        Self::BASE_BYTES_PER_ROW
            + optional(!self.index.is_empty(), std::mem::size_of::<usize>())
            + optional(!self.sort_key.is_empty(), std::mem::size_of::<f64>())
            + optional(!self.entry_level.is_empty(), std::mem::size_of::<u8>())
    }
}

/// Clamp a caller-supplied entry level away from the [`NO_ENTRY_LEVEL`]
/// sentinel. 255 names no level (the plan is capped at 255 levels, so the
/// finest index is ≤ 254) and every consumer `.min(finest)`-es the value, so
/// 255 and 254 are already indistinguishable downstream.
#[inline]
fn clamp_entry_level(e: u8) -> u8 {
    e.min(NO_ENTRY_LEVEL - 1)
}

impl FromIterator<AssignFeature> for FeatureTable {
    fn from_iter<I: IntoIterator<Item = AssignFeature>>(iter: I) -> Self {
        let iter = iter.into_iter();
        let mut table = FeatureTable::with_capacity(iter.size_hint().0);
        for feat in iter {
            table.push(&feat);
        }
        table
    }
}

impl<'a> FromIterator<&'a AssignFeature> for FeatureTable {
    fn from_iter<I: IntoIterator<Item = &'a AssignFeature>>(iter: I) -> Self {
        let iter = iter.into_iter();
        let mut table = FeatureTable::with_capacity(iter.size_hint().0);
        for feat in iter {
            table.push(feat);
        }
        table
    }
}

impl From<Vec<AssignFeature>> for FeatureTable {
    fn from(v: Vec<AssignFeature>) -> Self {
        v.into_iter().collect()
    }
}

/// Thinning / visibility / sort configuration.
///
/// Defaults: point thinning 2, line and polygon thinning off; line visibility
/// 12, polygon 2; sort descending. See corpus/SWEEPS.md, Decision 14, for
/// the point and line defaults. Polygon
/// visibility was retuned 4.0 → 2.0 in the 2026-07-15 coarse-zoom
/// sweep (#259, corpus/SWEEPS.md Decision 6): write-time RDP already
/// drops polygons whose simplified exterior falls below the level
/// tolerance (an effective ~2×GSD area gate on real-world shapes), so
/// the old 4×GSD eligibility gate was strictly stricter than what
/// survives writing and starved coarse zooms for no benefit — 4→2
/// gives 3–5× more coarse-level polygons on the Moldova corpus at
/// +0.1% file size in that sweep. Collapsed polygons now contribute
/// placeholder squares, so that sweep does not establish a lower useful gate.
#[derive(Debug, Clone, Copy, serde::Serialize, serde::Deserialize)]
#[cfg_attr(feature = "cli", derive(clap::Args))]
#[serde(default, deny_unknown_fields)]
#[non_exhaustive]
pub struct AssignConfig {
    /// Grid-cell multiplier for points (coarser grid ⇒ more aggressive thin).
    #[cfg_attr(feature = "cli", arg(long, help_heading = "Thinning & visibility"))]
    #[cfg_attr(feature = "cli", arg(default_value_t = Self::default().point_thinning))]
    #[cfg_attr(feature = "cli", arg(help = format!("Point thinning grid cell, as a multiple of the level's GSD. With `--cluster`, the default is {CLUSTER_POINT_THINNING_DEFAULT}. Larger cells keep fewer points"), long_help = None))]
    pub point_thinning: f64,
    /// Grid-cell multiplier for lines.
    #[cfg_attr(feature = "cli", arg(long, help_heading = "Thinning & visibility"))]
    #[cfg_attr(feature = "cli", arg(default_value_t = Self::default().line_thinning))]
    #[cfg_attr(feature = "cli", arg(help = "Line thinning grid cell, as a multiple of the level's GSD. Larger cells keep fewer lines", long_help = None))]
    pub line_thinning: f64,
    /// Grid-cell multiplier for polygons.
    #[cfg_attr(feature = "cli", arg(long, help_heading = "Thinning & visibility"))]
    #[cfg_attr(feature = "cli", arg(default_value_t = Self::default().polygon_thinning))]
    #[cfg_attr(feature = "cli", arg(help = "Polygon thinning grid cell, as a multiple of the level's GSD. Larger cells keep fewer polygons and can remove a polygon whose center falls in a larger neighbor's cell", long_help = None))]
    pub polygon_thinning: f64,
    /// A line is eligible at level `z` only if `diag >= line_visibility·gsd(z)`.
    #[cfg_attr(feature = "cli", arg(long, help_heading = "Thinning & visibility"))]
    #[cfg_attr(feature = "cli", arg(default_value_t = Self::default().line_visibility))]
    #[cfg_attr(feature = "cli", arg(help = "Drop lines whose bbox diagonal is shorter than this many GSDs at a level", long_help = None))]
    pub line_visibility: f64,
    /// A polygon is eligible at level `z` only if
    /// `diag >= polygon_visibility·gsd(z)`.
    #[cfg_attr(feature = "cli", arg(long, help_heading = "Thinning & visibility"))]
    #[cfg_attr(feature = "cli", arg(default_value_t = Self::default().polygon_visibility))]
    #[cfg_attr(feature = "cli", arg(help = "Gate polygons whose bbox diagonal is shorter than this many GSDs at a level. Rejected polygons contribute area to collapse squares unless a point or drop disposition applies; lowering this gate keeps more source geometry, not necessarily more visible area", long_help = None))]
    pub polygon_visibility: f64,
    /// Whether larger or smaller `sort_key` wins.
    #[serde(
        serialize_with = "super::config::spelled::serialize",
        deserialize_with = "super::config::spelled::deserialize_lowercase"
    )]
    #[cfg_attr(feature = "cli", arg(
        long,
        default_value = Self::default().sort_direction.as_str(),
        value_parser = super::config::cli::spelled::<SortDirection>(&["desc", "asc"]),
        help_heading = "Ranking"
    ))]
    #[cfg_attr(feature = "cli", arg(help = "Whether the larger (`desc`) or the smaller (`asc`) `--sort-key` value wins a cell", long_help = None))]
    pub sort_direction: SortDirection,
}

with_setters!(AssignConfig {
    with_point_thinning => point_thinning: f64,
    with_line_thinning => line_thinning: f64,
    with_polygon_thinning => polygon_thinning: f64,
    with_line_visibility => line_visibility: f64,
    with_polygon_visibility => polygon_visibility: f64,
    with_sort_direction => sort_direction: SortDirection,
});

/// Default `point_thinning` when point clustering is enabled.
///
/// With clustering, absorbed points are *summarized* (`point_count` +
/// accumulated attributes) rather than dropped, so a much coarser grid is
/// pure win: one dot per ~16 display pixels approaches the supercluster
/// look (radius 40 px) while the non-clustered default (2.0) preserves
/// density for thin-only output. Chosen by maintainer review of the
/// 2026-07-03 NYC pt={4,16,48} sweep (corpus/data/bench/q4/).
///
/// Callers that expose a user-facing `point_thinning` knob should apply
/// this default only when the user did not set the knob explicitly.
pub const CLUSTER_POINT_THINNING_DEFAULT: f64 = 16.0;

impl Default for AssignConfig {
    fn default() -> Self {
        Self {
            // #964: see `corpus/SWEEPS.md`.
            point_thinning: 2.0,
            line_thinning: 0.0,
            // #745: off. A thinning cell keeps one polygon per pixel-sized
            // cell by bbox centre, so a polygon whose centre lands in a
            // larger neighbour's cell (a parcel inside a ring-shaped one)
            // lost every coarse level and left a hole. The visibility gate
            // and placeholder squares already handle polygons too small to
            // draw; on NZ Parcels this cost nothing (106 s against 110 s).
            polygon_thinning: 0.0,
            line_visibility: 12.0,
            polygon_visibility: 2.0,
            sort_direction: SortDirection::Desc,
        }
    }
}

impl AssignConfig {
    #[inline]
    fn thinning_factor(&self, kind: FeatureKind) -> f64 {
        match kind {
            FeatureKind::Point => self.point_thinning,
            FeatureKind::Line => self.line_thinning,
            FeatureKind::Polygon => self.polygon_thinning,
        }
    }

    /// Visibility factor per kind. Points return `0.0` (always eligible).
    #[inline]
    fn visibility_factor(&self, kind: FeatureKind) -> f64 {
        match kind {
            FeatureKind::Point => 0.0,
            FeatureKind::Line => self.line_visibility,
            FeatureKind::Polygon => self.polygon_visibility,
        }
    }
}

/// Output of [`assign_levels`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Assignment {
    /// The coarsest level each feature appears at (`0` = coarsest), parallel
    /// to the feature table.
    pub min_levels: Vec<u8>,
    /// Total number of levels (`= level_gsds.len()`, capped at 255).
    pub num_levels: u8,
}

impl Assignment {
    /// Table positions drawn at `level`: every feature whose
    /// `min_level <= level`, in order.
    pub fn drawn_at_level(&self, level: u8) -> Vec<usize> {
        self.positions(|l| l <= level)
    }

    /// Table positions that `level` is the coarsest for, in order.
    pub fn entering_at_level(&self, level: u8) -> Vec<usize> {
        self.positions(|l| l == level)
    }

    fn positions(&self, keep: impl Fn(u8) -> bool) -> Vec<usize> {
        let levels = self.min_levels.iter().enumerate();
        levels.filter(|(_, &l)| keep(l)).map(|(i, _)| i).collect()
    }
}

/// Murmur3 finalizer — a deterministic mix used as a priority tiebreaker.
/// (Matches the pattern in `feature_drop::point_deterministic_hash`.)
#[inline]
fn stable_hash(index: usize) -> u64 {
    let mut x = index as u64;
    x ^= x >> 33;
    x = x.wrapping_mul(0xff51afd7ed558ccd);
    x ^= x >> 33;
    x = x.wrapping_mul(0xc4ceb9fe1a85ec53);
    x ^= x >> 33;
    x
}

/// Integer grid cell key. Includes the kind discriminant so per-kind grids
/// (which have different cell sizes) never share a bucket.
pub(super) type CellKey = (u8, i64, i64);

/// The [`Priority::sort_rank`] value that means "this feature has no sort key".
///
/// A sentinel rather than an `Option` (#565): it takes [`Priority`] from 40 to
/// 32 bytes and makes the comparator's first component a branchless float
/// compare instead of a two-way `match` on a discriminant.
///
/// It is **lossless** — no real rank can collide with it. `Priority::new`
/// admits a key only through `f64::is_finite`, and negating a finite value
/// (the `Asc` direction) yields a finite value, so every real `sort_rank` is
/// finite and `-inf` is unambiguous. It is also the *correct* sentinel value
/// rather than merely a free one: a missing key must rank below every present
/// one (#428), and `-inf < x` for every finite `x`, so the "larger wins"
/// comparison that ranks two present keys ranks a missing one at the bottom
/// with no special case at all.
const MISSING_SORT_RANK: f64 = f64::NEG_INFINITY;

/// Priority of a feature within a cell. Higher is better. Compared
/// lexicographically to yield a strict total order (see [`Priority::beats`]).
/// `pub(super)` so the clustering stage (`super::cluster`) can rank present
/// features with the exact order the cell-winner stage used.
///
/// **Cheap to derive and NOT worth storing per feature** (#565). Every field is
/// a pure function of `(sort_key, diag_sq, index, SortDirection)` — a sign
/// flip, a couple of compares and a hash mix — so callers that need a
/// priority for a *comparison* derive it on the spot rather than materializing a
/// table parallel to the feature slice. `apply_density_budget` used to build exactly
/// that table: 40 B/feature live for the whole admission fold, 2.1 GiB on a
/// 55M-row job and ~59 GiB at the 1.58B-row global scale, on top of the
/// pass-1 feature-table floor the #543 preflight warns about (64 B/row when
/// #565 measured this; 25–42 B/row since #543 item 2 made it column-major).
///
/// Four words, down from five: the `Option<f64>` sort rank became an `f64` with
/// an `-inf` sentinel ([`MISSING_SORT_RANK`]).
///
/// `hash` **stays a field** even though it is [`stable_hash`] of the next one,
/// which means the struct stores a function of its own contents. Dropping it and
/// mixing inside [`Priority::beats`] on a component-1-and-2 tie was tried and is
/// measurably slower — 24 B/+22% against 32 B/+16% on the budget at one thread,
/// `assign_scaling` at 8M rows, best of 9 interleaved rounds — because the mix
/// does not depend on the two compares ahead of it and so issues alongside them,
/// whereas making it conditional puts a three-multiply dependency chain behind
/// two branches. Since nothing materializes a `Priority` per feature any more,
/// the 8 bytes buy nothing to pay for that.
///
/// So: derive per comparison, and keep the derivation branch-free.
#[derive(Debug, Clone, Copy)]
pub(super) struct Priority {
    /// Encoded sort key, direction already applied so that "larger wins".
    /// [`MISSING_SORT_RANK`] (`-inf`) means the feature has no key; every real
    /// value is finite.
    sort_rank: f64,
    diag_sq: f64,
    hash: u64,
    /// Smaller index wins ties; stored negated-in-comparison.
    index: usize,
}

impl Priority {
    pub(super) fn new(feat: FeatureRow, dir: SortDirection) -> Self {
        Self::from_parts(feat.sort_key, feat.diag_sq(), feat.index, dir)
    }

    /// [`Priority::new`] from the three row values a priority depends on.
    /// [`FeatureTable::priority`] calls this directly so a comparison reads
    /// three columns, not the six a whole [`FeatureRow`] carries; routing
    /// both through one body keeps the two paths bit-identical.
    #[inline]
    pub(super) fn from_parts(
        sort_key: f64,
        diag_sq: f64,
        index: usize,
        dir: SortDirection,
    ) -> Self {
        // A non-finite key is a MISSING key (#428). The extractors upstream
        // already file NaN/±inf under `None`, but `AssignFeature::sort_key`
        // is reachable from the public `assign_levels` API and from
        // `--class-rank`, so the invariant that `beats` needs is enforced
        // here too — where it is cheap and where breaking it is fatal:
        // `beats` answers false in BOTH directions for a NaN, which is not a
        // strict weak order, so the cell incumbent would keep the cell
        // whatever the keys say and `sort_by` would be entitled to panic.
        // Apply direction so a plain "larger wins" comparison is correct.
        let sort_rank = if sort_key.is_finite() {
            match dir {
                SortDirection::Desc => sort_key,
                SortDirection::Asc => -sort_key,
            }
        } else {
            MISSING_SORT_RANK
        };
        // A NaN bbox diagonal is likewise UNRANKABLE (#534: the #428 argument
        // applied to component 2). `scan_feature` rejects non-finite
        // coordinates upstream, so the pipeline never produces one — but
        // `assign_levels` is public and takes the bbox verbatim, and a NaN here
        // would make `beats` answer false in BOTH directions. The winner grid
        // does not care (its contests run in position order, serial or
        // sharded — see [`for_each_winner`]), but the density budget's
        // UNSTABLE sorts do: they need a consistent comparator. Filing NaN below
        // every real diagonal (which is always `>= 0`) keeps `beats` a strict
        // total order for every possible input.
        //
        // `+inf` is NOT demoted: it is already totally ordered, and it is
        // reachable from the pipeline — a finite bbox with an extent beyond
        // ~1.3e154 (a DBL_MAX-style nodata sentinel) overflows `dx * dx`. Such a
        // feature has the largest diagonal there is and must keep winning its
        // cell exactly as it did before #534 (and in `coalesce`'s
        // representative selection, which ranks by this same `Priority`).
        let diag_sq = if diag_sq.is_nan() { -1.0 } else { diag_sq };
        Priority {
            sort_rank,
            diag_sq,
            hash: stable_hash(index),
            index,
        }
    }

    /// Returns `true` if `self` is strictly better (should win) than `other`.
    ///
    /// This is a **strict total order** on features with distinct indices: the
    /// four components are compared lexicographically, every one of them is
    /// rankable by construction (`sort_rank`: never NaN, finite when present
    /// and [`MISSING_SORT_RANK`] when not — #428; `diag_sq`: never NaN, `+inf`
    /// on overflow, negative when unrankable; `hash`, `index`: integers), and
    /// the last one, `index`, is unique per feature. So for any two features
    /// with distinct indices exactly one direction is true — which is what the
    /// density budget's unstable sorts (via [`priority_order`]) need from their
    /// comparator.
    pub(super) fn beats(&self, other: &Priority) -> bool {
        // 1. sort_rank: larger wins, and a missing key is `-inf`, which is
        //    smaller than every present (finite) one. #565 replaced a
        //    `match` on two `Option`s with this; the four cases it enumerated
        //    are all reproduced, because `-inf != finite` and `-inf < finite`:
        //    present-vs-present unchanged, present-vs-missing `true`,
        //    missing-vs-present `false`, missing-vs-missing falls through.
        //    (`!=` also keeps `-0.0` and `+0.0` a TIE, which is what the
        //    `Option` form did and what the `Asc` direction can produce from
        //    keys of `0.0` and `-0.0`.)
        if self.sort_rank != other.sort_rank {
            return self.sort_rank > other.sort_rank;
        }
        // 2. larger bbox diagonal wins.
        if self.diag_sq != other.diag_sq {
            return self.diag_sq > other.diag_sq;
        }
        // 3. larger stable hash wins. Eager, not computed here on a tie — see
        //    the note on `Priority` for the measurement that settled that.
        if self.hash != other.hash {
            return self.hash > other.hash;
        }
        // 4. smaller index wins (guarantees a strict total order).
        self.index < other.index
    }
}

/// Where one feature lands in one level's winner grid.
pub(super) enum Placement {
    /// Ineligible at this level (ladder feature, gated out, degenerate cell).
    Skip,
    /// Thinning disabled for this kind — the feature wins unconditionally.
    Wins,
    /// Contests this grid cell.
    Cell(CellKey),
}

/// The kind whose gate and grid a feature of `kind` takes at a level drawn as
/// `repr` (see [`place_feature`]).
#[inline]
fn thinned_as(kind: FeatureKind, repr: Representation) -> FeatureKind {
    match repr {
        Representation::Point if kind == FeatureKind::Polygon => FeatureKind::Point,
        _ => kind,
    }
}

/// Classify one feature for one level: the gate + banding + cell-size rules.
#[inline]
pub(super) fn place_feature(
    feat: FeatureRow,
    config: &AssignConfig,
    gsd_units: f64,
    repr: Representation,
) -> Placement {
    // Zoom-band representation (#317 / #279): at a point-band level a
    // polygon is *rendered* as a representative point, so it gates and
    // thins like one — no visibility gate (a dot is always visible) and
    // the point grid factor. It keeps its own (Polygon) grid, so
    // polygons-as-points never compete with genuine point features for
    // cells. At a square-band level a polygon stays a polygon (its
    // below-tolerance disposition is a dithered placeholder square), so
    // it keeps the polygon thinning grid, but the visibility gate is
    // bypassed too — the tiny polygons are exactly the ones the dither
    // must see, and area lost to the gate would silently deflate the
    // aggregate-area invariant.
    let effective_kind = thinned_as(feat.kind, repr);

    // Ladder features (#364) never enter a grid: their level is decided by
    // the attribute, and letting them win cells would suppress features
    // that genuinely have to compete for one.
    if feat.entry_level.is_some() {
        return Placement::Skip;
    }

    // Visibility gate (points always pass).
    let vis = if repr == Representation::Square && feat.kind == FeatureKind::Polygon {
        0.0
    } else {
        config.visibility_factor(effective_kind)
    };
    if vis > 0.0 {
        let gate = vis * gsd_units;
        if feat.diag_sq() < gate * gate {
            return Placement::Skip; // ineligible at this level
        }
    }

    // Thinning disabled for this kind (#345/#360): every feature is its
    // own cell, so every feature that passed the gate survives. This is
    // the exact form of what a vanishingly small factor (the `1e-9`
    // workaround) approximated, without depending on float resolution to
    // separate neighbours.
    if config.thinning_factor(effective_kind) == 0.0 {
        return Placement::Wins;
    }

    let cell_size = gsd_units * config.thinning_factor(effective_kind);
    // Guard against a zero/negative cell size (bad GSD input); also
    // reject NaN. A *disabled* factor is handled above; reaching here with
    // a non-positive cell size means a degenerate GSD, where skipping is
    // still the right call.
    if cell_size <= 0.0 || cell_size.is_nan() {
        return Placement::Skip;
    }
    Placement::Cell(cell_key(feat.kind, feat.center(), cell_size))
}

/// The cell of `kind`'s grid that `center` lies in.
#[inline]
fn cell_key(kind: FeatureKind, (cx, cy): (f64, f64), cell_size: f64) -> CellKey {
    (
        kind.discriminant(),
        (cx / cell_size).floor() as i64,
        (cy / cell_size).floor() as i64,
    )
}

/// Rows one rayon task places before the shards take them: a task's rows (at
/// most `32 Ki × 8 B`) stay in L2.
const WINNER_CHUNK_FEATURES: usize = 32 * 1024;

/// Chunks per rayon thread placed before each reduce.
const WINNER_CHUNKS_PER_THREAD: usize = 2;

/// Grid shards per rayon thread. The reduce is parallel **over shards**, so
/// more shards than threads is what lets work stealing even out a level whose
/// placements are unevenly distributed across cells; each shard is reduced by
/// exactly one task, so this is not a lock-granularity knob.
const WINNER_SHARDS_PER_THREAD: usize = 4;

/// How one level's winner grid is split. A test seam: production always takes
/// [`GridShape::for_pool`].
#[derive(Debug, Clone, Copy)]
struct GridShape {
    chunk_features: usize,
    /// A power of two.
    shards: usize,
    /// Chunks placed per reduce.
    block_chunks: usize,
}

impl GridShape {
    fn for_pool() -> Self {
        let threads = rayon::current_num_threads().max(1);
        GridShape {
            chunk_features: WINNER_CHUNK_FEATURES,
            shards: (threads * WINNER_SHARDS_PER_THREAD).next_power_of_two(),
            block_chunks: threads * WINNER_CHUNKS_PER_THREAD,
        }
    }
}

/// One level's rules over the feature table: everything a grid needs to turn
/// the row number it holds back into a cell and a priority.
pub(super) struct LevelCells<'a> {
    pub(super) features: &'a FeatureTable,
    pub(super) config: &'a AssignConfig,
    pub(super) gsd_units: f64,
    pub(super) repr: Representation,
}

impl LevelCells<'_> {
    /// The cell that row `pos`, a contestant, lies in.
    pub(super) fn key(&self, pos: usize) -> CellKey {
        let kind = self.features.kind(pos);
        let factor = self.config.thinning_factor(thinned_as(kind, self.repr));
        cell_key(kind, self.features.center(pos), self.gsd_units * factor)
    }

    /// Resolve one contest. The grid is the phase's dominant transient, so a
    /// cell holds ONLY its winner's row number (#306, #930): the key and the
    /// priority of that row are read back from the table.
    ///
    /// A challenger takes the cell only if it strictly [`Priority::beats`] the
    /// incumbent, so on a priority-identical pair (an exact twin — a duplicated
    /// `index`, reachable only through the public API) the EARLIER position
    /// keeps the cell. That rule is order-dependent, so a cell must see its
    /// contests in ascending position.
    pub(super) fn contest(&self, grid: &mut HashTable<usize>, pos: usize) {
        let key = self.key(pos);
        let slot = grid.entry(
            cell_hash(&key),
            |&held| self.key(held) == key,
            |&held| cell_hash(&self.key(held)),
        );
        match slot {
            Entry::Occupied(mut held) => {
                let dir = self.config.sort_direction;
                let challenger = self.features.priority(pos, dir);
                if challenger.beats(&self.features.priority(*held.get(), dir)) {
                    *held.get_mut() = pos;
                }
            }
            Entry::Vacant(cell) => {
                cell.insert(pos);
            }
        }
    }

    /// The row that holds the cell of row `pos` in `grid`.
    pub(super) fn holder(&self, grid: &HashTable<usize>, pos: usize) -> Option<usize> {
        let key = self.key(pos);
        grid.find(cell_hash(&key), |&held| self.key(held) == key)
            .copied()
    }
}

fn cell_hash(key: &CellKey) -> u64 {
    foldhash::fast::FixedState::default().hash_one(key)
}

/// The shard that owns the cell hashed to `hash`, from bits a shard's own
/// table reads neither for its buckets (the low ones) nor its tags (the top
/// seven).
fn shard_of(hash: u64, shards: usize) -> usize {
    (hash >> 40) as usize & (shards - 1)
}

/// Call `win` with every row that wins at one level: the best row of each
/// occupied cell, and every row whose kind is not thinned.
///
/// The grid is **shard-partitioned** (#534): a cell belongs to exactly one of
/// the shards' tables, decided by [`shard_of`]. One block of rows at a time:
///
/// 1. *Place* (parallel over chunks): each task runs [`place_feature`] over
///    its chunk and groups the contestants by the shard that owns their cell.
/// 2. *Reduce* (parallel over shards): each task owns one shard's table and
///    drains every chunk's group for it.
///
/// No locks and no merge: the shards hold exactly one entry per occupied cell
/// between them.
///
/// The result is the serial one. Chunks are collected in order, each chunk's
/// groups are in ascending position, a shard drains the chunks in order, and
/// blocks run one after another, so every cell sees the contests a serial
/// build would in the same order ([`LevelCells::contest`]).
///
/// (The two obvious alternatives are worse. Per-chunk *private* maps merged
/// afterwards multiply the live entries by the chunk count and pay a serial
/// merge proportional to the whole grid. One shard-*locked* grid pays a mutex
/// acquisition per placement, and on a coarse level, where the whole dataset
/// funnels into a few hundred cells, every thread queues on the handful of
/// shards holding them.)
fn for_each_winner(level: &LevelCells<'_>, shape: GridShape, win: impl Fn(usize) + Sync) {
    let GridShape {
        chunk_features,
        shards,
        block_chunks,
    } = shape;
    let rows = level.features.len();
    let mut grid: Vec<HashTable<usize>> = vec![HashTable::new(); shards];
    // One chunk's contestants grouped by shard: shard `s` owns
    // `placed[ends[s - 1]..ends[s]]`.
    let place = |chunk: Range<usize>| -> (Vec<usize>, Vec<usize>) {
        let mut contestants: Vec<(usize, usize)> = Vec::with_capacity(chunk.len());
        let mut next = vec![0usize; shards + 1];
        for pos in chunk {
            let row = level.features.row(pos);
            match place_feature(row, level.config, level.gsd_units, level.repr) {
                Placement::Skip => {}
                Placement::Wins => win(pos),
                Placement::Cell(key) => {
                    let shard = shard_of(cell_hash(&key), shards);
                    next[shard + 1] += 1;
                    contestants.push((shard, pos));
                }
            }
        }
        for s in 0..shards {
            next[s + 1] += next[s];
        }
        let mut placed = vec![0usize; contestants.len()];
        for (shard, pos) in contestants {
            placed[next[shard]] = pos;
            next[shard] += 1;
        }
        (placed, next)
    };
    for block in (0..rows).step_by(chunk_features * block_chunks) {
        let end = (block + chunk_features * block_chunks).min(rows);
        let parts: Vec<(Vec<usize>, Vec<usize>)> = (0..(end - block).div_ceil(chunk_features))
            .into_par_iter()
            .map(|c| {
                let start = block + c * chunk_features;
                place(start..(start + chunk_features).min(end))
            })
            .collect();
        grid.par_iter_mut().enumerate().for_each(|(s, cells)| {
            for (placed, ends) in &parts {
                let start = if s == 0 { 0 } else { ends[s - 1] };
                for &pos in &placed[start..ends[s]] {
                    level.contest(cells, pos);
                }
            }
        });
    }
    grid.par_iter()
        .for_each(|cells| cells.iter().for_each(|&pos| win(pos)));
}

/// Below this length a sort stays sequential: rayon's split and merge cost more
/// than std's pdqsort saves.
const PAR_SORT_MIN_LEN: usize = 64 * 1024;

/// Unstable sort by `cmp`, in parallel only when there is enough of it to pay
/// for rayon's split (at least [`PAR_SORT_MIN_LEN`] elements and more than one
/// pool thread): below the threshold std's pdqsort beats rayon's quicksort
/// outright, and a serial build must not be made slower by a change that exists
/// to speed up a parallel one. Every caller sorts by a strict total order, so
/// the result is the same either way.
pub(super) fn sort_unstable_maybe_par<T, F>(v: &mut [T], cmp: F)
where
    T: Send,
    F: Fn(&T, &T) -> Ordering + Sync,
{
    if v.len() >= PAR_SORT_MIN_LEN && rayon::current_num_threads() > 1 {
        v.par_sort_unstable_by(cmp);
    } else {
        v.sort_unstable_by(cmp);
    }
}

/// Assign every feature its coarsest surviving level.
///
/// - `features`: input features (any order; output is parallel to this slice).
/// - `level_gsds`: level GSDs in **meters**, ordered **coarse→fine** (strictly
///   decreasing is expected but not required by this function).
/// - `config`: thinning / visibility / sort configuration.
///
/// Returns per-feature `min_level`. If `level_gsds` is empty, `num_levels` is 0
/// and every feature is assigned `min_level = 0` (degenerate; callers should
/// pass at least one level).
pub fn assign_levels(
    features: &FeatureTable,
    level_gsds: &[f64],
    config: &AssignConfig,
) -> Assignment {
    assign_levels_banded(features, level_gsds, config, &[])
}

/// [`assign_levels`] with a zoom-band representation selector (#317).
///
/// `level_reprs` is parallel to `level_gsds` (missing tail entries read as
/// [`Representation::Geometry`]): [`Representation::Point`] marks a
/// point-band level, where polygon features gate and thin as points — the
/// polygon visibility gate is bypassed (their point representation is always
/// visible) and the point-thinning grid factor applies;
/// [`Representation::Square`] bypasses the gate but keeps the polygon grid.
/// Lines and genuine points are unaffected at every level.
///
/// Boundary-zoom note: winning a point-band cell lowers a polygon's
/// `min_level` like any other win, so a small polygon
/// admitted to the band is also a *member* of the finer polygon levels down
/// to canonical. Write-time simplification still applies its 1×GSD
/// visibility gate there, so sub-visible polygons drop from those finer
/// levels' output (or collapse per the disposition); per the #259 sweep
/// (corpus/SWEEPS.md Decision 6), polygons between the 1×GSD write gate and
/// the 2×GSD assign gate are mostly killed by RDP anyway.
#[expect(
    clippy::disallowed_types,
    reason = "#930: the shards of one level's grid write disjoint rows of the levels"
)]
pub fn assign_levels_banded(
    features: &FeatureTable,
    level_gsds: &[f64],
    config: &AssignConfig,
    level_reprs: &[Representation],
) -> Assignment {
    use std::sync::atomic::{AtomicU8, Ordering::Relaxed};

    let num_levels_usize = level_gsds.len();
    let num_levels = num_levels_usize.min(u8::MAX as usize) as u8;

    // Degenerate: no levels defined.
    if num_levels_usize == 0 {
        return Assignment {
            min_levels: vec![0; features.len()],
            num_levels: 0,
        };
    }

    let finest = num_levels - 1;

    // Start every feature at the finest level: a feature that never wins a
    // coarser cell falls through to the canonical (finest) level (spec §2.3).
    let mut min_levels: Vec<u8> = vec![finest; features.len()];

    // Attribute-driven entry levels (#364) are authoritative: they replace the
    // gate/thinning outcome rather than refining it, in both directions. A
    // strong-but-tiny feature is admitted at a level the gate would have
    // dropped it from, and a weak-but-large one is held back from a level it
    // would otherwise have won — which is the whole point, since the geometry
    // ranking is backwards for this data. Applied before the winner passes so
    // the fold below (which only ever *lowers*) cannot move a ladder feature.
    // Element-wise over the dataset, so both the count and the write go wide
    // (#534): each output slot has exactly one input, so there is no reduction
    // order to depend on.
    let laddered = features
        .entry_levels()
        .par_iter()
        .filter(|&&e| e != NO_ENTRY_LEVEL)
        .count();
    if laddered > 0 {
        min_levels
            .par_iter_mut()
            .zip(features.entry_levels().par_iter())
            .for_each(|(slot, &entry)| {
                if entry != NO_ENTRY_LEVEL {
                    *slot = entry.min(finest);
                }
            });
        log::info!(
            "[assign] entry-zoom ladder (#364): {laddered} of {} feature(s) take an \
             attribute-driven level, exempt from visibility gates and thinning",
            features.len()
        );
    }

    // Per level, coarse→fine, run one cell-winner pass. State is O(cells).
    //
    // The finest level is skipped: `min_levels` already starts at `finest`, so
    // its cell-winner pass can only re-assign winners to a level they already
    // hold — pure dead work, and (crucially) its grid is the single largest
    // one (at fine GSD nearly every feature wins its own cell), so skipping it
    // also removes the biggest allocation. Only coarse levels can *lower* a
    // feature's `min_level`.
    //
    // One level at a time: each runs across the whole pool, so overlapping
    // them would only add up their grids (#306, #930).
    let min_levels: Vec<AtomicU8> = min_levels.into_iter().map(AtomicU8::new).collect();
    for (level, &gsd_units) in level_gsds[..finest as usize].iter().enumerate() {
        let cells = LevelCells {
            features,
            config,
            gsd_units,
            repr: level_reprs.get(level).copied().unwrap_or_default(),
        };
        for_each_winner(&cells, GridShape::for_pool(), |pos| {
            min_levels[pos].fetch_min(level as u8, Relaxed);
        });
    }

    Assignment {
        min_levels: min_levels.into_iter().map(AtomicU8::into_inner).collect(),
        num_levels,
    }
}

// ============================================================================
// Density-based budgets (Q2)
// ============================================================================
//
// Cell-winner thinning (above) stops binding once the grid cell is smaller than
// the typical feature spacing: at mid zooms *every* feature wins its own cell,
// so counts plateau at ~the whole dataset (Portland roads: ours/tippecanoe ≈
// 2–3x at z9–z11; see `corpus/SWEEPS.md`). Tippecanoe instead applies a
// rank-ordered drop-rate per zoom. This stage layers that on top of the
// cell-winner assignment: it imposes a per-level feature **budget** that decays
// geometrically toward coarse zooms and drops the lowest-priority survivors
// (by the same Q1 [`Priority`] order) until each level meets its budget.
//
// # Budget shape (tippecanoe drop-rate analog)
//
// The finest (canonical) level keeps everything. Each coarser level keeps a
// `1/drop_rate` fraction of the finer one, so the budget at level `L` is
// `budget(L) = N · (1/drop_rate)^(finest − L)` where `N` is the input feature
// count. The cut is a *ceiling*: a level whose cell-winner survivor count is
// already below its budget is left untouched (coarse zooms are cell-winner
// limited, not density limited). A floor ([`MIN_DENSITY_LEVEL_FEATURES`]) leaves
// already-sparse levels alone entirely.
//
// The rate knows nothing of tiles, so far from the finest level it left coarse
// tiles nearly empty (#947). A points budget is therefore never under the one
// that keeps [`DensityBudgetConfig::tile_target`] features in the level's
// busiest tile.
//
// # Spatial fairness (tippecanoe gamma analog)
//
// A global rank-ordered cut would empty sparse rural neighborhoods to keep dense
// cities under budget. Instead the per-level budget is shared across coarse
// **super-cells** ([`SUPERCELL_GSD_FACTOR`] × GSD): each super-cell keeps its
// top-priority features up to an allocation `∝ population^(1/gamma)`,
// water-filled so no cell is allocated more than it has and the surplus flows to
// cells still under their cap. The allocation is of everything the level
// keeps: the features coarser levels admitted count against their cell, and
// its newcomers get the rest (#850). With `gamma = 1` the allocation is proportional
// (every neighborhood keeps the same fraction); `gamma > 1` is **sublinear** —
// dense neighborhoods keep proportionally fewer, sparse ones proportionally
// more. This is exactly tippecanoe's `-g`/gamma dot-dropping ("reduces dots to
// the `1/gamma` power of the original count in dense areas"; see
// `gap_density.rs`), applied per super-cell instead of globally.
//
// # Monotonicity / correctness
//
// Admission is greedy coarse→fine and a feature, once admitted, is never
// dropped at a finer level (its `min_level` is the level it was admitted at).
// This keeps every level a superset of the coarser ones and — because the finest level admits
// every remaining feature — the canonical level is never thinned (spec §2.3).

/// Super-cell edge length for spatial-fairness budget allocation, as a multiple of the level GSD.
///
/// The length is in Web Mercator meters, whatever the CRS (#850). A super-cell
/// is the neighborhood over which the per-level budget is shared; `128 × GSD`
/// is an eighth of a tile at the default `--gsd-base` — coarse enough to hold many
/// features (so the budget can bind) yet fine enough that a city spans many
/// cells (so rural areas are not starved to feed it).
pub const SUPERCELL_GSD_FACTOR: f64 = 128.0;

/// Levels with fewer surviving features than this are exempt from the density budget.
///
/// Such levels are already grid-thinning-limited (sparse) rather than
/// density-limited, so a budget would only fight the cell-winner stage. This is
/// what keeps coarse zooms essentially unchanged under the default budget.
pub const MIN_DENSITY_LEVEL_FEATURES: usize = 256;

/// Configuration for the Q2 density budget (see the module section above).
#[derive(Debug, Clone, Copy, serde::Serialize, serde::Deserialize)]
#[cfg_attr(feature = "cli", derive(clap::Args))]
#[serde(default, deny_unknown_fields)]
#[non_exhaustive]
pub struct DensityBudgetConfig {
    /// Master switch. When `false`, [`apply_density_budget`] is an identity and
    /// the pipeline reproduces the pre-Q2 cell-winner behavior byte-for-byte.
    #[serde(rename = "density_drop")]
    #[cfg_attr(feature = "cli", arg(default_value_t = Self::default().enabled, action = clap::ArgAction::SetFalse, long = "no-density-drop", id = "density_drop", help_heading = "Density budget"))]
    #[cfg_attr(feature = "cli", arg(help = "Turn off the per-level density budget, leaving cell-winner thinning only", long_help = None))]
    pub enabled: bool,
    /// Per-level drop rate: each coarser level keeps `1/drop_rate` of the next
    /// finer level. Must be `> 1` (values `<= 1` disable the budget). Larger ⇒
    /// coarser levels shed harder.
    #[cfg_attr(feature = "cli", arg(
        long,
        value_name = "F",
        default_value_t = Self::default().drop_rate,
        help_heading = "Density budget"
    ))]
    #[cfg_attr(feature = "cli", arg(help = "Density budget decay: each coarser level keeps the next finer level's budget divided by this rate. Larger values thin mid zooms more. A rate at or below one silently disables the budget", long_help = None))]
    pub drop_rate: f64,
    /// Spatial-fairness strength (`>= 1`; smaller is rejected by validation). `1.0` = proportional cut; larger =
    /// sublinear, protecting sparse neighborhoods (dense areas kept to the
    /// `1/gamma` power of their population).
    #[serde(rename = "drop_gamma")]
    #[cfg_attr(feature = "cli", arg(long = "drop-gamma", id = "drop_gamma",
        value_name = "F",
        default_value_t = Self::default().gamma,
        help_heading = "Density budget"
    ))]
    #[cfg_attr(feature = "cli", arg(help = "Sparse-area protection, at least 1: 1 reduces every neighborhood equally; larger values protect sparse areas more. Smaller values are rejected", long_help = None))]
    pub gamma: f64,
    /// The budget never thins a level's busiest tile below this many points
    /// (#947); the other tiles keep the same share of theirs. `0` leaves the
    /// drop rate alone, and so does a budget that also thins lines or
    /// polygons. Approximate when `gamma` is above 1.
    #[serde(rename = "drop_tile_target")]
    #[cfg_attr(feature = "cli", arg(long = "drop-tile-target", id = "drop_tile_target",
        value_name = "N",
        default_value_t = Self::default().tile_target,
        help_heading = "Density budget"
    ))]
    #[cfg_attr(feature = "cli", arg(help = "About how many points the busiest tile of a zoom keeps before the budget thins it further; other tiles keep the same share of theirs. 0 lets --drop-rate decide alone, as do --drop-lines and --drop-polygons", long_help = None))]
    pub tile_target: usize,
    /// Which geometry kinds the budget thins (#745). A kind left out keeps
    /// its cell-winner level and does not count toward `N`. Default: points
    /// only, as tippecanoe's `-r` (lines and polygons opt in, its
    /// `--drop-lines` / `--drop-polygons`).
    #[cfg_attr(feature = "cli", command(flatten))]
    pub kinds: BudgetKinds,
}

with_setters!(DensityBudgetConfig {
    with_enabled => enabled: bool,
    with_drop_rate => drop_rate: f64,
    with_gamma => gamma: f64,
    with_tile_target => tile_target: usize,
    with_kinds => kinds: BudgetKinds,
});

/// The geometry kinds a [`DensityBudgetConfig`] thins (#745).
///
/// tippecanoe's drop rate (`-r`) thins only points unless `--drop-lines` or
/// `--drop-polygons` is given: removing a point leaves no hole, removing a
/// polygon from a coverage does.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[cfg_attr(feature = "cli", derive(clap::Args))]
#[serde(default, deny_unknown_fields)]
#[non_exhaustive]
pub struct BudgetKinds {
    #[serde(skip)]
    #[cfg_attr(feature = "cli", arg(skip = Self::default().points))]
    pub points: bool,
    #[serde(rename = "drop_lines")]
    #[cfg_attr(
        feature = "cli",
        arg(
            long = "drop-lines",
            id = "drop_lines",
            help_heading = "Density budget"
        )
    )]
    #[cfg_attr(feature = "cli", arg(help = "Apply the density budget to lines as well as points: smaller, faster tiles that drop line features at coarse zooms (tippecanoe's `--drop-lines`)", long_help = None))]
    pub lines: bool,
    #[serde(rename = "drop_polygons")]
    #[cfg_attr(
        feature = "cli",
        arg(
            long = "drop-polygons",
            id = "drop_polygons",
            help_heading = "Density budget"
        )
    )]
    #[cfg_attr(feature = "cli", arg(help = "Apply the density budget to polygons as well as points. Removing a polygon leaves a hole in a coverage such as admin areas or parcels, so the budget excludes polygons by default (tippecanoe's `--drop-polygons`). Polygons too small to see (outside `square` representation bands), or removed by `--polygon-thinning`, still become placeholder squares, so coarse zooms can hold more features than the budget; `--no-collapse` removes them outside `square` bands", long_help = None))]
    pub polygons: bool,
}

with_setters!(BudgetKinds {
    with_points => points: bool,
    with_lines => lines: bool,
    with_polygons => polygons: bool,
});

impl DensityBudgetConfig {
    /// The tile target, where it applies. Points only: a line's or a
    /// polygon's bytes say nothing about how many of them fill a tile.
    pub(super) fn active_tile_target(&self) -> Option<usize> {
        (self.tile_target > 0 && self.kinds == BudgetKinds::POINTS).then_some(self.tile_target)
    }
}

impl BudgetKinds {
    /// Every kind: the budget before #745.
    pub const ALL: Self = Self {
        points: true,
        lines: true,
        polygons: true,
    };
    /// Points only: tippecanoe's default.
    pub const POINTS: Self = Self {
        points: true,
        lines: false,
        polygons: false,
    };

    /// Whether the budget thins features of `kind`.
    pub fn includes(self, kind: FeatureKind) -> bool {
        match kind {
            FeatureKind::Point => self.points,
            FeatureKind::Line => self.lines,
            FeatureKind::Polygon => self.polygons,
        }
    }
}

impl Default for BudgetKinds {
    fn default() -> Self {
        Self::POINTS
    }
}

impl std::str::FromStr for BudgetKinds {
    type Err = String;

    /// A comma-separated list of `points`, `lines`, `polygons`, or `none`.
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let mut kinds = Self {
            points: false,
            lines: false,
            polygons: false,
        };
        for part in s.split(',').map(str::trim).filter(|p| !p.is_empty()) {
            match part {
                "points" => kinds.points = true,
                "lines" => kinds.lines = true,
                "polygons" => kinds.polygons = true,
                "none" => {}
                other => {
                    return Err(format!(
                        "unknown geometry kind {other:?}: expected points, lines, polygons or none"
                    ))
                }
            }
        }
        Ok(kinds)
    }
}

impl Default for DensityBudgetConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            // DIVERGENCE FROM TIPPECANOE: gentler than its `-r 2.5`, which
            // `--preset tippecanoe` restores, so that middle zooms still show
            // where points are dense (#964, `corpus/SWEEPS.md`). Points only
            // by default (#745).
            drop_rate: 1.75,
            gamma: 1.0,
            // DIVERGENCE FROM TIPPECANOE: its `-r` applies however few points
            // a tile holds. This stops a layer from leaving its coarse tiles
            // nearly empty (#947, `corpus/SWEEPS.md` Decision 15).
            tile_target: 4000,
            kinds: BudgetKinds::default(),
        }
    }
}

/// Apply the Q2 per-level density budget on top of a cell-winner [`Assignment`].
///
/// `features`, `level_gsds` and `config` (for the [`SortDirection`]) must
/// be the exact inputs passed to [`assign_levels`] that produced `assignment`,
/// which is updated in place. When the budget is disabled (or degenerate) it
/// comes back unchanged.
/// `gsd_base` is the number of GSDs across one of the levels' tiles.
pub fn apply_density_budget(
    mut assignment: Assignment,
    features: &FeatureTable,
    level_gsds: &[f64],
    config: &AssignConfig,
    budget: &DensityBudgetConfig,
    gsd_base: f64,
) -> Assignment {
    let num_levels = assignment.num_levels as usize;
    // Off-switch / degenerate: return the cell-winner assignment untouched.
    if !budget.enabled
        || budget.drop_rate <= 1.0
        || budget.drop_rate.is_nan()
        || features.is_empty()
        || num_levels < 2
    {
        return assignment;
    }

    // #745: the features of a kind the budget leaves alone keep their
    // cell-winner level and do not count toward N.
    let budgeted = |i: usize| budget.kinds.includes(features.kind(i));
    let n = (0..features.len())
        .into_par_iter()
        .filter(|&i| budgeted(i))
        .count();
    if n == 0 {
        return assignment;
    }
    let finest = num_levels - 1;

    let min_levels = &mut assignment.min_levels;
    let dir = config.sort_direction;

    let keep_frac = 1.0 / budget.drop_rate;
    let total = n as f64;
    let effective_budget = |level: usize| -> usize {
        let raw = total * keep_frac.powi((finest - level) as i32);
        (raw.round() as usize).max(MIN_DENSITY_LEVEL_FEATURES)
    };

    // Greedy admission, coarse→fine, in the one byte per feature the levels
    // take (#930). At `level`, a feature below it was admitted by a coarser
    // level and stays; the ones AT it are its candidates; and a candidate the
    // budget turns away moves to the next level, where it is a candidate
    // again. The finest level admits all that are left (canonical fidelity).
    let mut kept_count = 0usize;

    // The fold itself is STRICTLY SERIAL and stays that way (#534): it threads
    // `kept_count` coarse→fine, and what a level may admit depends on what every
    // coarser level already spent. Only the O(dataset) work *inside* one level
    // runs in parallel.
    for (level, &gsd_m) in level_gsds.iter().enumerate().take(finest) {
        let level_u8 = level as u8;
        let rows = |keep: fn(&u8, &u8) -> bool| {
            let levels = min_levels.par_iter().enumerate();
            levels
                .filter(move |&(i, l)| keep(l, &level_u8) && budgeted(i))
                .map(|(i, _)| i)
        };
        let cands = rows(u8::eq).count();
        let budget_l = effective_budget(level);
        // The share of its points the level's busiest tile needs to reach the
        // target. One share for the whole level, so tiles stay as dense
        // against each other as their points are.
        let share = if cands == 0 || kept_count + cands <= budget_l {
            1.0
        } else if let Some(tile_target) = budget.active_tile_target() {
            // The tile of the zoom the level exports at, which a `--gsd` level
            // is rounded to.
            let nominal = gsd_m * gsd_base / super::level::GSD_TILE_BASE;
            let tile_m = 2.0 * crate::tile::WEBMERC_HALF_M
                / libm::exp2(super::simplify::export_zoom(nominal, None));
            // What the level keeps already and its candidates.
            tile_target as f64 / busiest_tile(rows(u8::le), features, tile_m) as f64
        } else {
            0.0
        };

        if share >= 1.0 {
            // Everything fits: admit all.
            kept_count += cands;
            continue;
        }

        // Budget binds: keep the top `available` candidates, fairly distributed
        // across super-cells, by Q1 priority within each cell. The share is of
        // all the level keeps, so the features coarser levels admitted count
        // against their cell's (#850).
        let chosen = select_budget_survivors(
            rows(u8::eq),
            rows(u8::lt),
            // Zero when grandfathered survivors already fill the budget:
            // newcomers are deferred, except to a tile that would be empty
            // (#850).
            (budget_l.saturating_sub(kept_count), share),
            features,
            dir,
            gsd_m,
            budget.gamma,
        );
        min_levels.par_iter_mut().enumerate().for_each(|(i, l)| {
            if *l == level_u8 && budgeted(i) {
                *l += 1;
            }
        });
        for &i in &chosen {
            min_levels[i] = level_u8;
        }
        kept_count += chosen.len();
    }
    assignment
}

/// Order two candidates, identified by their position in `features`, best-first
/// by Q1 [`Priority`] (a strict total order).
///
/// The two priorities are **derived here, per comparison**, not looked up in a
/// precomputed table (#565). `Priority` is a handful of arithmetic ops on three
/// row values, and the table it replaces was 40 B live per feature for the
/// whole of `apply_density_budget` — the largest single allocation in the
/// phase and the one that made the assignment's true peak roughly 2.2× the
/// feature table on a 55M-row job.
///
/// What the derivation costs in memory traffic depends on the table layout.
/// When #565 made this trade the table was an array of 64-byte structs, so a
/// row was one cache line and the derivation read no line a table probe would
/// not have. The column-major [`FeatureTable`] (#543) spreads a row over
/// separate columns, so each side of a comparison is one random read per
/// column it touches. That is why this goes through
/// [`FeatureTable::priority`], which reads the three columns a priority
/// depends on (`sort_key`, `diag_sq`, `index`), and not through
/// [`FeatureTable::row`], which would read six. Measured on `assign_scaling`
/// (8M rows, 14 levels, 1 GiB grid budget, best of 3, two interleaved rounds
/// against the array-of-structs build on one 4-core machine): through `row`
/// the density budget was 35–44% slower at one thread and 24–26% slower at
/// four; through `priority` it is 5–14% *faster* at one thread and 5–9% at
/// four (9.9–10.5 s vs 11.1–11.5 s, and 3.4 s vs 3.6–3.7 s), the three
/// columns being 24 B of reads where the struct was a 64 B line.
///
/// The position fallback is what makes this a *consistent* comparator rather
/// than one that answers `Greater` in both directions: two features can only tie
/// on every `Priority` component if they share an `index` (impossible from the
/// pipeline, reachable through the public API), and `sort_by` is entitled to
/// misbehave when a comparator contradicts itself. Ordering such a tie by
/// position also makes the sort's output independent of how the input was
/// chunked, which the parallel sorts below need (#534).
#[inline]
fn priority_order(features: &FeatureTable, dir: SortDirection, a: usize, b: usize) -> Ordering {
    if a == b {
        return Ordering::Equal;
    }
    let pa = features.priority(a, dir);
    let pb = features.priority(b, dir);
    if pa.beats(&pb) {
        Ordering::Less
    } else if pb.beats(&pa) {
        Ordering::Greater
    } else {
        a.cmp(&b)
    }
}

/// Choose `available` survivors from `cands` for one level: partition into
/// super-cells, fair-allocate the budget across them ([`newcomer_allocs`]) and keep
/// each cell's top-priority members. Deterministic (cells iterated in sorted
/// key order; ties broken by [`Priority`]'s index tiebreak).
/// `pub(super)` so the coalescing stage (`super::coalesce`) can apply the
/// same per-level budget + spatial fairness to merged chains.
///
/// `held` are the positions of the features the level keeps already: they
/// count against their cell's share, and only what is left of it goes to
/// the cell's candidates (#850). Shared out among the newcomers alone, a
/// sparse cell's share was rounded afresh at each level, so the levels'
/// roundings compounded and emptied it.
///
/// `cands` gives *positions* in `features`, and each candidate's priority is
/// derived from `features[pos]` and `dir` as it is needed (#565) — there is no
/// priority table. Taking `dir` rather than a `&[Priority]` also makes the
/// old "the table must be parallel to `features` and built with the same
/// direction" precondition unrepresentable.
pub(super) fn select_budget_survivors(
    cands: impl ParallelIterator<Item = usize>,
    held: impl ParallelIterator<Item = usize>,
    (available, share): (usize, f64),
    features: &FeatureTable,
    dir: SortDirection,
    gsd_m: f64,
    gamma: f64,
) -> Vec<usize> {
    // In Web Mercator meters; see `super_cell`.
    let super_m = gsd_m * SUPERCELL_GSD_FACTOR;

    // Degenerate super-cell size (non-positive or NaN): fall back to a global
    // priority cut.
    if super_m <= 0.0 || super_m.is_nan() {
        let mut all: Vec<usize> = cands.collect();
        sort_unstable_maybe_par(&mut all, |&a, &b| priority_order(features, dir, a, b));
        all.truncate(available);
        return all;
    }

    let cell_of = |&i: &usize| {
        let (cx, cy) = features.center(i);
        super_cell(cx, cy, super_m)
    };
    // Positions first, then tags of a known count: collecting the tags through
    // the filter would hold them twice.
    let held: Vec<usize> = held.collect();
    let mut held_cells: Vec<SuperCell> = held.par_iter().map(cell_of).collect();
    drop(held);
    sort_unstable_maybe_par(&mut held_cells, Ord::cmp);

    // Super-cell partition by SORT rather than by hashmap-of-vecs (#534):
    // tagging is an element-wise map and both sorts below are parallel sorts, so
    // this whole stage — the O(dataset) half of the density budget — goes wide,
    // where the hashmap it replaces was serial and could not be split across
    // threads without either a lock per candidate or a merge tail.
    let cands: Vec<usize> = cands.collect();
    let mut tagged: Vec<Tagged> = cands
        .par_iter()
        .map(|i| Tagged {
            cell: cell_of(i),
            pos: *i,
        })
        .collect();
    drop(cands);
    // A sort, then a per-cell partition, not one combined `(cell, Priority)`
    // sort. The cheap sort groups the cells — a derived `Ord` on [`Tagged`],
    // no indirection — and the expensive comparison
    // (`priority_order`, random probes into the table) then runs only WITHIN
    // a cell, as a linear selection, and in parallel.
    sort_unstable_maybe_par(&mut tagged, Ord::cmp);

    // Cells are now contiguous ascending runs.
    let mut pops: Vec<usize> = Vec::new();
    let mut starts: Vec<usize> = Vec::new();
    for (i, entry) in tagged.iter().enumerate() {
        if i == 0 || { tagged[i - 1].cell } != entry.cell {
            starts.push(i);
            pops.push(0);
        }
        *pops.last_mut().expect("a run was started") += 1;
    }

    // validate_options refuses gamma < 1; the clamp keeps direct library callers
    // (apply_density_budget, CoalesceParams::budget) on their previous behavior.
    let alpha = 1.0 / gamma.max(1.0);
    let cells: Vec<SuperCell> = starts.iter().map(|&s| tagged[s].cell).collect();
    let allocs = newcomer_allocs(&cells, &pops, &held_cells, (available, share), alpha);

    // Move each run's best `alloc` to its front. The runs are disjoint
    // subslices, so each is owned outright by the task that partitions it.
    // `priority_order` is a strict total order, so the best `alloc` of a run
    // — and therefore the SET `chosen` — is unique: partitioning in parallel
    // cannot change it. A run that keeps none or all is not compared at all,
    // so a level with no room left (#850) costs no priority comparison.
    let mut runs: Vec<(&mut [Tagged], usize)> = Vec::with_capacity(starts.len());
    let mut rest = tagged.as_mut_slice();
    for (&pop, &alloc) in pops.iter().zip(&allocs) {
        let (run, tail) = rest.split_at_mut(pop);
        runs.push((run, alloc));
        rest = tail;
    }
    runs.par_iter_mut().for_each(|(run, alloc)| {
        if *alloc > 0 && *alloc < run.len() {
            run.select_nth_unstable_by(*alloc - 1, |a, b| {
                priority_order(features, dir, a.pos, b.pos)
            });
        }
    });
    drop(runs);

    let mut chosen = Vec::with_capacity(available);
    for ((&start, &pop), alloc) in starts.iter().zip(&pops).zip(allocs) {
        chosen.extend(tagged[start..start + alloc.min(pop)].iter().map(|t| t.pos));
    }
    chosen
}

/// A candidate and its super-cell. Packed, or `u128`'s alignment would pad its
/// 24 bytes to 32.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
#[repr(Rust, packed(8))]
struct Tagged {
    cell: SuperCell,
    pos: usize,
}

/// Each candidate cell's allocation when the level keeps `held` already
/// (sorted cells, one entry per feature) and admits `available` more: the
/// level's whole budget is shared over every cell's total ([`water_level`]),
/// and a cell's candidates get what its share leaves after its held
/// features. The allocations sum to `available`, plus the tile floor below;
/// `share` raises `available` until every cell keeps that part of its total.
fn newcomer_allocs(
    cells: &[SuperCell],
    pops: &[usize],
    held: &[SuperCell],
    (available, share): (usize, f64),
    alpha: f64,
) -> Vec<usize> {
    // Merge the two sorted cell lists into one, in key order.
    let (mut keys, mut totals, mut held_in, mut cand_at) =
        (Vec::new(), Vec::new(), Vec::new(), Vec::new());
    let (mut c, mut h) = (0, 0);
    while c < cells.len() || h < held.len() {
        let key = match (cells.get(c), held.get(h)) {
            (Some(a), Some(b)) => *a.min(b),
            (Some(a), None) => *a,
            (None, Some(b)) => *b,
            (None, None) => unreachable!("the loop condition"),
        };
        let start = h;
        while held.get(h) == Some(&key) {
            h += 1;
        }
        let mut total = h - start;
        if cells.get(c) == Some(&key) {
            cand_at.push(totals.len());
            total += pops[c];
            c += 1;
        }
        keys.push(key);
        totals.push(total);
        held_in.push(h - start);
    }
    // The budget that gives every cell `share` of its total. A cell already
    // past it keeps its held features, which must not count against the rest.
    let filled: f64 = held_in
        .iter()
        .zip(&totals)
        .map(|(&h, &t)| (h as f64).max(share * t as f64))
        .sum();
    let available = available.max((filled.round() as usize).saturating_sub(held.len()));
    let quota = water_level(&held_in, &totals, held.len() + available, alpha);
    // Round the running total of the newcomers' shares, in Z-order, and give
    // each cell the step it adds. This is tippecanoe's `-g 0` carry from one
    // feature to the next, at cell grain: cells whose shares are each under
    // one still get one every `1/share` cells. Handing the leftover out by
    // largest fractional part gave it all to the first cells of a tie, so
    // equal small shares emptied every later sparse cell. A step is at most
    // `ceil(share) <= pop`, and the steps sum to the rounded total.
    let (mut cum, mut handed) = (0.0f64, 0usize);
    let mut allocs: Vec<usize> = cand_at
        .iter()
        .zip(pops)
        .map(|(&t, &pop)| {
            cum += quota[t] - held_in[t] as f64;
            let upto = (cum.round().max(0.0) as usize).min(available);
            let step = upto.saturating_sub(handed).min(pop);
            handed += step;
            step
        })
        .collect();
    // tippecanoe keeps the first feature of every tile at every zoom,
    // whatever the drop rate ("the first feature in each tile is always
    // kept", tile.cpp:1295), so a tile the budget would leave empty keeps
    // its first cell's best candidate, past the budget.
    let (mut t, mut a) = (0, 0);
    while t < keys.len() {
        let tile = tile_of(&keys[t]);
        let (first, mut kept) = (a, 0);
        while t < keys.len() && tile_of(&keys[t]) == tile {
            kept += held_in[t];
            if cand_at.get(a) == Some(&t) {
                kept += allocs[a];
                a += 1;
            }
            t += 1;
        }
        if kept == 0 && a > first {
            allocs[first] = 1;
        }
    }
    allocs
}

/// The number of `pool` features in the tile that holds the most, at least 1.
fn busiest_tile(
    pool: impl ParallelIterator<Item = usize>,
    features: &FeatureTable,
    tile_m: f64,
) -> usize {
    let mut tiles: Vec<SuperCell> = pool
        .map(|i| features.center(i))
        // No tile holds a point past the Web Mercator domain.
        .filter(|(_, cy)| cy.abs() <= crate::tile::WEBMERC_HALF_M)
        .map(|(cx, cy)| super_cell(cx, cy, tile_m))
        .collect();
    sort_unstable_maybe_par(&mut tiles, Ord::cmp);
    tiles
        .chunk_by(|a, b| a == b)
        .map(<[_]>::len)
        .max()
        .unwrap_or(1)
}

/// A super-cell's sort key: the Z-order (Morton) code of its grid index.
/// The code puts the cells of one tile next to each other, as tippecanoe's
/// quadkey index puts the features (#850), so [`newcomer_allocs`]'s running
/// total carries a remainder across a tile's cells and finds a tile's cells
/// in one run.
type SuperCell = u128;

/// Morton bits of a tile's cells: a tile is `--gsd-base` GSDs, 1024 by
/// default, so 8 × 8 cells.
const TILE_SHIFT: u32 = 2 * (1024 / SUPERCELL_GSD_FACTOR as u64).trailing_zeros();

/// The super-cell, `super_m` Web Mercator meters a side, that `(mx, my)`
/// lies in: the grid's 8 × 8 blocks are the level's tiles.
fn super_cell(mx: f64, my: f64, super_m: f64) -> SuperCell {
    use crate::tile::WEBMERC_HALF_M as HALF;
    // Cells across the world: a power of two on a zoom level, but its GSD
    // carries the rounded 40,075,016.69 m circumference, so snap it, or the
    // grid drifts off the exact tile edges.
    let n = 2.0 * HALF / super_m;
    let n = if (n - n.round()).abs() <= 1e-6 * n {
        n.round()
    } else {
        n
    };
    // From the world's north-west corner, as tiles are counted: y grows
    // south, and a cell holds its west and north edges.
    morton(
        ((mx + HALF) / (2.0 * HALF) * n).floor() as i64,
        ((HALF - my) / (2.0 * HALF) * n).floor() as i64,
    )
}

/// The Morton code of grid index `(gx, gy)`. Flipping the sign bit maps i64
/// onto u64 in order, by a multiple of a tile, so a tile's cells stay
/// aligned; 64 bits a side need a u128 code.
fn morton(gx: i64, gy: i64) -> SuperCell {
    let spread = |g: i64| {
        let g = (g as u64) ^ (1 << 63);
        let half = |h: u64| u128::from(super::auto_zoom::spread_bits(h as u32));
        (half(g >> 32) << 64) | half(g)
    };
    spread(gx) | (spread(gy) << 1)
}

/// The tile a super-cell lies in, at the default `--gsd-base`: its code
/// without the cell's place in the tile.
fn tile_of(cell: &SuperCell) -> u128 {
    cell >> TILE_SHIFT
}

/// The water level's shares: cell `i` gets `λ · hiᵢ^alpha` clamped to
/// `[loᵢ, hiᵢ]`, with `λ` set so the shares sum to `budget`. `lo` is what a
/// cell keeps already and `hi` all it has, so a cell over its share keeps
/// `lo` and the rest flows to the others, and no cell gets more than it has.
/// The sum is piecewise linear in `λ`, so one sweep over the sorted points
/// where a cell leaves `lo` or reaches `hi` finds it: `O(n log n)`, where
/// settling cells one round at a time was quadratic (#850).
fn water_level(lo: &[usize], hi: &[usize], budget: usize, alpha: f64) -> Vec<f64> {
    let clamp_at = |lambda: f64| -> Vec<f64> {
        lo.iter()
            .zip(hi)
            .map(|(&l, &h)| (lambda * libm::pow(h as f64, alpha)).clamp(l as f64, h as f64))
            .collect()
    };
    let sum_lo: usize = lo.iter().sum();
    if budget <= sum_lo {
        return clamp_at(0.0);
    }
    if budget >= hi.iter().sum::<usize>() {
        return clamp_at(f64::INFINITY);
    }
    // (λ, slope change, constant change) where a cell turns linear or full.
    let mut events: Vec<(f64, f64, f64)> = Vec::with_capacity(2 * hi.len());
    for (&l, &h) in lo.iter().zip(hi).filter(|&(_, &h)| h > 0) {
        let w = libm::pow(h as f64, alpha);
        events.push((l as f64 / w, w, -(l as f64)));
        events.push((h as f64 / w, -w, h as f64));
    }
    events.sort_unstable_by(|a, b| a.0.total_cmp(&b.0));
    let (target, mut slope, mut constant) = (budget as f64, 0.0, sum_lo as f64);
    let mut lambda = events.last().map_or(0.0, |e| e.0);
    for &(x, d_slope, d_constant) in &events {
        if slope > 0.0 && constant + slope * x >= target {
            lambda = (target - constant) / slope;
            break;
        }
        slope += d_slope;
        constant += d_constant;
    }
    clamp_at(lambda)
}

#[cfg(test)]
mod tests {

    /// Array-of-structs fixture → the column-major table the engine takes
    /// (#543). Tests build small `Vec<AssignFeature>`/array fixtures; the
    /// pipeline fills a [`FeatureTable`] directly from the scan, so this
    /// conversion exists only here.
    /// The default config with polygon thinning at its pre-#745 1×GSD, for
    /// the tests of the cell-winner mechanics themselves (the default is
    /// now off for polygons).
    fn thinning_cfg() -> AssignConfig {
        AssignConfig {
            polygon_thinning: 1.0,
            ..super::super::convert::ConvertOptions::pre_964().assign
        }
    }

    fn table(feats: &[AssignFeature]) -> FeatureTable {
        feats.iter().collect()
    }
    use super::*;
    use crate::overview::level::{gsd_with_base, GSD_TILE_BASE};

    /// GSD table from spec §5.2 for the zooms we test with.
    fn gsd(z: u32) -> f64 {
        40_075_016.69 / 1024.0 / 2f64.powi(z as i32)
    }

    fn point(index: usize, x: f64, y: f64) -> AssignFeature {
        AssignFeature {
            index,
            bbox: [x, y, x, y],
            kind: FeatureKind::Point,
            sort_key: None,
            entry_level: None,
        }
    }

    /// #428: a NaN in the sort-key column must rank as a MISSING key (below
    /// every real key), not as a value `Priority::beats` cannot order.
    ///
    /// `beats` answers false in both directions for a NaN, so the incumbent of
    /// a cell wins it no matter what its key says: put the NaN row first and
    /// the documented "larger sort key wins" rule silently inverts. The fix is
    /// upstream — the key never reaches the comparator as a NaN — so this test
    /// builds its keys the way the pipeline does, off the column.
    #[test]
    fn nan_sort_key_ranks_as_a_missing_key() {
        use super::super::convert::extract_sort_keys;
        use arrow_array::Float64Array;

        let gsds = [gsd(2), gsd(6)];
        let cfg = AssignConfig::default();

        let col = Float64Array::from(vec![f64::NAN, 1.0]);
        let keys = extract_sort_keys(&col);

        // Two points close enough to contest one coarse cell; the NaN row is
        // the incumbent (lower index), the real key arrives as challenger.
        let mut nan_row = point(0, 10.0, 10.0);
        nan_row.sort_key = keys[0];
        let mut valued = point(1, 10.0001, 10.0001);
        valued.sort_key = keys[1];

        let out = assign_levels(&table(&[nan_row, valued]), &gsds, &cfg);
        assert_eq!(
            out.min_levels[1], 0,
            "the row with a real sort key must win the cell"
        );
        assert_eq!(
            out.min_levels[0], 1,
            "the NaN row ranks as keyless and loses the cell"
        );
    }

    /// #428, the local invariant: the extractors are not the only way a key
    /// reaches the comparator. `assign_levels` is public, and `--class-rank`
    /// feeds `sort_key` straight from a caller-supplied rank table, so
    /// `Priority::new` itself files a non-finite key under "missing". Without
    /// that, a NaN incumbent keeps every cell it holds (`beats` is false in
    /// both directions), inverting the documented "larger key wins" rule.
    #[test]
    fn non_finite_sort_key_set_directly_loses_every_contest() {
        let gsds = [gsd(2), gsd(6)];
        let cfg = AssignConfig::default();

        for (label, bad) in [
            ("NaN", f64::NAN),
            ("+inf", f64::INFINITY),
            ("-inf", f64::NEG_INFINITY),
        ] {
            for dir in [SortDirection::Desc, SortDirection::Asc] {
                let cfg = AssignConfig {
                    sort_direction: dir,
                    ..cfg
                };
                // The unrankable row is the incumbent (lower index): only a
                // comparator that treats it as keyless can dethrone it.
                let mut incumbent = point(0, 10.0, 10.0);
                incumbent.sort_key = Some(bad);
                let mut challenger = point(1, 10.0001, 10.0001);
                challenger.sort_key = Some(1.0);

                let out = assign_levels(&table(&[incumbent, challenger]), &gsds, &cfg);
                assert_eq!(
                    out.min_levels[1], 0,
                    "{label}/{dir:?}: the row with a real key must win the cell"
                );
                assert_eq!(
                    out.min_levels[0], 1,
                    "{label}/{dir:?}: an unrankable key ranks as keyless and loses"
                );
            }
        }
    }

    /// The same invariant reached the way `--class-rank` reaches it: a rank
    /// table carrying a NaN (the CLI and the Python binding both reject one
    /// now, but the core API cannot be stopped from building it) must not let
    /// the NaN-ranked class win contests it should lose.
    #[test]
    fn nan_class_rank_loses_every_contest() {
        use super::super::convert::{extract_class_ranks, ClassRanking};
        use arrow_array::StringArray;

        let ranking = ClassRanking {
            column: "cls".to_string(),
            ranks: vec![("bad".to_string(), f64::NAN), ("good".to_string(), 1.0)],
            unknown_rank: -1.0,
        };
        let col = StringArray::from(vec!["bad", "good"]);
        let ranks = extract_class_ranks(&col, &ranking).unwrap();
        assert_eq!(
            ranks[0].map(f64::is_nan),
            Some(true),
            "the NaN gets through"
        );

        let mut nan_ranked = point(0, 10.0, 10.0);
        nan_ranked.sort_key = ranks[0];
        let mut ranked = point(1, 10.0001, 10.0001);
        ranked.sort_key = ranks[1];

        let gsds = [gsd(2), gsd(6)];
        let out = assign_levels(
            &table(&[nan_ranked, ranked]),
            &gsds,
            &AssignConfig::default(),
        );
        assert_eq!(
            out.min_levels[1], 0,
            "the really-ranked class wins the cell"
        );
        assert_eq!(
            out.min_levels[0], 1,
            "the NaN-ranked class ranks as unranked and loses it"
        );
    }

    fn poly(index: usize, xmin: f64, ymin: f64, xmax: f64, ymax: f64) -> AssignFeature {
        AssignFeature {
            index,
            bbox: [xmin, ymin, xmax, ymax],
            kind: FeatureKind::Polygon,
            sort_key: None,
            entry_level: None,
        }
    }

    /// [`poly`] from a lon/lat box.
    fn poly_deg(index: usize, x0: f64, y0: f64, x1: f64, y1: f64) -> AssignFeature {
        use super::super::level::Crs;
        let [x0, y0, x1, y1] = Crs::Epsg4326.bbox_to_mercator([x0, y0, x1, y1]);
        poly(index, x0, y0, x1, y1)
    }

    // ---- the pass-1 feature table (#543 item 2) -----------------------------

    /// #543 item 2: the table's per-row **layout** cost — column lengths times
    /// element widths ([`FeatureTable::heap_bytes`]) and the constants derived
    /// from the widths. What a real fill *allocates* is pinned separately, off
    /// column capacities, by `convert`'s
    /// `pass1_bytes_per_row_matches_the_feature_table`.
    ///
    /// This is the number `convert::PASS1_BYTES_PER_ROW` preflights against and
    /// that the preflight message prints for coarse jobs (see
    /// <https://geoparquet-io.github.io/tylertoo/reference/tuning/#memory>), so
    /// it is pinned here as well as there. The pre-#543 array-of-structs table
    /// was `size_of::<AssignFeature>()` = 64 B/row.
    #[test]
    fn feature_table_costs_the_documented_bytes_per_row() {
        const N: usize = 1_000;
        let mut lean = FeatureTable::with_capacity(N);
        let mut rich = FeatureTable::with_capacity(N);
        for i in 0..N {
            let f = poly(i, 0.0, 0.0, 10.0, 10.0);
            lean.push(&f);
            rich.push(&AssignFeature {
                index: i + 1,
                sort_key: Some(i as f64),
                entry_level: Some(2),
                ..f
            });
        }
        assert_eq!(lean.heap_bytes() / N as u64, 25, "no optional column");
        assert_eq!(lean.bytes_per_row(), 25);
        assert_eq!(rich.heap_bytes() / N as u64, 42, "every optional column");
        assert_eq!(rich.bytes_per_row(), FeatureTable::MAX_BYTES_PER_ROW);
        assert_eq!(FeatureTable::BASE_BYTES_PER_ROW, 25);
        assert_eq!(FeatureTable::MAX_BYTES_PER_ROW, 42);
        // Against what the AoS table cost. Kept as an explicit assertion so a
        // future change that quietly reinflates the row shows up here.
        assert_eq!(std::mem::size_of::<AssignFeature>(), 64);
    }

    /// A reservation that cannot be satisfied leaves every column's capacity
    /// where it was and the table fully usable: the streaming engine ignores
    /// the error and falls back to growth, so a half-reserved table would
    /// silently keep the transient the reservation exists to avoid. (Only the
    /// capacity-overflow failure is reachable deterministically; it trips on
    /// the first column, so the rollback of *earlier* columns after a real
    /// out-of-memory on a later one is covered by construction, not here.)
    #[test]
    fn feature_table_failed_reserve_changes_nothing() {
        let mut t = FeatureTable::with_capacity(4);
        t.push(&poly(0, 0.0, 0.0, 1.0, 1.0));
        let before = (t.column_capacities(), t.allocated_bytes());
        assert!(t.try_reserve_exact(usize::MAX).is_err());
        assert_eq!((t.column_capacities(), t.allocated_bytes()), before);
        t.push(&poly(1, 0.0, 0.0, 1.0, 1.0));
        assert_eq!(t.len(), 2);
        assert!(t.try_reserve_exact(100).is_ok());
        assert!(t.column_capacities().iter().all(|&c| c >= 102));
    }

    /// [`FeatureTable::priority`] reads three columns instead of materializing
    /// a whole row, and must yield exactly the `Priority` the row path does —
    /// every component, bit for bit — for present, missing and non-finite
    /// keys, NaN and infinite diagonals, both directions, and a table whose
    /// sort-key column was never allocated.
    #[test]
    fn feature_table_priority_matches_the_row_path() {
        let same = |a: Priority, b: Priority| {
            a.sort_rank.to_bits() == b.sort_rank.to_bits()
                && a.diag_sq.to_bits() == b.diag_sq.to_bits()
                && a.hash == b.hash
                && a.index == b.index
        };
        let keyed: FeatureTable = [
            AssignFeature {
                sort_key: Some(3.5),
                ..poly(7, 0.0, 0.0, 2.0, 1.0)
            },
            AssignFeature {
                sort_key: None,
                ..poly(8, 0.0, 0.0, 2.0, 1.0)
            },
            AssignFeature {
                sort_key: Some(f64::NAN),
                ..poly(9, 0.0, 0.0, 1.0, 1.0)
            },
            AssignFeature {
                sort_key: Some(f64::INFINITY),
                ..poly(10, 0.0, 0.0, 1.0, 1.0)
            },
            AssignFeature {
                sort_key: Some(-0.0),
                ..poly(11, f64::NAN, 0.0, 1.0, 1.0)
            },
            AssignFeature {
                sort_key: Some(1.0),
                ..poly(12, -1e300, 0.0, 1e300, 1.0)
            },
        ]
        .iter()
        .collect();
        let unkeyed: FeatureTable = [poly(1, 0.0, 0.0, 3.0, 4.0), poly(2, 0.0, 0.0, 0.0, 0.0)]
            .iter()
            .collect();
        for t in [&keyed, &unkeyed] {
            for i in 0..t.len() {
                for dir in [SortDirection::Desc, SortDirection::Asc] {
                    assert!(
                        same(t.priority(i, dir), Priority::new(t.row(i), dir)),
                        "row {i} {dir:?}"
                    );
                }
            }
        }
    }

    /// The narrowing must be **lossless for assignment**: every value the
    /// engine reads off a row is exactly what it read off the `AssignFeature`
    /// before, bit for bit — the center and the squared diagonal are the same
    /// two expressions on the same `f64` bbox, just evaluated at scan time.
    #[test]
    fn feature_table_rows_match_the_struct_they_came_from() {
        let feats = [
            poly(0, -1.5, 2.25, 7.75, 9.0),
            point(1, 1e7, -3.75e6),
            AssignFeature {
                sort_key: Some(-0.5),
                entry_level: Some(3),
                ..poly(2, 0.1, 0.2, 0.30000000000000004, 0.4)
            },
        ];
        let t = table(&feats);
        for (pos, f) in feats.iter().enumerate() {
            let row = t.row(pos);
            assert_eq!(row.index, f.index);
            assert_eq!(row.center, f.center(), "center must be bit-identical");
            assert_eq!(row.diag_sq, f.diag_sq(), "diag_sq must be bit-identical");
            assert_eq!(row.kind, f.kind);
            assert_eq!(t.sort_key(pos), f.sort_key);
            assert_eq!(row.entry_level, f.entry_level);
            // And the derived priority — the thing that actually decides a
            // cell — is identical to the one the struct produced.
            for dir in [SortDirection::Desc, SortDirection::Asc] {
                let (a, b) = (Priority::new(row, dir), Priority::new(f.row(), dir));
                assert!(!a.beats(&b) && !b.beats(&a), "priorities must tie exactly");
            }
        }
    }

    /// The `Option` discriminants are gone, replaced by sentinels. #428 already
    /// made `Some(non-finite)` and `None` one state inside `Priority`, so the
    /// table may collapse them too — and it must, in both directions.
    #[test]
    fn non_finite_sort_keys_read_back_as_missing() {
        for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let t = table(&[AssignFeature {
                sort_key: Some(bad),
                ..point(0, 0.0, 0.0)
            }]);
            assert_eq!(t.sort_key(0), None, "Some({bad}) must read back as None");
            assert_eq!(
                Priority::new(t.row(0), SortDirection::Desc).sort_rank,
                MISSING_SORT_RANK
            );
        }
        let t = table(&[point(0, 0.0, 0.0)]);
        assert_eq!(t.sort_key(0), None);
    }

    /// `entry_level` uses `u8::MAX` as its "no ladder" sentinel. A real level
    /// index can never be 255 (the plan is capped at 255 levels, so the finest
    /// is 254), and a caller who sets 255 anyway through the public API gets
    /// 254 — which every consumer already treats identically, since they all
    /// `.min(finest)` it.
    #[test]
    fn entry_level_sentinel_cannot_swallow_a_real_ladder_value() {
        let t = table(&[
            AssignFeature {
                entry_level: Some(254),
                ..point(0, 0.0, 0.0)
            },
            AssignFeature {
                entry_level: Some(255),
                ..point(1, 0.0, 0.0)
            },
            point(2, 0.0, 0.0),
        ]);
        assert_eq!(t.entry_level(0), Some(254));
        assert_eq!(
            t.entry_level(1),
            Some(254),
            "255 clamps, it does not vanish"
        );
        assert_eq!(t.entry_level(2), None);
        // Both laddered rows are exempt from the grid; the third is not.
        let cfg = AssignConfig::default();
        for pos in 0..2 {
            assert!(matches!(
                place_feature(t.row(pos), &cfg, 1.0, Representation::Geometry),
                Placement::Skip
            ));
        }
        assert!(!matches!(
            place_feature(t.row(2), &cfg, 1.0, Representation::Geometry),
            Placement::Skip
        ));
    }

    /// The optional columns are allocated on first use, and the rows already
    /// pushed are backfilled — so a table whose only sort key arrives on the
    /// last row still answers correctly for every earlier row.
    #[test]
    fn optional_columns_materialize_lazily_and_backfill() {
        let mut t = FeatureTable::with_capacity(4);
        for i in 0..4 {
            t.push(&point(i, i as f64, 0.0));
        }
        assert_eq!(t.bytes_per_row(), FeatureTable::BASE_BYTES_PER_ROW);
        t.set_sort_key(3, Some(9.0));
        assert_eq!(t.bytes_per_row(), FeatureTable::BASE_BYTES_PER_ROW + 8);
        assert_eq!(t.sort_key(3), Some(9.0));
        for pos in 0..3 {
            assert_eq!(t.sort_key(pos), None, "row {pos} backfilled as missing");
        }
        t.set_entry_level(0, Some(1));
        assert_eq!(t.bytes_per_row(), FeatureTable::BASE_BYTES_PER_ROW + 9);
        assert_eq!(t.entry_level(0), Some(1));
        assert_eq!(t.entry_level(1), None);
        // Clearing a value does not un-allocate the column, but it does read
        // back as absent.
        t.set_sort_key(3, None);
        assert_eq!(t.sort_key(3), None);
        // A push after the column exists keeps it aligned.
        t.push(&AssignFeature {
            sort_key: Some(2.0),
            ..point(4, 4.0, 0.0)
        });
        assert_eq!(t.len(), 5);
        assert_eq!(t.sort_key(4), Some(2.0));
        assert_eq!(t.entry_level(4), None);
        // A skipped row names every row from then on.
        assert_eq!(t.index(4), 4);
        t.push(&point(6, 6.0, 0.0));
        assert_eq!(t.bytes_per_row(), FeatureTable::MAX_BYTES_PER_ROW);
        assert!(t.indices().eq([0, 1, 2, 3, 4, 6]));
    }

    /// The streaming scan merges chunk-local tables into the pass table,
    /// rebasing each chunk's row indices. Every column must survive that, in
    /// order — including a chunk that has an optional column the pass table
    /// does not yet have, and the reverse.
    #[test]
    fn append_rebased_merges_columns_and_rebases_indices() {
        let mut pass = table(&[point(0, 0.0, 0.0), point(1, 1.0, 0.0)]);
        let chunk = table(&[
            AssignFeature {
                sort_key: Some(5.0),
                entry_level: Some(2),
                ..point(0, 2.0, 0.0)
            },
            point(1, 3.0, 0.0),
        ]);
        let mut whole = pass.clone();
        whole.append_rebased(&chunk, 2);
        assert!(whole.indices().eq(0..4) && whole.index.is_empty());
        pass.append_rebased(&chunk, 10);
        assert_eq!(pass.len(), 4);
        assert!(pass.indices().eq([0, 1, 10, 11]));
        assert_eq!(pass.sort_key(2), Some(5.0));
        assert_eq!(pass.entry_level(2), Some(2));
        for pos in [0usize, 1, 3] {
            assert_eq!(pass.sort_key(pos), None);
            assert_eq!(pass.entry_level(pos), None);
        }
        assert_eq!(pass.center(2), (2.0, 0.0));
        // The reverse: a plain chunk appended onto a table that already has
        // both optional columns keeps them the right length.
        let plain = table(&[point(0, 4.0, 0.0)]);
        pass.append_rebased(&plain, 20);
        assert_eq!(pass.len(), 5);
        assert_eq!(pass.index(4), 20);
        assert_eq!(pass.sort_key(4), None);
        assert_eq!(pass.entry_level(4), None);
        assert_eq!(pass.bytes_per_row(), FeatureTable::MAX_BYTES_PER_ROW);
    }

    // ---- entry-zoom ladder (#364) -------------------------------------------

    /// The motivating failure: nested polygons where the strongest signal
    /// is the *smallest* ring. Without a ladder the visibility gate drops the
    /// tiny strong core at coarse levels and keeps the big weak ring — exactly
    /// backwards for the map.
    #[test]
    fn ladder_admits_a_tiny_feature_the_visibility_gate_would_drop() {
        let gsds = [gsd(2), gsd(4), gsd(6)];
        let cfg = AssignConfig {
            polygon_visibility: 2.0, // the gate that removes the core
            ..Default::default()
        };

        // A metres-wide core at the centre of a degrees-wide weak ring.
        let mut core = poly_deg(0, 0.0, 0.0, 0.00005, 0.00005);
        let ring = poly_deg(1, -2.0, -2.0, 2.0, 2.0);

        // Control: the gate drops the core to the canonical level.
        let control = assign_levels(&table(&[core, ring]), &gsds, &cfg);
        assert_eq!(
            control.min_levels[0], 2,
            "without a ladder the tiny core is gated out of every coarse level"
        );

        // Ladder: the core enters at the coarsest level regardless of size.
        core.entry_level = Some(0);
        let laddered = assign_levels(&table(&[core, ring]), &gsds, &cfg);
        assert_eq!(
            laddered.min_levels[0], 0,
            "an entry level must override the visibility gate"
        );
    }

    /// The ladder is authoritative in both directions. A big weak feature that
    /// would win a coarse cell is held back to its entry level — that is the
    /// half that stops the weak outer rings covering the map zoomed out.
    #[test]
    fn ladder_holds_back_a_large_feature_that_would_otherwise_win_early() {
        let gsds = [gsd(2), gsd(4), gsd(6)];
        let cfg = AssignConfig::default();

        let mut ring = poly_deg(0, -2.0, -2.0, 2.0, 2.0);
        let control = assign_levels(&table(&[ring]), &gsds, &cfg);
        assert_eq!(control.min_levels[0], 0, "large: wins level 0");

        // Deliberately an INTERMEDIATE level, not the finest: on a 3-level
        // plan `Some(2)` is indistinguishable from "the ladder did nothing and
        // the feature fell through to canonical", so the test would pass with
        // the entry level never applied.
        ring.entry_level = Some(1);
        let laddered = assign_levels(&table(&[ring]), &gsds, &cfg);
        assert_eq!(
            laddered.min_levels[0], 1,
            "an entry level must also delay a feature the grid would admit"
        );
    }

    /// A laddered feature must not occupy a grid cell: it is exempt from the
    /// contest, so it cannot suppress a feature that has to win one.
    #[test]
    fn ladder_features_do_not_consume_cells_from_competitors() {
        let gsds = [gsd(2), gsd(6)];
        let cfg = AssignConfig::default();

        // Two points close enough to share a coarse cell. `a` outranks `b`.
        let mut a = point(0, 10.0, 10.0);
        a.sort_key = Some(100.0);
        let mut b = point(1, 10.0001, 10.0001);
        b.sort_key = Some(1.0);

        // Control: they contest one cell and `b` loses the coarse level.
        let control = assign_levels(&table(&[a, b]), &gsds, &cfg);
        assert_eq!(control.min_levels[0], 0);
        assert_eq!(control.min_levels[1], 1, "b loses the cell");

        // With `a` on the ladder it leaves the grid, so `b` wins the cell it
        // was previously denied — and `a` still appears, by its entry level.
        a.entry_level = Some(0);
        let laddered = assign_levels(&table(&[a, b]), &gsds, &cfg);
        assert_eq!(laddered.min_levels[0], 0, "a: by ladder");
        assert_eq!(
            laddered.min_levels[1], 0,
            "b should now win the cell a vacated"
        );
    }

    /// A partially populated ladder column must not hide the rows it does not
    /// cover: features without an entry level take the ordinary path.
    #[test]
    fn features_without_an_entry_level_keep_the_ordinary_behaviour() {
        let gsds = [gsd(2), gsd(4), gsd(6)];
        let cfg = AssignConfig::default();

        let big = poly_deg(0, -2.0, -2.0, 2.0, 2.0);
        let mut laddered = poly_deg(1, 40.0, 40.0, 44.0, 44.0);
        // Intermediate, so the assertion distinguishes "pinned here" from
        // "dropped out of the grid and fell through to the finest level".
        laddered.entry_level = Some(1);

        let out = assign_levels(&table(&[big, laddered]), &gsds, &cfg);
        assert_eq!(
            out.min_levels[0], 0,
            "the unlabelled feature is unaffected by another feature's ladder"
        );
        assert_eq!(out.min_levels[1], 1);
    }

    /// An entry level past the finest level clamps rather than producing a
    /// level index that does not exist.
    #[test]
    fn entry_level_beyond_the_finest_clamps() {
        let gsds = [gsd(2), gsd(4)];
        let cfg = AssignConfig::default();
        // Two features, so the assertion distinguishes "clamped to the finest
        // level" from "exempted from the grid and left at the finest level by
        // default" — the sibling's entry level is only honoured if the value
        // is actually read.
        let mut far = point(0, 5.0, 5.0);
        far.entry_level = Some(200);
        let mut near = point(1, 6.0, 6.0);
        near.entry_level = Some(0);
        let both = assign_levels(&table(&[far, near]), &gsds, &cfg);
        assert_eq!(
            both.min_levels[1], 0,
            "an in-range entry level is honoured, so the value is read"
        );
        assert_eq!(both.min_levels[0], 1, "200 clamps to the finest");

        let mut p = point(0, 5.0, 5.0);
        p.entry_level = Some(200);
        let out = assign_levels(&table(&[p]), &gsds, &cfg);
        assert_eq!(out.min_levels[0], 1, "clamped to the finest level");
    }

    // ---- empty input --------------------------------------------------------

    #[test]
    fn empty_input_yields_empty_assignments() {
        let out = assign_levels(&table(&[]), &[gsd(4), gsd(6)], &AssignConfig::default());
        assert!(out.min_levels.is_empty());
        assert_eq!(out.num_levels, 2);
        assert!(out.drawn_at_level(0).is_empty());
        assert!(out.entering_at_level(1).is_empty());
    }

    // ---- single-cell winner determinism -------------------------------------

    #[test]
    fn single_cell_one_winner_larger_polygon() {
        // Two polygons in the same coarse cell; the larger one wins level 0,
        // the smaller falls through to the finest level.
        let big = poly(0, 0.0, 0.0, 100_000.0, 100_000.0);
        let small = poly(1, 1000.0, 1000.0, 2000.0, 2000.0);
        let gsds = [gsd(2), gsd(6)];
        let out = assign_levels(&table(&[big, small]), &gsds, &AssignConfig::default());
        assert_eq!(out.min_levels[0], 0, "big polygon wins coarse");
        // small is gated out at level 0 anyway, but assert it is not at level 0.
        assert!(out.min_levels[1] > 0);
    }

    #[test]
    fn winner_is_deterministic_across_runs() {
        // Same-size, no sort key: winner decided by stable hash + index only,
        // so it must be identical every run regardless of input order.
        let a = poly(7, 0.0, 0.0, 50_000.0, 50_000.0);
        let b = poly(42, 100.0, 100.0, 50_100.0, 50_100.0);
        let gsds = [gsd(2), gsd(8)];
        let cfg = thinning_cfg();
        let out1 = assign_levels(&table(&[a, b]), &gsds, &cfg);
        let out2 = assign_levels(&table(&[b, a]), &gsds, &cfg);
        // Find level-0 winner index in each ordering; must match.
        let w1: Vec<usize> = (out1.drawn_at_level(0).iter().map(|&p| [7, 42][p])).collect();
        let w2: Vec<usize> = (out2.drawn_at_level(0).iter().map(|&p| [42, 7][p])).collect();
        assert_eq!(w1, w2, "winner must not depend on input order");
        assert_eq!(w1.len(), 1, "exactly one winner in the shared cell");
    }

    /// `SplitMix64` — a self-contained deterministic generator for the oracle
    /// fixture (no RNG crate, so the fixture is reproducible from this file
    /// alone on any commit).
    fn splitmix64(state: &mut u64) -> u64 {
        *state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = *state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// Uniform in `[0, 1)` from the top 53 bits.
    fn unit(state: &mut u64) -> f64 {
        (splitmix64(state) >> 11) as f64 / (1u64 << 53) as f64
    }

    /// Features in [`oracle_fixture`]: above [`WINNER_CHUNK_FEATURES`] (so a
    /// multi-thread pool takes the sharded winner build) and large enough that
    /// the fine coarse levels' winner lists and the density budget's candidate
    /// sets cross [`PAR_SORT_MIN_LEN`] (so the parallel sorts run too).
    const ORACLE_FEATURES: usize = 150_000;

    /// Distance back to an exact twin's original: more than one
    /// [`WINNER_CHUNK_FEATURES`] chunk.
    const TWIN_LAG: usize = 33_331;

    /// The seeded, adversarial fixture behind the main-oracle digests.
    ///
    /// ~70% of the features are spread uniformly over a 2000 km square
    /// (EPSG:3857 meters) — at the fine coarse levels nearly every one owns a
    /// cell, which is what makes the winner lists long — and ~30% are packed
    /// into 97 dense clusters, so the coarse levels see heavy contention and
    /// cell membership straddles chunk/block boundaries. On top of that:
    /// - sort keys cycle through missing, a small set of tied finite values,
    ///   NaN, ±inf and ±0.0;
    /// - every 101st feature reuses its predecessor's `index` (distinct
    ///   geometry), and every 211th is an EXACT twin of its predecessor (same
    ///   index, bbox, kind and key — priority-identical) of the feature
    ///   `TWIN_LAG` positions back, i.e. in a different winner-build chunk, so
    ///   the "earlier position keeps the cell" rule is exercised across the
    ///   sharded reduce;
    /// - every 53rd feature carries a ladder entry level (some beyond the
    ///   finest level, which clamps);
    /// - every 997th is a finite-coordinate bbox of extent 2e300 (a `DBL_MAX`-
    ///   style nodata sentinel), whose squared diagonal overflows to +inf.
    fn oracle_fixture() -> Vec<AssignFeature> {
        let mut rng = 0x5EED_0534_u64;
        let mut feats: Vec<AssignFeature> = Vec::with_capacity(ORACLE_FEATURES);
        for i in 0..ORACLE_FEATURES {
            if i % 211 == 0 && i > 0 {
                // Far enough back to sit in another winner-build chunk, so
                // the twins' contest crosses a chunk boundary.
                let twin = feats[i.checked_sub(TWIN_LAG).unwrap_or(i - 1)];
                feats.push(twin);
                continue;
            }
            let (x, y) = if splitmix64(&mut rng) % 10 < 3 {
                let c = (i % 97) as f64;
                (
                    c * 20_000.0 + unit(&mut rng) * 3_000.0,
                    c * 15_000.0 + unit(&mut rng) * 3_000.0,
                )
            } else {
                (unit(&mut rng) * 2.0e6, unit(&mut rng) * 2.0e6)
            };
            let span = 5.0 + unit(&mut rng) * 5_000.0;
            let kind = match splitmix64(&mut rng) % 10 {
                0..=3 => FeatureKind::Point,
                4 => FeatureKind::Line,
                _ => FeatureKind::Polygon,
            };
            let bbox = if i % 997 == 0 {
                [-1.0e300, y, 1.0e300, y + span]
            } else if kind == FeatureKind::Point {
                [x, y, x, y]
            } else {
                [x, y, x + span, y + span * 0.5]
            };
            let sort_key = match i % 9 {
                0 | 1 => None,
                2 => Some(f64::NAN),
                3 => Some(f64::INFINITY),
                4 => Some(f64::NEG_INFINITY),
                5 => Some(0.0),
                6 => Some(-0.0),
                _ => Some((splitmix64(&mut rng) % 5) as f64),
            };
            let entry_level = if i % 53 == 0 {
                Some((i / 53 % 9) as u8)
            } else {
                None
            };
            let index = if i % 101 == 0 && i > 0 { i - 1 } else { i };
            feats.push(AssignFeature {
                index,
                bbox,
                kind,
                sort_key,
                entry_level,
            });
        }
        feats
    }

    /// FNV-1a 64 over a `min_level` sequence (length-prefixed).
    fn min_level_digest(min_levels: &[u8]) -> u64 {
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        let mut eat = |b: u8| {
            h ^= u64::from(b);
            h = h.wrapping_mul(0x0000_0100_0000_01B3);
        };
        for b in (min_levels.len() as u64).to_le_bytes() {
            eat(b);
        }
        for &level in min_levels {
            eat(level);
        }
        h
    }

    /// The oracle levels: z2..z12 (the finest is canonical, so five coarse
    /// levels run the winner pass), EPSG:3857.
    fn oracle_gsds() -> Vec<f64> {
        [2u32, 4, 6, 8, 10, 12].iter().map(|&z| gsd(z)).collect()
    }

    /// Golden digests of [`oracle_fixture`] under the PRE-#534 serial code.
    ///
    /// Produced on `origin/main` @ 044360d (whose `assign.rs` is unchanged
    /// since this branch's merge-base, b506d94..044360d), by pasting
    /// `splitmix64` / `unit` / `oracle_fixture` / `min_level_digest` /
    /// `oracle_gsds` verbatim into that commit's test module and printing
    /// `min_level_digest` of its level assignment and of
    /// `apply_density_budget` on top of it (default configs, EPSG:3857). Being independent of the
    /// #534 code, they are what `oracle_fixture_reproduces_main` holds the
    /// parallel build to. Regenerate the same way if the fixture or the
    /// assignment semantics change on purpose.
    ///
    /// #850 changed the budget's semantics on purpose (super-cells in
    /// Z-order, shares rounded as a running total, coarser survivors counted
    /// against their cell's share), so the budget digest is
    /// this test's own single-thread output from then on; every other pool
    /// size must still reproduce it.
    const ORACLE_CELL_WINNER_DIGEST: u64 = 0xc233_4757_b303_6e6c;
    const ORACLE_BUDGET_DIGEST: u64 = 0x553c_a0b4_32be_07af;

    /// #534, the end-to-end oracle: the whole assignment phase (cell-winner
    /// passes + the density-budget fold) must reproduce the pre-#534 serial
    /// output at every pool size.
    ///
    /// The fixture is sized ABOVE the production cutoffs — so the winner grid
    /// takes several chunks and the parallel sorts ([`PAR_SORT_MIN_LEN`])
    /// really run.
    #[test]
    fn oracle_fixture_reproduces_main() {
        let feats = oracle_fixture();
        let gsds = oracle_gsds();
        let cfg = thinning_cfg();
        // The oracle was taken with the budget on every kind (#745 made
        // points the default) and at the then-default rate and gamma.
        let budget = DensityBudgetConfig {
            kinds: BudgetKinds::ALL,
            drop_rate: 1.65,
            gamma: 1.5,
            ..DensityBudgetConfig::default()
        };

        assert!(feats.len() > 4 * WINNER_CHUNK_FEATURES);
        for threads in [1usize, 2, 7, 16] {
            let pool = rayon::ThreadPoolBuilder::new()
                .num_threads(threads)
                .build()
                .expect("thread pool");
            let (cw, budgeted) = pool.install(|| {
                let features = table(&feats);
                let cw = assign_levels(&features, &gsds, &cfg);
                let b = apply_density_budget(
                    cw.clone(),
                    &features,
                    &gsds,
                    &cfg,
                    &budget,
                    GSD_TILE_BASE,
                );
                (cw, b)
            });
            assert_eq!(
                min_level_digest(&cw.min_levels),
                ORACLE_CELL_WINNER_DIGEST,
                "cell-winner assignment differs from main at {threads} thread(s)"
            );
            assert_eq!(
                min_level_digest(&budgeted.min_levels),
                ORACLE_BUDGET_DIGEST,
                "density-budget assignment differs from main at {threads} thread(s)"
            );
        }
    }

    /// #534 / #428: a NaN bbox diagonal (reachable only through the public
    /// API — the pipeline rejects non-finite coordinates) is filed below every
    /// real diagonal, so `beats` stays a strict total order for the density
    /// budget's unstable sorts.
    #[test]
    fn nan_bbox_diagonal_ranks_below_every_finite_one() {
        let dir = SortDirection::Desc;
        let nan_box = poly(0, 0.0, 0.0, f64::NAN, 10.0);
        let real = poly(1, 0.0, 0.0, 1.0, 1.0);
        let a = Priority::new(nan_box.row(), dir);
        let b = Priority::new(real.row(), dir);
        assert!(b.beats(&a), "a real diagonal must beat an unrankable one");
        assert!(
            !a.beats(&b),
            "an unrankable diagonal must never beat a real one"
        );
    }

    /// A finite-coordinate bbox whose extent overflows `dx * dx` (a `DBL_MAX`-
    /// style nodata sentinel — `scan_feature` lets it through, it only rejects
    /// non-finite coordinates) has a `+inf` squared diagonal. That is already
    /// totally ordered, so it must rank ABOVE every finite diagonal, exactly as
    /// it did before #534 — demoting it would change which feature wins its
    /// cell (and which chain `coalesce` picks as representative).
    #[test]
    fn overflowing_bbox_diagonal_ranks_above_every_finite_one() {
        let dir = SortDirection::Desc;
        let huge = poly(0, -1.0e300, 0.0, 1.0e300, 1.0);
        let big = poly(1, 0.0, 0.0, 1.0e150, 1.0e150);
        let hp = Priority::new(huge.row(), dir);
        assert_eq!(hp.diag_sq, f64::INFINITY, "the fixture must overflow");
        let bp = Priority::new(big.row(), dir);
        assert!(hp.beats(&bp), "+inf diagonal must beat a finite one");
        assert!(!bp.beats(&hp), "a finite diagonal must not beat +inf");

        // End to end: the sentinel wins the shared coarse cell.
        let small = poly(2, -5.0, 0.0, 5.0, 1.0);
        let out = assign_levels(
            &table(&[small, huge]),
            &[gsd(0), gsd(20)],
            &AssignConfig::default(),
        );
        assert_eq!(out.min_levels[1], 0, "the +inf diagonal wins");
        assert_eq!(out.min_levels[0], 1);

        // Totality across NaN, +inf and finite.
        let feats = [poly(3, 0.0, 0.0, f64::NAN, 1.0), big, huge];
        for (i, fi) in feats.iter().enumerate() {
            for (j, fj) in feats.iter().enumerate() {
                if i == j {
                    continue;
                }
                let (pi, pj) = (Priority::new(fi.row(), dir), Priority::new(fj.row(), dir));
                assert_ne!(
                    pi.beats(&pj),
                    pj.beats(&pi),
                    "beats must be total: {i} vs {j} is not decided"
                );
            }
        }
    }

    /// #534: `priority_order` feeds `sort_by`, which requires a consistent
    /// comparator. Two features whose priorities tie in every component (a
    /// duplicated `index` — possible through the public API) must still order
    /// deterministically rather than compare `Greater` in both directions.
    #[test]
    fn priority_order_breaks_exact_ties_deterministically() {
        let twins = [poly(5, 0.0, 0.0, 10.0, 10.0), poly(5, 0.0, 0.0, 10.0, 10.0)];
        let dir = SortDirection::Desc;
        assert_eq!(priority_order(&table(&twins), dir, 0, 1), Ordering::Less);
        assert_eq!(priority_order(&table(&twins), dir, 1, 0), Ordering::Greater);
        assert_eq!(priority_order(&table(&twins), dir, 0, 0), Ordering::Equal);
    }

    #[test]
    fn all_features_one_cell_single_winner_at_coarsest() {
        // Many identical-size polygons in one coarse cell → exactly one wins
        // level 0; the rest fall through to the finest level.
        let feats: Vec<AssignFeature> = (0..20)
            .map(|i| poly(i, 0.0, 0.0, 40_000.0, 40_000.0))
            .collect();
        let gsds = [gsd(2), gsd(10)];
        let out = assign_levels(&table(&feats), &gsds, &thinning_cfg());
        let at0 = out.drawn_at_level(0);
        assert_eq!(at0.len(), 1, "one winner at coarsest level");
    }

    #[test]
    fn parallel_grid_merge_is_deterministic_at_scale() {
        // Stress the sharded map-reduce grid build (#264): enough features,
        // spread across many cells with heavy same-cell contention, that rayon
        // splits the work into multiple shards whose partial grids must merge
        // to a single canonical result. The per-level `min_level` vector must
        // be byte-identical across repeated runs (no dependence on shard or
        // hashmap iteration order) and invariant to input order.
        let mut feats: Vec<AssignFeature> = Vec::new();
        // 50 coarse cells (5 km apart in EPSG:3857 meters), 400 polygons each
        // of varying size sharing that cell → 20k features, every cell heavily
        // contended so the winner selection actually exercises the merge.
        let mut idx = 0usize;
        for c in 0..50 {
            let base = c as f64 * 5_000.0;
            for k in 0..400 {
                let span = 200.0 + (k as f64) * 50.0;
                feats.push(poly(idx, base, base, base + span, base + span));
                idx += 1;
            }
        }
        let gsds = [gsd(4), gsd(8), gsd(12), gsd(14)];
        let cfg = AssignConfig::default();

        let baseline = assign_levels(&table(&feats), &gsds, &cfg);
        let want = baseline.min_levels;

        // Repeated runs must be identical (parallel merge determinism).
        for _ in 0..8 {
            let got = assign_levels(&table(&feats), &gsds, &cfg);
            assert_eq!(got.min_levels, want, "assignment unstable across runs");
        }
        // Reversed input order must yield the same per-feature levels.
        let mut rev = feats.clone();
        rev.reverse();
        let mut got = assign_levels(&table(&rev), &gsds, &cfg).min_levels;
        got.reverse();
        assert_eq!(got, want, "assignment must not depend on input order");
    }

    // ---- visibility gating per kind -----------------------------------------

    #[test]
    fn points_always_eligible() {
        // A zero-size point must never be gated out; it wins its own cell at
        // level 0.
        let p = point(0, 0.0, 0.0);
        let gsds = [gsd(2), gsd(6)];
        let out = assign_levels(&table(&[p]), &gsds, &AssignConfig::default());
        assert_eq!(out.min_levels[0], 0);
    }

    #[test]
    fn small_polygon_gated_until_fine_level() {
        // A polygon whose diagonal is smaller than the polygon visibility gate
        // at coarse levels but larger at the finest level. It should only
        // become eligible (and win) at the finest level.
        // Level 0 = gsd(2) ~ 9784 m; gate = 2*gsd (default). Level 2 = gsd(6)
        // ~ 611 m.
        let g6 = gsd(6);
        // diagonal ~ 4.5 * gsd(6) in meters → eligible at level 2 (gate
        // 2*gsd6 ≈ 2*611) but not at coarser levels (level 1 gate 2*gsd4 ≈
        // 4892 > 4.5*gsd6 ≈ 2752).
        let side = 4.5 * g6 / std::f64::consts::SQRT_2; // diag = side*sqrt2 = 4.5*gsd6
        let small = poly(0, 0.0, 0.0, side, side);
        let gsds = [gsd(2), gsd(4), gsd(6)];
        let out = assign_levels(&table(&[small]), &gsds, &AssignConfig::default());
        assert_eq!(out.min_levels[0], 2, "polygon only visible at finest level");
    }

    #[test]
    fn per_kind_visibility_gates_are_independent() {
        // Same-size line vs polygon with explicitly different per-kind gates
        // (line 2, polygon 4 — the pre-#259 polygon default): a geometry
        // sized between the two gates is eligible as a line but not as a
        // polygon at a given level.
        let g4 = gsd(4);
        let side = 3.0 * g4 / std::f64::consts::SQRT_2; // diag = 3*gsd4
        let mut line = poly(0, 0.0, 0.0, side, side);
        line.kind = FeatureKind::Line;
        let polygon = poly(1, 1e7, 1e7, 1e7 + side, 1e7 + side); // far away cell
        let gsds = [gsd(4), gsd(8)];
        let cfg = AssignConfig {
            line_visibility: 2.0,
            polygon_visibility: 4.0,
            ..AssignConfig::default()
        };
        let out = assign_levels(&table(&[line, polygon]), &gsds, &cfg);
        // line: diag 3*gsd4 >= 2*gsd4 → eligible at level 0.
        assert_eq!(out.min_levels[0], 0, "line visible at level 0");
        // polygon: diag 3*gsd4 < 4*gsd4 → gated at level 0, appears finer.
        assert!(out.min_levels[1] > 0, "polygon gated at level 0");
    }

    #[test]
    fn default_visibility_gates() {
        // #259: the default polygon gate is 2.0 — the write-time RDP
        // collapse already imposes an effective ~2×GSD survival bar, so a
        // 4×GSD eligibility gate only starved coarse levels (see
        // corpus/SWEEPS.md Decision 6). #964 set the line gate to 12;
        // points are never gated.
        let cfg = AssignConfig::default();
        assert_eq!(cfg.polygon_visibility, 2.0);
        assert_eq!(cfg.line_visibility, 12.0);
        assert_eq!(cfg.visibility_factor(FeatureKind::Point), 0.0);
    }

    // ---- sort_key priority incl. null-loses ---------------------------------

    #[test]
    fn sort_key_beats_size_and_null_loses() {
        // Two polygons sharing a cell (same center 40000,40000), both large
        // enough to clear the level-0 visibility gate. The smaller one has a
        // sort_key; the larger has none. sort_key present must beat null →
        // smaller wins.
        let big_null = poly(0, 0.0, 0.0, 80_000.0, 80_000.0);
        let mut small_key = poly(1, 10_000.0, 10_000.0, 70_000.0, 70_000.0);
        small_key.sort_key = Some(5.0);
        let gsds = [gsd(2), gsd(8)];
        let out = assign_levels(&table(&[big_null, small_key]), &gsds, &thinning_cfg());
        assert!(
            out.min_levels[0] > 0,
            "null sort_key loses despite larger size"
        );
        assert_eq!(out.min_levels[1], 0, "sort_key holder wins");
    }

    #[test]
    fn sort_key_direction_desc_vs_asc() {
        let a = {
            let mut f = poly(0, 0.0, 0.0, 40_000.0, 40_000.0);
            f.sort_key = Some(1.0);
            f
        };
        let b = {
            let mut f = poly(1, 100.0, 100.0, 40_100.0, 40_100.0);
            f.sort_key = Some(9.0);
            f
        };
        let gsds = [gsd(2), gsd(8)];

        let desc = AssignConfig {
            sort_direction: SortDirection::Desc,
            ..Default::default()
        };
        let out_desc = assign_levels(&table(&[a, b]), &gsds, &desc);
        assert_eq!(out_desc.min_levels[1], 0, "desc: larger key wins");

        let asc = AssignConfig {
            sort_direction: SortDirection::Asc,
            ..Default::default()
        };
        let out_asc = assign_levels(&table(&[a, b]), &gsds, &asc);
        assert_eq!(out_asc.min_levels[0], 0, "asc: smaller key wins");
    }

    // ---- both mode expansions -----------------------------------------------

    #[test]
    fn drawn_and_entering_features_of_a_level() {
        // Construct a known assignment: three features at min_levels 0,1,2.
        let out = Assignment {
            min_levels: vec![0, 1, 2],
            num_levels: 3,
        };
        assert_eq!(out.drawn_at_level(0), vec![0]);
        assert_eq!(out.drawn_at_level(1), vec![0, 1]);
        assert_eq!(out.drawn_at_level(2), vec![0, 1, 2]);
        assert_eq!(out.entering_at_level(0), vec![0]);
        assert_eq!(out.entering_at_level(1), vec![1]);
        assert_eq!(out.entering_at_level(2), vec![2]);
    }

    #[test]
    fn every_feature_is_drawn_at_the_finest_level() {
        // Canonical fidelity (spec §2.3): all features appear at the finest
        // level.
        let feats: Vec<AssignFeature> = (0..15)
            .map(|i| poly(i, 0.0, 0.0, 30_000.0, 30_000.0))
            .collect();
        let gsds = [gsd(2), gsd(4), gsd(6)];
        let out = assign_levels(&table(&feats), &gsds, &AssignConfig::default());
        let finest = out.num_levels - 1;
        assert_eq!(
            out.drawn_at_level(finest).len(),
            feats.len(),
            "all features present at finest level"
        );
    }

    // ---- Q2 density budget --------------------------------------------------

    /// Build an assignment with every feature at `min_level = 0` (cell-winner
    /// keeps all features at every level) so the *budget* alone drives counts.
    fn all_at_level_zero(n: usize, num_levels: u8) -> Assignment {
        Assignment {
            min_levels: vec![0; n],
            num_levels,
        }
    }

    fn budget_cfg(enabled: bool, drop_rate: f64, gamma: f64) -> DensityBudgetConfig {
        DensityBudgetConfig {
            enabled,
            drop_rate,
            gamma,
            // The budget mechanics, on every kind (the default is points only).
            kinds: BudgetKinds::ALL,
            tile_target: 0,
        }
    }

    /// Kept per level in a dense and a sparse tile, 20,000 and 2,000 points,
    /// that the drop rate alone would cut to the 256-feature floor.
    fn dense_and_sparse_kept(
        budget: DensityBudgetConfig,
        (gsd_base, stretch): (f64, f64),
    ) -> (usize, usize) {
        let mut gsds = [6, 12].map(|z| gsd_with_base(z, gsd_base));
        let side = gsd_base * gsds[0];
        gsds[0] *= stretch;
        let feats: Vec<AssignFeature> = (0..22_000)
            .map(|i| {
                let tile = if i < 20_000 { 0.0 } else { side };
                let at = |k: usize| side * (0.5 + k as f64) / 150.0;
                let (x, y) = (tile + at(i % 150), at(i / 150 % 150));
                point(i, x, y)
            })
            .collect();
        let kept = apply_density_budget(
            all_at_level_zero(feats.len(), 2),
            &table(&feats),
            &gsds,
            &AssignConfig::default(),
            &budget,
            gsd_base,
        )
        .drawn_at_level(0);
        let dense = kept.iter().filter(|&&i| i < 20_000).count();
        (dense, kept.len() - dense)
    }

    /// #947: the budget stops at the target in the busiest tile, and every
    /// other tile keeps the same share of its points.
    #[test]
    fn budget_fills_the_busiest_tile_to_its_target() {
        for grid in [
            (GSD_TILE_BASE, 1.0),
            (4.0 * GSD_TILE_BASE, 1.0),
            // A `--gsd` level between zooms exports at the nearest, z6.
            (GSD_TILE_BASE, 1.3),
            (GSD_TILE_BASE, 0.75),
        ] {
            let budget = DensityBudgetConfig {
                drop_rate: 1000.0,
                ..DensityBudgetConfig::default()
            };
            let (dense, sparse) = dense_and_sparse_kept(budget, grid);
            assert!(dense.abs_diff(4000) <= 20, "{grid:?}: {dense}");
            assert!(sparse.abs_diff(400) <= 20, "{grid:?}: {sparse}");

            // A target the busiest tile does not reach drops nothing.
            let all = budget.with_tile_target(usize::MAX);
            assert_eq!(dense_and_sparse_kept(all, grid), (20_000, 2_000));
        }
        // Points past the last tile row fill no tile.
        let polar = |i| {
            let (x, y) = crate::world::lnglat_to_metres(0.0, 89.0 + i as f64 / 1e6);
            point(i, x, y)
        };
        let feats = table(&(0..9_000).map(polar).collect::<Vec<_>>());
        assert_eq!(busiest_tile((0..9_000).into_par_iter(), &feats, 1e6), 1);
    }

    /// #947: points held from a coarser level with a larger share leave the
    /// next level's busiest tile its own share. 10,000 points in one z5 tile
    /// grow to 22,000 at z6, 16,000 of them in one z6 tile.
    #[test]
    fn budget_refills_the_busiest_tile_past_held_points() {
        let gsds = [gsd(5), gsd(6), gsd(12)];
        let side = 1024.0 * gsds[1];
        let spread = |n: usize, x: f64, y: f64| {
            (0..n).map(move |k| {
                let at = |k: usize| side * (0.5 + k as f64) / 150.0;
                (x * side + at(k % 150), y * side + at(k / 150 % 150))
            })
        };
        // The z6 tile that fills up, its z5 neighbours, then four z5 tiles.
        let xy: Vec<(f64, f64)> = spread(16_000, 0.0, 0.0)
            .chain(spread(6_000, 1.0, 0.0))
            .chain((1..5).flat_map(|t| spread(5_000, 2.0 * f64::from(t), 0.0)))
            .collect();
        let feats: Vec<AssignFeature> = xy
            .iter()
            .enumerate()
            .map(|(i, &(x, y))| point(i, x, y))
            .collect();
        let assignment = Assignment {
            min_levels: (0..feats.len())
                .map(|i| u8::from(i < 16_000 && i % 4 != 0))
                .collect(),
            num_levels: 3,
        };
        let out = apply_density_budget(
            assignment,
            &table(&feats),
            &gsds,
            &AssignConfig::default(),
            &DensityBudgetConfig::default().with_drop_rate(1000.0),
            GSD_TILE_BASE,
        );
        let kept = |level: u8, range: std::ops::Range<usize>| {
            out.drawn_at_level(level)
                .iter()
                .filter(|i| range.contains(i))
                .count()
        };
        assert!(kept(0, 0..22_000).abs_diff(4000) <= 20);
        let busiest = kept(1, 0..16_000);
        assert!(busiest.abs_diff(4000) <= 20, "{busiest}");
    }

    /// #947: a gentler rate than the target still decides, no target leaves
    /// the rate alone, and a budget on other kinds has none.
    #[test]
    fn tile_target_only_raises_a_points_budget() {
        let kept = |budget| {
            let (dense, sparse) = dense_and_sparse_kept(budget, (GSD_TILE_BASE, 1.0));
            dense + sparse
        };
        let base = DensityBudgetConfig::default();
        assert_eq!(kept(base.with_drop_rate(2.0)), 11_000);
        let hard = base.with_drop_rate(1000.0);
        assert_eq!(kept(hard.with_tile_target(0)), MIN_DENSITY_LEVEL_FEATURES);
        assert_eq!(
            kept(hard.with_kinds(BudgetKinds::ALL)),
            MIN_DENSITY_LEVEL_FEATURES
        );
    }

    /// #745: a budget limited to points leaves lines and polygons at their
    /// cell-winner level (tippecanoe's `-r` drops only points), budgets the
    /// points as if they were the only features, and is the same budget as
    /// an all-kinds one on a points-only dataset.
    #[test]
    fn budget_kinds_exempt_lines_and_polygons() {
        let num_levels = 6u8;
        let gsds: Vec<f64> = (0..num_levels).map(|z| gsd(z as u32)).collect();
        let points: Vec<AssignFeature> = (0..4096)
            .map(|i| point(i, (i % 64) as f64 * 5000.0, (i / 64) as f64 * 5000.0))
            .collect();
        let mut mixed = points.clone();
        for i in 0..4096 {
            let (x, y) = ((i % 64) as f64 * 5000.0, (i / 64) as f64 * 5000.0);
            mixed.push(poly(4096 + i, x, y, x + 4000.0, y + 4000.0));
        }
        let points_only = DensityBudgetConfig {
            kinds: BudgetKinds::POINTS,
            ..budget_cfg(true, 2.0, 1.0)
        };
        let run = |feats: &[AssignFeature], cfg: &DensityBudgetConfig| {
            apply_density_budget(
                all_at_level_zero(feats.len(), num_levels),
                &table(feats),
                &gsds,
                &AssignConfig::default(),
                cfg,
                GSD_TILE_BASE,
            )
        };
        let out = run(&mixed, &points_only);
        // Every polygon keeps its cell-winner level (0 here).
        assert!(out.min_levels[4096..].iter().all(|&l| l == 0));
        // The points get exactly the budget they would get alone.
        let alone = run(&points, &budget_cfg(true, 2.0, 1.0));
        let mixed_points: Vec<u8> = out.min_levels[..4096].to_vec();
        let alone_points: Vec<u8> = alone.min_levels.clone();
        assert_eq!(mixed_points, alone_points);
        assert!(
            mixed_points.iter().any(|&l| l > 0),
            "the points budget must bind"
        );
        // With no budgeted feature at all, the budget is the identity.
        let polys = &mixed[4096..];
        let none = run(polys, &points_only);
        assert!(none.min_levels.iter().all(|&l| l == 0));
    }

    /// #850: 8 × 8 super-cells are one tile of the level, in either CRS, so
    /// the tile floor and the Z-order runs follow the archive's tiles.
    #[test]
    fn super_cell_blocks_are_the_levels_tiles() {
        let side = |z: u8| gsd(u32::from(z)) * SUPERCELL_GSD_FACTOR;
        let tile = |x: i64, y: i64| tile_of(&morton(8 * x, 8 * y));
        // 90° east is the west edge of z2 tile x = 3, exactly.
        let points = [
            (-99.13, 19.43),
            (174.76, -36.85),
            (2.35, 48.86),
            (90.0, 10.0),
        ];
        for z in [2u8, 4, 9, 13] {
            for (lng, lat) in points {
                let t = crate::tile::lng_lat_to_tile(lng, lat, z);
                let (x, y) = crate::world::lnglat_to_metres(lng, lat);
                let block = tile_of(&super_cell(x, y, side(z)));
                assert_eq!(block, tile(t.x.into(), t.y.into()), "z{z} {lng},{lat}");
            }
        }
        // A cell holds its north edge, as a tile does: y = 0 is the top of
        // the z4 tile row south of the equator, and anything north of it is not.
        let at = |y: f64| tile_of(&super_cell(100.0, y, side(4)));
        assert_eq!((at(0.0), at(1e-3)), (tile(8, 8), tile(8, 7)));
    }

    /// At z29 a level has 2^32 cells a side, past a `u32` Morton half: the
    /// cells of one tile must still sort next to each other, or the tile
    /// floor counts one tile as two runs.
    #[test]
    fn deep_level_cells_keep_their_tiles_together() {
        use crate::tile::WEBMERC_HALF_M as HALF;
        let side = gsd(29) * SUPERCELL_GSD_FACTOR;
        let n = (1u64 << 32) as f64;
        let at = |g: i64| (g as f64 + 0.5) / n * 2.0 * HALF;
        let g = 1i64 << 31;
        let mut keys: Vec<SuperCell> = [(g, g), (g, g + 8), (g + 1, g), (g + 1, g + 8)]
            .iter()
            .map(|&(x, y)| super_cell(at(x) - HALF, HALF - at(y), side))
            .collect();
        keys.sort_unstable();
        let tiles: Vec<u128> = keys.iter().map(tile_of).collect();
        assert_eq!(tiles[0], tiles[1], "{tiles:?}");
        assert_eq!(tiles[2], tiles[3], "{tiles:?}");
        assert_ne!(tiles[1], tiles[2], "{tiles:?}");
    }

    /// #850: at gamma 1 (the tippecanoe preset's) an isolated group keeps
    /// its share of every level, as tippecanoe's one running count keeps
    /// it. 300 groups of 7 points beside a 20,000-point block, drop rate
    /// 2.5: two levels below the finest each group is due 1.12 points.
    /// Shared among each level's newcomers alone, 51 groups were empty
    /// there. Further down the share is under one point, and each group,
    /// alone in its tile, keeps one as tippecanoe keeps a tile's first.
    #[test]
    fn budget_keeps_sparse_groups_at_gamma_one() {
        let mut feats: Vec<AssignFeature> = (0..20_000)
            .map(|i| point(i, (i % 200) as f64 * 10.0, (i / 200) as f64 * 10.0))
            .collect();
        for g in 0..300 {
            for k in 0..7 {
                let (x, y) = ((g % 20) as f64 * 1e5, (g / 20) as f64 * 1e5);
                feats.push(point(feats.len(), 1e6 + x + k as f64 * 50.0, y));
            }
        }
        let gsds: Vec<f64> = (10..15).map(gsd).collect();
        let finest = gsds.len() - 1;
        let out = apply_density_budget(
            all_at_level_zero(feats.len(), gsds.len() as u8),
            &table(&feats),
            &gsds,
            &AssignConfig::default(),
            &budget_cfg(true, 2.5, 1.0),
            GSD_TILE_BASE,
        );
        let empty = |level: usize| {
            out.min_levels[20_000..]
                .chunks(7)
                .filter(|g| g.iter().all(|&l| l as usize > level))
                .count()
        };
        assert_eq!(empty(finest - 2), 0, "a group due 1.12 points is empty");
        // Each group is alone in its tile, which keeps its first feature.
        for level in 0..finest {
            assert_eq!(empty(level), 0, "level {level}");
        }
    }

    #[test]
    fn budget_geometric_decay_shape() {
        // With every feature present at every level (cell-winner non-binding),
        // per-level counts must follow the geometric budget N/rate^(finest-L).
        let n = 16_384usize;
        let num_levels = 6u8;
        let finest = (num_levels - 1) as usize;
        // Coords spread across several super-cells; counts are coord-independent.
        let feats: Vec<AssignFeature> = (0..n)
            .map(|i| {
                let x = (i % 128) as f64 * 5000.0;
                let y = (i / 128) as f64 * 5000.0;
                point(i, x, y)
            })
            .collect();
        let gsds: Vec<f64> = (0..num_levels).map(|z| gsd(z as u32)).collect();
        let base = all_at_level_zero(n, num_levels);

        let out = apply_density_budget(
            base,
            &table(&feats),
            &gsds,
            &AssignConfig::default(),
            &budget_cfg(true, 2.0, 1.0),
            GSD_TILE_BASE,
        );

        let counts: Vec<usize> = (0..num_levels)
            .map(|l| out.drawn_at_level(l).len())
            .collect();
        // Canonical keeps everything.
        assert_eq!(counts[finest], n, "canonical must keep all features");
        // Each finer level ~doubles the coarser one (rate = 2.0), within 6%.
        for w in counts.windows(2) {
            let ratio = w[1] as f64 / w[0] as f64;
            assert!(
                (ratio - 2.0).abs() < 0.12,
                "geometric decay violated: counts={counts:?} ratio={ratio}"
            );
        }
    }

    #[test]
    fn budget_keeps_high_priority_survivors() {
        // 1024 features in a single super-cell; the first 256 carry a high sort
        // key. The level-0 budget keeps 512, and every high-key feature (which
        // out-ranks the keyless ones) must survive the cut.
        let n = 1024usize;
        let high = 256usize;
        let feats: Vec<AssignFeature> = (0..n)
            .map(|i| {
                let mut f = point(i, i as f64 * 100.0, 0.0); // all within one super-cell
                if i < high {
                    f.sort_key = Some(100.0);
                }
                f
            })
            .collect();
        let gsds = [gsd(0), gsd(2)];
        let base = all_at_level_zero(n, 2);

        let out = apply_density_budget(
            base,
            &table(&feats),
            &gsds,
            &AssignConfig::default(),
            &budget_cfg(true, 2.0, 1.5),
            GSD_TILE_BASE,
        );

        // Budget(0) = 1024/2 = 512 < 1024 → binds.
        assert_eq!(out.drawn_at_level(0).len(), 512, "level-0 budget");
        // All high-key features present at the coarsest level.
        let high_at_0 = out.min_levels[..high].iter().filter(|&&l| l == 0).count();
        assert_eq!(
            high_at_0, high,
            "all high-priority features survive the cut"
        );
    }

    #[test]
    fn budget_spatial_fairness_protects_sparse() {
        // Two clusters far apart: A (sparse, 64 features) and B (dense, 576).
        // Under gamma>1 the sparse cluster keeps a larger share than a global
        // rank-ordered cut would give it.
        let a_n = 64usize;
        let b_n = 576usize;
        let n = a_n + b_n;
        let mut feats: Vec<AssignFeature> = Vec::with_capacity(n);
        for i in 0..a_n {
            feats.push(point(i, i as f64 * 1000.0, 0.0)); // near origin
        }
        for j in 0..b_n {
            feats.push(point(a_n + j, 10_000_000.0 + j as f64 * 1000.0, 0.0)); // far cluster
        }
        let gsds = [gsd(0), gsd(2)];
        let base = all_at_level_zero(n, 2);

        let out = apply_density_budget(
            base,
            &table(&feats),
            &gsds,
            &AssignConfig::default(),
            &budget_cfg(true, 2.0, 2.0),
            GSD_TILE_BASE,
        );

        // Budget(0) = 640/2 = 320 → binds.
        let a_kept = out.min_levels[..a_n].iter().filter(|&&l| l == 0).count();

        // A global priority cut (top 320 across everything) keeps far fewer A.
        let mut order: Vec<usize> = (0..n).collect();
        order.sort_by(|&a, &b| priority_order(&table(&feats), SortDirection::Desc, a, b));
        let global_a = order.iter().take(320).filter(|&&i| i < a_n).count();

        assert_eq!(a_kept, a_n, "fairness keeps the entire sparse cluster");
        assert!(
            a_kept > global_a,
            "sparse cluster retains more than a global cut: fair={a_kept} global={global_a}"
        );
    }

    #[test]
    fn budget_canonical_never_dropped() {
        // Whatever the budget does at coarse levels, the finest level keeps every
        // feature (spec §2.3 canonical fidelity).
        let n = 4000usize;
        let num_levels = 5u8;
        let finest = num_levels - 1;
        let feats: Vec<AssignFeature> = (0..n)
            .map(|i| point(i, (i % 64) as f64 * 200.0, (i / 64) as f64 * 200.0))
            .collect();
        let gsds: Vec<f64> = (0..num_levels).map(|z| gsd(z as u32)).collect();
        let base = all_at_level_zero(n, num_levels);
        let out = apply_density_budget(
            base,
            &table(&feats),
            &gsds,
            &AssignConfig::default(),
            &DensityBudgetConfig::default().with_tile_target(0),
            GSD_TILE_BASE,
        );
        assert!(out.drawn_at_level(0).len() < n, "the budget must bind");
        assert_eq!(
            out.drawn_at_level(finest).len(),
            n,
            "canonical level must contain every feature"
        );
    }

    #[test]
    fn default_budget_keeps_n_over_the_drop_rate_per_level_for_points() {
        // Each coarser level keeps `N / 1.75^(finest - L)` points (#964).
        let n = 10_000usize;
        let num_levels = 5u8;
        let feats: Vec<AssignFeature> = (0..n)
            .map(|i| point(i, (i % 100) as f64 * 200.0, (i / 100) as f64 * 200.0))
            .collect();
        let gsds: Vec<f64> = (0..num_levels).map(|z| gsd(z as u32)).collect();
        let out = apply_density_budget(
            all_at_level_zero(n, num_levels),
            &table(&feats),
            &gsds,
            &AssignConfig::default(),
            &DensityBudgetConfig::default().with_tile_target(0),
            GSD_TILE_BASE,
        );
        let counts: Vec<usize> = (0..num_levels)
            .map(|l| out.drawn_at_level(l).len())
            .collect();
        // 10000/1.75^4 = 1066, /1.75^3 = 1866, /1.75^2 = 3265, /1.75 = 5714.
        assert_eq!(counts, vec![1066, 1866, 3265, 5714, n]);
    }

    #[test]
    fn budget_disabled_is_identity() {
        // The off switch reproduces the cell-winner assignment exactly.
        let feats: Vec<AssignFeature> = (0..500)
            .map(|i| point(i, (i % 20) as f64 * 100.0, (i / 20) as f64 * 100.0))
            .collect();
        let gsds = [gsd(2), gsd(4), gsd(6)];
        let cw = assign_levels(&table(&feats), &gsds, &AssignConfig::default());
        let out = apply_density_budget(
            cw.clone(),
            &table(&feats),
            &gsds,
            &AssignConfig::default(),
            &budget_cfg(false, 2.0, 1.5),
            GSD_TILE_BASE,
        );
        assert_eq!(cw, out, "disabled budget must be an identity");
    }

    // ---- #565: Priority is derived, not stored ------------------------------

    /// [`Priority`] is on the hot path of every density-budget sort and used to
    /// be materialized once per feature for the whole phase. It is no longer
    /// stored anywhere dataset-wide, but it is still copied around per
    /// comparison, and the `Option<f64>` → [`MISSING_SORT_RANK`] change that
    /// took it from 40 bytes to 32 is easy to undo by accident (re-adding an
    /// `Option<_>` field, or widening one). Pin the layout so that costs a
    /// failing test and a decision rather than nothing.
    #[test]
    fn priority_stays_four_machine_words() {
        assert_eq!(
            std::mem::size_of::<Priority>(),
            32,
            "Priority changed size: sort_rank/diag_sq/hash/index, no padding, \
             no Option"
        );
    }

    /// #565: [`MISSING_SORT_RANK`] is a sentinel inside the `sort_rank` value
    /// space, so the thing to prove is that **no real key can reach it** and
    /// that it still ranks where `None` ranked.
    ///
    /// The reachable ways to produce a non-present key are all covered: absent,
    /// NaN, `+inf` and `-inf` (`Priority::new` files every non-finite key as
    /// missing, #428), in both sort directions — `Asc` negates, which is the one
    /// operation that could manufacture `-inf` out of a *present* key, and
    /// cannot, because it only ever sees finite input.
    #[test]
    fn missing_sort_key_sentinel_is_unreachable_from_a_real_key() {
        for dir in [SortDirection::Desc, SortDirection::Asc] {
            for missing in [
                None,
                Some(f64::NAN),
                Some(f64::INFINITY),
                Some(f64::NEG_INFINITY),
            ] {
                let mut f = poly(0, 0.0, 0.0, 10.0, 10.0);
                f.sort_key = missing;
                assert_eq!(
                    Priority::new(f.row(), dir).sort_rank,
                    MISSING_SORT_RANK,
                    "{missing:?} must file as missing under {dir:?}"
                );
            }
            // Extremes of the finite range: the values closest to the sentinel.
            for key in [f64::MIN, f64::MAX, f64::MIN_POSITIVE, 0.0, -0.0] {
                let mut present = poly(1, 0.0, 0.0, 10.0, 10.0);
                present.sort_key = Some(key);
                let p = Priority::new(present.row(), dir);
                assert_ne!(
                    p.sort_rank, MISSING_SORT_RANK,
                    "the finite key {key:e} collided with the missing sentinel under {dir:?}"
                );
                assert!(
                    p.sort_rank.is_finite(),
                    "a finite key must stay finite under {dir:?}: {key:e}"
                );

                // And it must out-rank a missing key, in both directions.
                let mut absent = poly(1, 0.0, 0.0, 10.0, 10.0);
                absent.sort_key = None;
                let a = Priority::new(absent.row(), dir);
                assert!(p.beats(&a), "a present key must beat a missing one");
                assert!(!a.beats(&p), "a missing key must not beat a present one");
            }
        }
    }

    /// #565: `-0.0` and `+0.0` sort keys must **tie** on component 1.
    ///
    /// The `Option<f64>` form compared with `!=` / `>`, under which `-0.0 == 0.0`
    /// — so two features whose keys differ only in the sign of zero fell through
    /// to the bbox diagonal, and the diagonal (or the hash) decided which won
    /// their cell. The `f64` sentinel form must keep exactly that. The trap is
    /// that an IEEE *total* order — `f64::total_cmp`, or the bit pattern of an
    /// `f64` reinterpreted as an integer, either of which is a natural thing to
    /// reach for when packing this field smaller — puts `-0.0` strictly below
    /// `+0.0`. That is not a tie-break refinement: it makes the *smaller* bbox
    /// win a cell the larger one used to win, which changes the output.
    ///
    /// Both directions matter, because `Asc` negates: keys of `0.0` and `-0.0`
    /// arrive as `-0.0` and `0.0`, i.e. the pair swaps sides and must still tie.
    #[test]
    fn signed_zero_sort_keys_tie_on_component_one() {
        for dir in [SortDirection::Desc, SortDirection::Asc] {
            let mut pos_zero = poly(0, 0.0, 0.0, 10.0, 10.0);
            pos_zero.sort_key = Some(0.0);
            // A visibly SMALLER diagonal, so a component-1 separation would show
            // up as the small feature winning.
            let mut neg_zero = poly(1, 0.0, 0.0, 1.0, 1.0);
            neg_zero.sort_key = Some(-0.0);

            let p = Priority::new(pos_zero.row(), dir);
            let n = Priority::new(neg_zero.row(), dir);
            assert!(
                p.sort_rank == n.sort_rank,
                "signed zeros must compare equal on component 1 under {dir:?}"
            );
            assert!(
                p.beats(&n),
                "the tie must fall through to the larger diagonal under {dir:?}"
            );
            assert!(!n.beats(&p), "and not the other way under {dir:?}");
        }
    }

    /// The comparator the removed priority table fed, written out verbatim, for
    /// the two equivalence tests below.
    fn table_order(prio: &[Priority], a: usize, b: usize) -> Ordering {
        if a == b {
            Ordering::Equal
        } else if prio[a].beats(&prio[b]) {
            Ordering::Less
        } else if prio[b].beats(&prio[a]) {
            Ordering::Greater
        } else {
            a.cmp(&b)
        }
    }

    /// #565 acceptance, unit scale: deriving each candidate's [`Priority`]
    /// inside the comparator must order **exactly** as the materialized
    /// `Vec<Priority>` table it replaces did.
    ///
    /// This is the crux of the change. `select_budget_survivors` still keeps
    /// each super-cell's top `alloc` members in comparator order, so if the
    /// comparator's total order is unchanged then every survivor set is
    /// unchanged, and with it every feature's `min_level` and the `--save-plan`
    /// bytes. (`oracle_fixture_reproduces_main` checks that consequence
    /// end-to-end against a digest taken from the pre-parallel serial code; this
    /// checks the cause, exhaustively, and localizes a failure to the
    /// comparator.)
    ///
    /// Exhaustive over ordered pairs, both sort directions, on a fixture built
    /// to make every component of `beats` decide *and* tie: present/absent/NaN/
    /// ±inf keys, duplicate keys, `0.0` vs `-0.0` (which `Asc` negation turns
    /// into `-0.0` vs `0.0` — a pair the comparator must keep TIED, since an
    /// IEEE total order would separate them and silently change which feature
    /// wins its cell), zero diagonals, equal diagonals from different extents,
    /// overflowing `+inf` diagonals, NaN diagonals, duplicate indices and an
    /// exact twin.
    #[test]
    fn deriving_priority_per_comparison_orders_as_the_materialized_table_did() {
        let keys = [
            None,
            Some(0.0),
            Some(-0.0),
            Some(1.0),
            Some(1.0),
            Some(-1.0),
            Some(f64::NAN),
            Some(f64::INFINITY),
            Some(f64::NEG_INFINITY),
            Some(f64::MAX),
        ];
        // (xmax, ymax): a zero diagonal, two equal diagonals from different
        // extents, an overflowing one, and a NaN one.
        let extents = [
            (0.0, 0.0),
            (3.0, 4.0),
            (4.0, 3.0),
            (1.0e300, 1.0e300),
            (f64::NAN, 1.0),
        ];
        let mut feats: Vec<AssignFeature> = Vec::new();
        for (ki, &key) in keys.iter().enumerate() {
            for &(dx, dy) in &extents {
                for kind in [FeatureKind::Point, FeatureKind::Line, FeatureKind::Polygon] {
                    feats.push(AssignFeature {
                        // Deliberately NOT unique: a duplicated index is the one
                        // input that can tie every component, which is what the
                        // position fallback exists for.
                        index: ki % 3,
                        bbox: [0.0, 0.0, dx, dy],
                        kind,
                        sort_key: key,
                        entry_level: None,
                    });
                }
            }
        }
        // An exact twin of the first entry, same index and all.
        feats.push(feats[0]);

        for dir in [SortDirection::Desc, SortDirection::Asc] {
            let prio: Vec<Priority> = feats.iter().map(|f| Priority::new(f.row(), dir)).collect();
            let mut decided = 0usize;
            let mut tied_to_position = 0usize;
            for a in 0..feats.len() {
                for b in 0..feats.len() {
                    assert_eq!(
                        priority_order(&table(&feats), dir, a, b),
                        table_order(&prio, a, b),
                        "derived order disagrees with the table at ({a}, {b}) under {dir:?}"
                    );
                    if a != b {
                        if prio[a].beats(&prio[b]) || prio[b].beats(&prio[a]) {
                            decided += 1;
                        } else {
                            tied_to_position += 1;
                        }
                    }
                }
            }
            // The fixture must reach both arms, or the agreement above covers
            // only one of them.
            assert!(
                decided > 0 && tied_to_position > 0,
                "fixture is degenerate under {dir:?}: decided={decided} tied={tied_to_position}"
            );

            // Same permutation out of a full unstable sort, not just pairwise
            // agreement: pdqsort's behaviour depends on the comparator as a
            // whole, not on individual pairs.
            let mut lazy_sorted: Vec<usize> = (0..feats.len()).collect();
            let mut table_sorted = lazy_sorted.clone();
            lazy_sorted.sort_unstable_by(|&a, &b| priority_order(&table(&feats), dir, a, b));
            table_sorted.sort_unstable_by(|&a, &b| table_order(&prio, a, b));
            assert_eq!(
                lazy_sorted, table_sorted,
                "sorted order differs under {dir:?}"
            );
        }
    }

    /// #565 acceptance, phase scale: with the density budget BINDING over many
    /// super-cells, [`select_budget_survivors`] must choose exactly the features
    /// it chose when it was handed a materialized priority table.
    ///
    /// The reference is computed independently of the production path: a
    /// `BTreeMap` grouping (not the sort-based partition), a serial per-cell
    /// sort (not the parallel per-run one), and the table comparator (not the
    /// derived one). Only the allocation is shared, which #565 does not touch.
    ///
    /// The per-cell sorts in the production path go through `runs.par_iter_mut`,
    /// which is unconditional, so at this size they really do run in parallel in
    /// the default pool. The super-cell *grouping* sort stays sequential here
    /// (it is below [`PAR_SORT_MIN_LEN`]) — deliberately, because the fixture
    /// needed to clear that would triple the test's debug-build wall time to
    /// cover a sort whose comparator #565 does not touch, and which
    /// `oracle_fixture_reproduces_main` already exercises above the cutoff.
    ///
    /// The `assert_ne!` is load-bearing: if the fixture stops making the budget
    /// bind, `apply_density_budget` returns its input untouched, the rewritten
    /// code never runs, and the rest of the test would pass vacuously.
    #[test]
    fn a_binding_density_budget_keeps_the_table_order_survivors() {
        let mut state: u64 = 0x9E37_79B9_7F4A_7C15;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        // ~400 hot spots on a coarse lattice with a sub-super-cell jitter, so
        // super-cell populations are very uneven and `water_level` both caps and
        // fractionally allocates.
        let feats: Vec<AssignFeature> = (0..40_000)
            .map(|i| {
                let spot = next() % 400;
                let cx = (spot % 20) as f64 * 40_000.0 + (next() % 9_000) as f64;
                let cy = (spot / 20) as f64 * 40_000.0 + (next() % 9_000) as f64;
                let kind = match next() % 10 {
                    0..=4 => FeatureKind::Point,
                    5..=7 => FeatureKind::Line,
                    _ => FeatureKind::Polygon,
                };
                // Points get a zero diagonal, so component 2 ties constantly and
                // the hash is what actually ranks them.
                let size = if kind == FeatureKind::Point {
                    0.0
                } else {
                    10.0_f64.powf(1.0 + (next() % 4000) as f64 / 1000.0)
                };
                let sort_key = match next() % 4 {
                    0 => None,
                    _ => Some((next() % 512) as f64),
                };
                AssignFeature {
                    index: i,
                    bbox: [cx, cy, cx + size, cy + size],
                    kind,
                    sort_key,
                    entry_level: None,
                }
            })
            .collect();
        let gsds: Vec<f64> = (3u32..=12).map(gsd).collect();
        let config = AssignConfig::default();
        let cw = assign_levels(&table(&feats), &gsds, &config);
        let out = apply_density_budget(
            cw.clone(),
            &table(&feats),
            &gsds,
            &config,
            &DensityBudgetConfig::default(),
            GSD_TILE_BASE,
        );
        assert_ne!(
            cw, out,
            "fixture no longer exercises a binding density budget"
        );

        // Replay the level with the most candidates (the second-finest, which
        // every feature the cell-winner pass admits anywhere reaches) both ways.
        let level = gsds.len() - 2;
        let cands: Vec<usize> = (0..feats.len())
            .filter(|&i| (cw.min_levels[i] as usize) <= level)
            .collect();
        assert!(
            cands.len() > 20_000,
            "the replay must be big enough to be a real test ({})",
            cands.len()
        );
        let available = cands.len() / 3;
        let gamma = DensityBudgetConfig::default().gamma;
        let derived = select_budget_survivors(
            cands.par_iter().copied(),
            rayon::iter::empty(),
            (available, 0.0),
            &table(&feats),
            config.sort_direction,
            gsds[level],
            gamma,
        );

        let prio: Vec<Priority> = feats
            .iter()
            .map(|f| Priority::new(f.row(), config.sort_direction))
            .collect();
        let super_size = gsds[level] * SUPERCELL_GSD_FACTOR;
        let mut cells: std::collections::BTreeMap<SuperCell, Vec<usize>> =
            std::collections::BTreeMap::new();
        for &i in &cands {
            let (cx, cy) = feats[i].center();
            cells
                .entry(super_cell(cx, cy, super_size))
                .or_default()
                .push(i);
        }
        assert!(cells.len() > 1, "the replay must span several super-cells");
        let pops: Vec<usize> = cells.values().map(Vec::len).collect();
        let keys: Vec<SuperCell> = cells.keys().copied().collect();
        let allocs = newcomer_allocs(&keys, &pops, &[], (available, 0.0), 1.0 / gamma.max(1.0));
        let mut expected: Vec<usize> = Vec::new();
        for ((_, members), alloc) in cells.iter_mut().zip(allocs) {
            members.sort_unstable_by(|&a, &b| table_order(&prio, a, b));
            expected.extend(members.iter().take(alloc.min(members.len())).copied());
        }
        // Only the set is defined: each run is partitioned, not sorted.
        let (mut derived, mut expected) = (derived, expected);
        derived.sort_unstable();
        expected.sort_unstable();
        assert_eq!(
            derived, expected,
            "the derived-priority survivors differ from the table-order ones"
        );
    }

    /// The keys of grid cells `(x, y)` with side `side` meters, sorted.
    fn cell_keys(cells: &[(i64, i64)], side: f64) -> Vec<SuperCell> {
        let mut keys: Vec<SuperCell> = cells
            .iter()
            .map(|&(x, y)| {
                let (cx, cy) = ((x as f64 + 0.5) * side, (y as f64 + 0.5) * side);
                super_cell(cx, cy, side)
            })
            .collect();
        keys.sort_unstable();
        keys
    }

    /// #850: cells too small for a whole unit of their share still get one
    /// at the share's rate, spread along the Z-order. Before, the leftover
    /// went to the first cells of the tie, and every sparse cell past them
    /// emptied.
    #[test]
    fn small_shares_are_spread_along_the_cells() {
        // One tile of 64 one-feature cells, and a 4,000-feature cell in a
        // tile of its own: each small cell's share is 1000 / 4064 ≈ 0.25.
        let side = gsd(10) * SUPERCELL_GSD_FACTOR;
        let mut grid: Vec<(i64, i64)> = (0..64).map(|i| (i % 8, i / 8)).collect();
        grid.push((800, 800));
        let keys = cell_keys(&grid, side);
        let big = cell_keys(&[(800, 800)], side)[0];
        let pops: Vec<usize> = keys
            .iter()
            .map(|k| if *k == big { 4000 } else { 1 })
            .collect();
        let allocs = newcomer_allocs(&keys, &pops, &[], (1000, 0.0), 1.0);
        assert_eq!(allocs.iter().sum::<usize>(), 1000);
        let kept: Vec<usize> = (0..keys.len())
            .filter(|&i| pops[i] == 1 && allocs[i] > 0)
            .collect();
        assert_eq!(kept.len(), 16, "{allocs:?}");
        let worst = kept.windows(2).map(|w| w[1] - w[0]).max().unwrap();
        assert!(worst <= 5, "worst gap {worst}: {kept:?}");
    }

    /// #850: cells whose earlier survivors pass their share keep them, and
    /// the rest goes to the others, in one pass. Settling them a round at a
    /// time was quadratic in this shape: many held one-feature cells and a
    /// newcomer, with no room left.
    #[test]
    fn held_cells_over_their_share_settle_at_once() {
        let n = 200_000i64;
        let held = cell_keys(&(0..n).map(|i| (i, 0)).collect::<Vec<_>>(), 100.0);
        let last = cell_keys(&[(n - 1, 0)], 100.0);
        // No room, and the newcomer's tile holds a feature: no floor either.
        assert_eq!(newcomer_allocs(&last, &[1], &held, (0, 0.0), 1.0), vec![0]);
        // Half the cells hold 3 of the 2.5 the budget would give each: they
        // keep 3, and the others share what is left, 2 each.
        let lo: Vec<usize> = (0..10).map(|i| if i % 2 == 0 { 3 } else { 0 }).collect();
        let q = water_level(&lo, &[4; 10], 25, 1.0);
        let want: Vec<f64> = (0..10)
            .map(|i| if i % 2 == 0 { 3.0 } else { 2.0 })
            .collect();
        assert!(
            q.iter().zip(&want).all(|(a, b)| (a - b).abs() < 1e-9),
            "{q:?}"
        );
    }

    // ---- antimeridian-crossing bboxes (issue #188 behavior pins) -------------
    //
    // The convert pipeline stores geometries verbatim and computes bboxes with
    // `geo::bounding_rect` (plain min/max), so a feature straddling ±180° gets
    // an *inflated* bbox spanning nearly the whole world (lng_min ≈ -179.9,
    // lng_max ≈ +179.9) rather than a wrapped one (lng_min > lng_max never
    // arises). These tests PIN the downstream consequences for level
    // assignment — they document current behavior, not desired behavior. See
    // `context/ANTIMERIDIAN.md`.

    #[test]
    fn antimeridian_inflated_bbox_assigned_to_coarsest_level() {
        // A polygon whose true extent is 0.1° × 0.1° straddling the
        // antimeridian. Our bbox math hands assignment the inflated bbox
        // [-179.95, -0.05, 179.95, 0.05] (diag ≈ 359.9°), so the polygon
        // clears every visibility gate and wins the coarsest level.
        let inflated = poly_deg(0, -179.95, -0.05, 179.95, 0.05);
        // The same feature's *true* extent, expressed unwrapped past 180°
        // (diag ≈ 0.14°): gated out of level 0 (gate = 2·gsd(2) ≈ 0.18°),
        // eligible only at the finest level.
        let true_extent = poly_deg(1, 179.95, -0.05, 180.05, 0.05);
        let gsds = [gsd(2), gsd(6)];
        let out = assign_levels(
            &table(&[inflated, true_extent]),
            &gsds,
            &AssignConfig::default(),
        );
        assert_eq!(
            out.min_levels[0], 0,
            "PIN: inflated antimeridian bbox promotes a 0.2°-wide feature \
             to the coarsest level"
        );
        assert_eq!(
            out.min_levels[1], 1,
            "the same feature at its true extent is visibility-gated to the \
             finest level"
        );
    }

    #[test]
    fn antimeridian_center_lands_on_prime_meridian_and_displaces_neighbor() {
        // The bbox center of the inflated bbox is lng ≈ 0 — the wrong
        // hemisphere. The feature therefore competes in a grid cell at the
        // prime meridian, and its huge bbox diagonal out-ranks any genuine
        // local feature sharing that cell.
        let antimeridian = poly_deg(0, -179.9, -0.1, 179.9, 0.1); // center (0, 0)
        let local = poly_deg(1, -0.5, -0.5, 0.5, 0.5); // genuinely at (0, 0)
        let gsds = [gsd(2), gsd(6)];
        let out = assign_levels(&table(&[antimeridian, local]), &gsds, &thinning_cfg());
        assert_eq!(
            out.min_levels[0], 0,
            "PIN: antimeridian feature wins the prime-meridian cell"
        );
        assert_eq!(
            out.min_levels[1], 1,
            "PIN: genuine prime-meridian feature is displaced to the finest \
             level by the antimeridian feature's inflated priority"
        );
    }

    // ---- zoom-band point representation (#317) ------------------------------

    #[test]
    fn banded_point_levels_bypass_polygon_visibility_gate() {
        // A polygon far below the coarse level's visibility gate: normally
        // stuck at the finest level, but eligible at a point-band level
        // (where it is rendered as a dot).
        let small = poly_deg(0, 0.0, 0.0, 0.001, 0.001);
        let gsds = [gsd(2), gsd(12)];
        let cfg = AssignConfig::default();

        let plain = assign_levels(&table(&[small]), &gsds, &cfg);
        assert_eq!(
            plain.min_levels[0], 1,
            "precondition: gated out of the coarse level without a band"
        );

        let banded = assign_levels_banded(
            &table(&[small]),
            &gsds,
            &cfg,
            &[Representation::Point, Representation::Geometry],
        );
        assert_eq!(
            banded.min_levels[0], 0,
            "point-band level must admit the sub-gate polygon"
        );
    }

    #[test]
    fn banded_empty_flags_match_plain_assign() {
        let feats = [
            poly_deg(0, 0.0, 0.0, 5.0, 5.0),
            poly_deg(1, 10.0, 10.0, 10.001, 10.001),
        ];
        let gsds = [gsd(2), gsd(6), gsd(12)];
        let cfg = AssignConfig::default();
        assert_eq!(
            assign_levels(&table(&feats), &gsds, &cfg),
            assign_levels_banded(&table(&feats), &gsds, &cfg, &[])
        );
        assert_eq!(
            assign_levels(&table(&feats), &gsds, &cfg),
            assign_levels_banded(&table(&feats), &gsds, &cfg, &[Representation::Geometry; 3])
        );
    }

    #[test]
    fn banded_point_levels_thin_polygons_on_point_grid() {
        // Two small polygons in the same point-thinning cell at the coarse
        // level: with the band, only ONE wins the cell (the other stays
        // finer) — proof the point grid (point_thinning factor) applies
        // rather than every polygon passing the bypassed gate.
        let a = poly_deg(0, 0.0, 0.0, 0.002, 0.002);
        let b = poly_deg(1, 0.003, 0.003, 0.004, 0.004);
        let gsds = [gsd(2), gsd(12)];
        let cfg = AssignConfig::default();
        let out = assign_levels_banded(
            &table(&[a, b]),
            &gsds,
            &cfg,
            &[Representation::Point, Representation::Geometry],
        );
        let coarse = out.drawn_at_level(0).len();
        assert_eq!(
            coarse, 1,
            "one winner per point-grid cell at the band level"
        );
        // The larger polygon (bigger diag) wins the cell.
        assert_eq!(out.min_levels[0], 0);
        assert_eq!(out.min_levels[1], 1);
    }

    #[test]
    fn banded_square_levels_bypass_gate_on_polygon_grid() {
        // Two sub-gate polygons ~0.15 deg apart: different polygon-thinning
        // cells (1×gsd(2) ≈ 0.088 deg) but the SAME point-thinning cell
        // (4×gsd(2) ≈ 0.35 deg). A square band must admit BOTH — gate
        // bypassed, but thinning on the polygon grid, not the point grid.
        let a = poly_deg(0, 0.0, 0.0, 0.001, 0.001);
        let b = poly_deg(1, 0.15, 0.0, 0.151, 0.001);
        let gsds = [gsd(2), gsd(12)];
        let cfg = AssignConfig::default();

        let plain = assign_levels(&table(&[a, b]), &gsds, &cfg);
        assert!(
            plain.min_levels.iter().all(|&l| l == 1),
            "precondition: both gated out of the coarse level without a band"
        );

        let square_band = assign_levels_banded(
            &table(&[a, b]),
            &gsds,
            &cfg,
            &[Representation::Square, Representation::Geometry],
        );
        assert!(
            square_band.min_levels.iter().all(|&l| l == 0),
            "square band must admit both tiny polygons (polygon grid cells \
             differ): {:?}",
            square_band.min_levels
        );

        let point_band = assign_levels_banded(
            &table(&[a, b]),
            &gsds,
            &cfg,
            &[Representation::Point, Representation::Geometry],
        );
        assert_eq!(
            point_band.drawn_at_level(0).len(),
            1,
            "point band thins the same pair on the coarser point grid"
        );
    }

    #[test]
    fn banded_lines_and_points_unaffected() {
        // A sub-gate line stays gated at a point-band level: the band selects
        // the POLYGON representation only.
        let line = AssignFeature {
            kind: FeatureKind::Line,
            ..poly_deg(0, 0.0, 0.0, 0.001, 0.001)
        };
        let gsds = [gsd(2), gsd(12)];
        let cfg = AssignConfig::default();
        let plain = assign_levels(&table(&[line]), &gsds, &cfg);
        let banded = assign_levels_banded(
            &table(&[line]),
            &gsds,
            &cfg,
            &[Representation::Point, Representation::Geometry],
        );
        assert_eq!(plain, banded);
    }

    // ---- #930: brute-force oracle -------------------------------------------

    /// Cell winners and the density budget, one level and one feature at a
    /// time over ordered maps. It shares the cell rules, the priority order
    /// and the quota arithmetic with the engine, and none of its storage,
    /// sharding, sorting or bookkeeping. Returns the levels before and after
    /// the budget.
    fn brute_force(
        feats: &[AssignFeature],
        gsds: &[f64],
        cfg: &AssignConfig,
        reprs: &[Representation],
        budget: &DensityBudgetConfig,
        gsd_base: f64,
    ) -> (Vec<u8>, Vec<u8>) {
        use std::collections::BTreeMap;
        let dir = cfg.sort_direction;
        let better = |a: usize, b: usize| {
            Priority::new(feats[a].row(), dir).beats(&Priority::new(feats[b].row(), dir))
        };
        let best_first = |a: &usize, b: &usize| match (better(*a, *b), better(*b, *a)) {
            (true, _) => Ordering::Less,
            (_, true) => Ordering::Greater,
            _ => a.cmp(b),
        };
        let finest = gsds.len() - 1;
        let mut won: Vec<u8> = feats
            .iter()
            .map(|f| f.entry_level.map_or(finest, |e| finest.min(e.into())) as u8)
            .collect();
        for level in (0..finest).rev() {
            let mut cells: BTreeMap<CellKey, usize> = BTreeMap::new();
            for (i, f) in feats.iter().enumerate() {
                match place_feature(f.row(), cfg, gsds[level], reprs[level]) {
                    Placement::Skip => {}
                    Placement::Wins => won[i] = level as u8,
                    Placement::Cell(key) => {
                        let holder = cells.entry(key).or_insert(i);
                        if better(i, *holder) {
                            *holder = i;
                        }
                    }
                }
            }
            for i in cells.into_values() {
                won[i] = level as u8;
            }
        }

        let counted: Vec<usize> = (0..feats.len())
            .filter(|&i| budget.kinds.includes(feats[i].kind))
            .collect();
        if !budget.enabled {
            return (won.clone(), won);
        }
        let mut kept: Vec<Option<u8>> = vec![None; feats.len()];
        for (level, &gsd) in gsds.iter().enumerate() {
            let pool: Vec<usize> = counted
                .iter()
                .copied()
                .filter(|&i| usize::from(won[i]) <= level)
                .collect();
            let (held, new): (Vec<usize>, Vec<usize>) =
                pool.iter().partition(|&&i| kept[i].is_some());
            let rate = (1.0 / budget.drop_rate).powi((finest - level) as i32);
            let room =
                ((counted.len() as f64 * rate).round() as usize).max(MIN_DENSITY_LEVEL_FEATURES);
            let mut share = 0.0;
            if level < finest && pool.len() > room && budget.kinds == BudgetKinds::POINTS {
                let zoom =
                    super::super::simplify::export_zoom(gsd * gsd_base / GSD_TILE_BASE, None);
                let half = crate::tile::WEBMERC_HALF_M;
                let at = |v: f64| ((v + half) / (2.0 * half) * libm::exp2(zoom)).floor() as i64;
                let mut tiles: BTreeMap<(i64, i64), usize> = BTreeMap::new();
                for &i in &pool {
                    let (x, y) = feats[i].center();
                    if y.abs() <= half {
                        *tiles.entry((at(x), at(-y))).or_default() += 1;
                    }
                }
                let busiest = tiles.into_values().max().unwrap_or(1);
                share = budget.tile_target as f64 / busiest as f64;
            }
            if level == finest || pool.len() <= room || share >= 1.0 {
                new.iter().for_each(|&i| kept[i] = Some(level as u8));
                continue;
            }
            let cell = |i: usize| {
                let (x, y) = feats[i].center();
                super_cell(x, y, gsd * SUPERCELL_GSD_FACTOR)
            };
            let mut held_cells: Vec<SuperCell> = held.iter().map(|&i| cell(i)).collect();
            held_cells.sort_unstable();
            let mut cells: BTreeMap<SuperCell, Vec<usize>> = BTreeMap::new();
            for &i in &new {
                cells.entry(cell(i)).or_default().push(i);
            }
            let quotas = newcomer_allocs(
                &cells.keys().copied().collect::<Vec<_>>(),
                &cells.values().map(Vec::len).collect::<Vec<_>>(),
                &held_cells,
                (room.saturating_sub(held.len()), share),
                1.0 / budget.gamma,
            );
            for (members, quota) in cells.values_mut().zip(quotas) {
                members.sort_by(best_first);
                for &i in members.iter().take(quota) {
                    kept[i] = Some(level as u8);
                }
            }
        }
        let after = (won.iter().zip(&kept))
            .map(|(&w, k)| k.unwrap_or(w))
            .collect();
        (won, after)
    }

    /// Clustered and scattered features of every kind, some past the Mercator
    /// edge, with gaps in the row numbers, exact twins, unrankable keys and
    /// ladder levels.
    fn mixed_features() -> impl proptest::strategy::Strategy<Value = Vec<AssignFeature>> {
        use proptest::prelude::*;
        let one = (
            (0..8i32, 0..60i32, 0..60i32),
            prop_oneof![3 => Just(0), 1 => Just(1), 2 => Just(2)],
            prop_oneof![Just(0.0), Just(900.0), 10.0..200_000.0f64],
            prop_oneof![
                4 => Just(None),
                1 => Just(Some(f64::NAN)),
                1 => Just(Some(f64::INFINITY)),
                1 => Just(Some(-0.0)),
                4 => (0..5i32).prop_map(|k| Some(f64::from(k))),
            ],
            prop_oneof![9 => Just(None), 1 => (0..9u8).prop_map(Some)],
            prop_oneof![20 => Just(0), 1 => Just(1), 1 => Just(2)],
        );
        prop::collection::vec(one, 1..1500).prop_map(|parts| {
            let mut feats: Vec<AssignFeature> = Vec::with_capacity(parts.len());
            for (i, ((hot, dx, dy), kind, size, sort_key, entry_level, twist)) in
                parts.into_iter().enumerate()
            {
                if twist == 1 && i > 0 {
                    feats.push(feats[i / 2]);
                    continue;
                }
                // Six hot spots, a wide scatter, and one past the edge.
                let step = if hot == 6 { 90_000.0 } else { 700.0 };
                let north = if hot == 7 { 20_030_000.0 } else { 0.0 };
                let x = f64::from(hot) * 1.1e6 + f64::from(dx) * step;
                let y = north + f64::from(hot % 3) * 9.0e5 + f64::from(dy) * step;
                let kind = [FeatureKind::Point, FeatureKind::Line, FeatureKind::Polygon][kind];
                let size = if kind == FeatureKind::Point {
                    0.0
                } else {
                    size
                };
                feats.push(AssignFeature {
                    // A skipped row leaves a gap.
                    index: feats.last().map_or(0, |f| f.index + 1) + usize::from(twist == 2),
                    bbox: [x, y, x + size, y + size],
                    kind,
                    sort_key,
                    entry_level,
                });
            }
            feats
        })
    }

    proptest::proptest! {
        #![proptest_config(proptest::prelude::ProptestConfig::with_cases(96))]

        /// #930: the engine's levels are the brute-force ones, for every
        /// thinning, band, budget, tile base and `--gsd` spacing, whatever
        /// shape the parallel build takes.
        #[test]
        fn engine_matches_brute_force(
            feats in mixed_features(),
            first_zoom in 0..5u8,
            // Zoom levels, or `--gsd` levels between zooms.
            steps in proptest::collection::vec(
                proptest::prop_oneof![proptest::strategy::Just(2.0), 1.2..5.0f64], 0..7),
            gsd_base in proptest::sample::select(vec![256.0, 1024.0, 4096.0, 1500.0]),
            thinning in proptest::array::uniform3(
                proptest::sample::select(vec![0.0, 1.0, 2.0, 16.0])),
            visibility in proptest::array::uniform2(
                proptest::sample::select(vec![0.0, 2.0, 12.0])),
            ascending in proptest::prelude::any::<bool>(),
            bands in proptest::array::uniform8(proptest::sample::select(vec![
                Representation::Geometry, Representation::Point, Representation::Square])),
            kinds in proptest::sample::select(vec!["points", "polygons,lines", "points,lines,polygons"]),
            drop_rate in proptest::sample::select(vec![1.05, 1.75, 3.0]),
            gamma in 1.0..3.0f64,
            tile_target in proptest::sample::select(vec![1usize, 40, 250, 4000]),
            enabled in proptest::sample::select(vec![true, true, true, false]),
            shape in (1..400usize, 0..4u32, 1..4usize),
        ) {
            let mut gsds = vec![gsd_with_base(first_zoom, gsd_base)];
            for step in &steps {
                gsds.push(gsds[gsds.len() - 1] / step);
            }
            let cfg = AssignConfig {
                point_thinning: thinning[0],
                line_thinning: thinning[1],
                polygon_thinning: thinning[2],
                line_visibility: visibility[0],
                polygon_visibility: visibility[1],
                sort_direction: [SortDirection::Desc, SortDirection::Asc][usize::from(ascending)],
            };
            let budget = DensityBudgetConfig {
                enabled, drop_rate, gamma, tile_target,
                kinds: kinds.parse().unwrap(),
            };
            let (won, kept) = brute_force(&feats, &gsds, &cfg, &bands, &budget, gsd_base);
            let features = table(&feats);
            let cw = assign_levels_banded(&features, &gsds, &cfg, &bands);
            proptest::prop_assert_eq!(&cw.min_levels, &won, "cell winners");
            let out = apply_density_budget(cw.clone(), &features, &gsds, &cfg, &budget, gsd_base);
            proptest::prop_assert_eq!(&out.min_levels, &kept, "budget");

            // Chunks and blocks far smaller than these sizes would fill.
            let (chunk_features, shards, block_chunks) = shape;
            let shape = GridShape { chunk_features, shards: 1 << shards, block_chunks };
            for (level, &gsd_units) in gsds.iter().enumerate() {
                let cells = LevelCells {
                    features: &features, config: &cfg, gsd_units, repr: bands[level],
                };
                let winners = |shape| {
                    let won = std::sync::Mutex::new(Vec::new());
                    for_each_winner(&cells, shape, |pos| won.lock().unwrap().push(pos));
                    let mut won = won.into_inner().unwrap();
                    won.sort_unstable();
                    won
                };
                proptest::prop_assert_eq!(winners(shape), winners(GridShape::for_pool()));
            }
        }
    }
}
