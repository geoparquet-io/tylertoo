//! Streaming level assignment (#928).
//!
//! The table assignment holds the pass-1 [`FeatureTable`] (25–42 B/row) for the
//! whole input and runs the cell-winner passes over it afterwards. For a run
//! where every row's level is local — polygons that never contest a cell, and
//! lines that contest cells only against each other — the same answer can be
//! computed while pass 1 reads, keeping only the per-row byte (`min_levels`),
//! the per-cell incumbents of the line grids, and the accumulator's patches.
//!
//! Byte identity with [`super::assign::assign_levels_banded`] rests on:
//! - the per-level placement is the same [`place_feature`];
//! - a cell's contests run in ascending row order, as the table's do, and the
//!   contest is the same strict [`Priority::beats`];
//! - the fold takes the coarsest level a row wins, as the table's does;
//! - the accumulator is the same [`LevelAccumulator`], fed in row order.
//!
//! The path is chosen in the preflight ([`AssignPath::decide`]) and never
//! switched: rows already folded into `min_levels` cannot be recovered.

use std::collections::hash_map::Entry;

use foldhash::HashMap;
use rayon::prelude::*;
use rstar::primitives::{GeomWithData, Rectangle};
use rstar::{RTree, AABB};

use super::accumulate::{
    carrier_rows_fit, log_floored_zooms, CarrierRow, CarrierRows, LevelAccumulator,
};
use super::assign::{
    place_feature, AssignConfig, CellKey, FeatureKind, FeatureRow, FeatureTable, Placement,
    Priority, SortDirection,
};
use super::convert::{ConvertError, ConvertOptions, ASSIGN_BYTES_PER_ROW, PASS1_BYTES_PER_ROW};
use super::memory::{MemoryBudget, MemoryPhase};
use super::simplify::Representation;
use crate::diagnostics::Diagnostic;

#[cfg(test)]
thread_local! {
    /// Test seam: `Some(false)` forces the table path on this thread.
    static FORCE: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
    /// Test seam: the path the last pass 1 on this thread took.
    static LAST_PATH: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}

/// Run `f` with the streamed path allowed (`on`) or forced off on this
/// thread: the equivalence tests reach both paths through it.
#[cfg(test)]
pub(super) fn with_stream_assign<R>(on: bool, f: impl FnOnce() -> R) -> R {
    struct Reset(Option<bool>);
    impl Drop for Reset {
        fn drop(&mut self) {
            FORCE.set(self.0);
        }
    }
    let _reset = Reset(FORCE.replace(Some(on)));
    f()
}

/// Whether the last pass 1 on this thread streamed its assignment.
#[cfg(test)]
pub(super) fn last_path_streamed() -> Option<bool> {
    LAST_PATH.get()
}

#[cfg(test)]
pub(super) fn record_path(streamed: bool) {
    LAST_PATH.set(Some(streamed));
}
#[cfg(not(test))]
pub(super) fn record_path(_streamed: bool) {}

/// Whether a test forced the table path.
#[cfg(test)]
fn table_forced() -> bool {
    FORCE.get() == Some(false)
}
#[cfg(not(test))]
fn table_forced() -> bool {
    false
}

/// The geometry kinds the footers declare, when they are polygons and/or
/// lines only.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct KindSet {
    pub(super) polygons: bool,
    pub(super) lines: bool,
}

impl KindSet {
    fn has(self, kind: FeatureKind) -> bool {
        match kind {
            FeatureKind::Polygon => self.polygons,
            FeatureKind::Line => self.lines,
            FeatureKind::Point => false,
        }
    }
}

/// Fold every part's declared `geometry_types` into one [`KindSet`]. `None`
/// when a part declares nothing, or declares a point or a collection.
pub(super) fn declared_kinds<I>(parts: I) -> Option<KindSet>
where
    I: IntoIterator<Item = Option<Vec<String>>>,
{
    let mut set = KindSet::default();
    for types in parts {
        let types = types?;
        if types.is_empty() {
            return None;
        }
        for t in &types {
            let base = t
                .trim_end_matches(" ZM")
                .trim_end_matches(" Z")
                .trim_end_matches(" M");
            match base {
                "Polygon" | "MultiPolygon" => set.polygons = true,
                "LineString" | "MultiLineString" => set.lines = true,
                _ => return None,
            }
        }
    }
    (set.polygons || set.lines).then_some(set)
}

/// What [`stream_path`] reads besides the options.
pub(super) struct StreamGate<'a> {
    pub(super) options: &'a ConvertOptions,
    pub(super) declared: Option<KindSet>,
    /// Whether the ranking plan is the size fallback (no sort key, no
    /// auto-rank candidate column).
    pub(super) size_fallback_ranking: bool,
    pub(super) accumulate_columns: bool,
    /// Whether pass 1 collects shared-node pins (#802).
    pub(super) shared_nodes: bool,
    pub(super) level_reprs: &'a [Representation],
    /// The line cell width of each coarse level, in meters.
    pub(super) line_widths: Vec<f64>,
    /// The patch width of each coarse level that accumulates tiny polygons
    /// (#384); empty when none does.
    pub(super) patch_widths: Vec<f64>,
    /// Whether the table path would accumulate one level at a time
    /// (`--profile bounded`), holding one level's patch map, not all.
    pub(super) bounded_profile: bool,
}

/// The v1 scope: the declared kinds when every row's level can be decided
/// in row order, otherwise the reason the table path runs.
pub(super) fn stream_path(gate: &StreamGate<'_>) -> Result<KindSet, &'static str> {
    let o = gate.options;
    let kinds = gate
        .declared
        .ok_or("the footers do not declare polygon/line-only geometry types")?;
    if o.cluster || gate.accumulate_columns || o.cluster_categories.is_some() {
        return Err("clustering is on");
    }
    if o.coalesce_lines && kinds.lines {
        return Err("line coalescing is on");
    }
    if gate.shared_nodes {
        return Err("shared-node collection is on");
    }
    if o.entry_zoom.is_some() {
        return Err("an entry-zoom ladder is set");
    }
    if kinds.polygons && o.assign.polygon_thinning != 0.0 {
        return Err("polygon thinning is on");
    }
    if kinds.polygons && gate.level_reprs.contains(&Representation::Point) {
        return Err("a point representation band is set");
    }
    if kinds.lines && !gate.size_fallback_ranking {
        return Err("a sort key or auto-ranking candidate may rank lines");
    }
    let budget = &o.density;
    if budget.enabled
        && ((budget.kinds.polygons && kinds.polygons) || (budget.kinds.lines && kinds.lines))
    {
        return Err("the density budget applies to polygons or lines");
    }
    Ok(kinds)
}

/// Which level assignment a run takes. Decided once, in the preflight,
/// before any row is read; pass 1 and the #543 memory preflight both read
/// it.
#[derive(Debug, Clone)]
pub(super) enum AssignPath {
    /// The table path, and why the streamed one does not apply.
    Table(&'static str),
    Streamed {
        kinds: KindSet,
        /// The stream's row groups, in read order, for the eviction.
        spans: Vec<GroupSpan>,
        /// What the path keeps resident per input row
        /// ([`streamed_bytes_per_row`]).
        bytes_per_row: u64,
        /// The part of `bytes_per_row` every run allocates: the row tables,
        /// without the carriers and maps the footers can only estimate.
        row_table_bytes: u64,
        /// The predicted peak bytes of the line cell and patch maps, which
        /// the run checks itself against ([`StreamAssigner::watch_estimate`]).
        map_bytes: u64,
    },
}

impl AssignPath {
    /// The path for `gate` over `rows` input rows, read as `spans`.
    pub(super) fn decide(gate: &StreamGate<'_>, rows: u64, spans: Vec<GroupSpan>) -> Self {
        if table_forced() {
            return Self::Table("a test forced the table path");
        }
        let kinds = match stream_path(gate) {
            Ok(kinds) => kinds,
            Err(reason) => return Self::Table(reason),
        };
        let rows = usize::try_from(rows).unwrap_or(usize::MAX);
        let carriers = !gate.patch_widths.is_empty() && kinds.polygons;
        if carriers && !carrier_rows_fit(rows) {
            return Self::Table("the stream has more rows than a u32 carrier row holds");
        }
        let evict = Eviction::new(&spans, rows);
        // Line cells and patches the eviction can be shown to bound, from the
        // footers alone; without an eviction every entry stays to the end.
        let predict = |widths: &[f64]| {
            // A level without a usable width (thinning off) opens nothing.
            let widths: Vec<f64> = widths
                .iter()
                .copied()
                .filter(|w| w.is_finite() && *w > 0.0)
                .collect();
            evict.as_ref().map_or_else(
                || (rows as u64).saturating_mul(widths.len() as u64),
                |e| e.predicted_peak(&widths),
            )
        };
        let cells = if kinds.lines {
            predict(&gate.line_widths)
        } else {
            0
        };
        let patches = if carriers {
            predict(&gate.patch_widths)
        } else {
            0
        };
        let per_row = |entries: u64| entries.saturating_mul(MAP_ENTRY_BYTES) / rows.max(1) as u64;
        let want_kinds = gate.options.coalesce_lines || gate.options.save_plan.is_some();
        let row_tables = 1 + u64::from(want_kinds);
        let base = row_tables + if carriers { 4 } else { 0 };
        // The table path keeps every level's patch map at once too, except
        // under `--profile bounded`, which runs one level at a time.
        let patch_excess = if gate.bounded_profile {
            per_row(patches)
        } else {
            0
        };
        let worst = base + per_row(cells) + patch_excess;
        log::debug!(
            "[assign] predicted live line cells {cells}, patches {patches} over {rows} rows: \
             streamed {worst} B/row"
        );
        let map_bytes = cells.saturating_add(if gate.bounded_profile { patches } else { 0 });
        // Against what the table path holds, without headroom on either side:
        // `worst` is an upper bound already (73 B/row on NZ parcels, which
        // hold 5).
        if map_bytes.saturating_mul(MAP_ENTRY_BYTES) > SMALL_MAPS
            && worst > PASS1_BYTES_PER_ROW + ASSIGN_BYTES_PER_ROW
        {
            return Self::Table(
                "the footer bounds overlap too much for the eviction to bound the working maps",
            );
        }
        Self::Streamed {
            kinds,
            spans,
            bytes_per_row: streamed_bytes_per_row(base, per_row(cells), evict.is_some(), carriers),
            row_table_bytes: row_tables,
            map_bytes: cells
                .saturating_add(patches)
                .saturating_mul(MAP_ENTRY_BYTES),
        }
    }
}

/// The largest cell index [`grown_cell`] maps back exactly: past it, a cell
/// stays open to the end of the stream.
const EXACT_INDEX: f64 = (1u64 << 52) as f64;

/// One live cell or patch: its map slot at peak capacity (measured 57 B for
/// both) and its due-list entry (measured 35 B), rounded up.
const MAP_ENTRY_BYTES: u64 = 100;

/// Working maps at most this large never decide a run's memory, so a small
/// input streams however its groups overlap.
const SMALL_MAPS: u64 = 64 << 20;

/// The streamed path's resident bytes per input row, from the scan through
/// pass 2, for the #543 preflight: `base` (`min_levels`, the kinds when a
/// plan or coalescing reads them, a `u32` carrier per row when polygons
/// accumulate, over the 2.1-2.7 B/row measured), the line cells the
/// eviction is predicted to keep, and an allowance for the patch maps: 2
/// B/row evicted (measured 0.6-1.2, NZ parcels and NL buildings), 8
/// unevicted (measured 5.9, NL buildings). The table path keeps the same
/// patch maps, and its price leaves them out; the allowance keeps them in.
pub(super) fn streamed_bytes_per_row(
    base: u64,
    line_cells: u64,
    evicts: bool,
    carriers: bool,
) -> u64 {
    let patches = match (carriers, evicts) {
        (false, _) => 0,
        (true, true) => 2,
        (true, false) => 8,
    };
    base + line_cells + patches
}

/// A line grid's incumbent. Its sort key is always missing: the gate
/// admits lines only under the size fallback, and keys resolve after the
/// scan anyway.
#[derive(Clone, Copy)]
struct Incumbent {
    diag_sq: f64,
    index: usize,
}

impl Incumbent {
    fn priority(self, dir: SortDirection) -> Priority {
        Priority::from_parts(f64::NAN, self.diag_sq, self.index, dir)
    }
}

/// Bytes of the resident assignment state, measured from capacities. The
/// maps never shrink, so their capacity at the end is their peak.
#[derive(Debug, Default, Clone, Copy)]
pub(super) struct StreamMemory {
    pub(super) min_levels: u64,
    pub(super) kinds: u64,
    pub(super) carriers: u64,
    /// Peak live line cells, and the cell maps' bytes.
    pub(super) cells: usize,
    pub(super) cell_maps: u64,
    /// Peak live carrier patches, and the patch maps' bytes.
    pub(super) patches: usize,
    pub(super) patch_maps: u64,
    /// Peak bytes of the eviction schedule, plus its row-group index.
    pub(super) eviction: u64,
}

/// One row group of the read stream: its row count and footer bounds
/// (`[xmin, ymin, xmax, ymax]` in the coordinates the scan sees), `None`
/// when the footer has none the eviction can trust.
#[derive(Debug, Clone, Copy)]
pub(super) struct GroupSpan {
    pub(super) rows: usize,
    pub(super) bounds: Option<[f64; 4]>,
}

/// A cell or patch scheduled to close after a row group: 24 bytes, one
/// per live cell or patch.
#[derive(Clone, Copy)]
struct Due {
    level: u8,
    /// The cell key's kind byte, or [`Due::PATCH`] for a carrier patch.
    kind: u8,
    ix: i64,
    iy: i64,
}

impl Due {
    const PATCH: u8 = u8::MAX;

    fn cell(level: u8, (kind, ix, iy): CellKey) -> Self {
        Self {
            level,
            kind,
            ix,
            iy,
        }
    }

    fn patch(level: u8, (ix, iy): (i64, i64)) -> Self {
        Self {
            level,
            kind: Self::PATCH,
            ix,
            iy,
        }
    }
}

/// The conservative eviction contract (#928 design step 4). A cell or patch
/// closes once every row group that could hold a row landing in it has been
/// read: the last group whose footer bounds intersect it, grown by one cell
/// on every side, or any later group without bounds. Each row's centre is
/// checked against its group's bounds, so a footer that lies stops the run
/// instead of moving a winner. Nothing here depends on grid nesting, on the
/// row order, or on enumerating the cells a bbox covers.
struct Eviction {
    /// Cumulative row end (exclusive) of each group, in read order.
    ends: Vec<usize>,
    /// Each group's bounds, grown by the float tolerance.
    bounds: Vec<Option<[f64; 4]>>,
    tree: RTree<GeomWithData<Rectangle<[f64; 2]>, usize>>,
    /// `last_unbounded[g]`: the last group at or after `g` without bounds.
    last_unbounded: Vec<Option<usize>>,
    /// The group the stream is in.
    current: usize,
    due: Vec<Vec<Due>>,
    /// Entries the due lists have capacity for, now and at their peak.
    live_cap: usize,
    peak_cap: usize,
}

impl Eviction {
    /// `None` when the spans do not add up to the stream's rows, or no group
    /// has bounds (the eviction then stays off and every cell closes at the
    /// end).
    fn new(spans: &[GroupSpan], rows: usize) -> Option<Self> {
        if !Self::usable(spans, rows) {
            return None;
        }
        let ends: Vec<usize> = spans
            .iter()
            .scan(0usize, |end, s| {
                *end += s.rows;
                Some(*end)
            })
            .collect();
        // Covering bboxes are often f32, rounded either way: grow by a
        // relative 1e-6 so a correct footer never trips the check.
        let grow = |v: f64| 1e-6 * v.abs().max(1.0);
        let bounds: Vec<Option<[f64; 4]>> = spans
            .iter()
            .map(|s| {
                s.bounds
                    .filter(|b| b.iter().all(|v| v.is_finite()) && b[0] <= b[2] && b[1] <= b[3])
                    .map(|[x0, y0, x1, y1]| {
                        [x0 - grow(x0), y0 - grow(y0), x1 + grow(x1), y1 + grow(y1)]
                    })
            })
            .collect();
        let tree = RTree::bulk_load(
            bounds
                .iter()
                .enumerate()
                .filter_map(|(g, b)| {
                    b.map(|[x0, y0, x1, y1]| {
                        GeomWithData::new(Rectangle::from_corners([x0, y0], [x1, y1]), g)
                    })
                })
                .collect(),
        );
        let mut last_unbounded = vec![None; bounds.len()];
        let mut last = None;
        for g in (0..bounds.len()).rev() {
            if bounds[g].is_none() && last.is_none() {
                last = Some(g);
            }
            last_unbounded[g] = last;
        }
        Some(Self {
            ends,
            due: vec![Vec::new(); bounds.len()],
            bounds,
            tree,
            last_unbounded,
            current: 0,
            live_cap: 0,
            peak_cap: 0,
        })
    }

    /// Whether `spans` can drive an eviction over `rows` rows: they cover
    /// exactly the stream, and some group has bounds (with none, nothing
    /// could close before the end and the schedule would be pure cost).
    fn usable(spans: &[GroupSpan], rows: usize) -> bool {
        spans.iter().map(|s| s.rows).sum::<usize>() == rows
            && spans.iter().any(|s| s.bounds.is_some())
    }

    /// The peak entries live at once over levels of cell (or patch) widths
    /// `widths`, predicted from the footers alone. While the stream is in
    /// group `g`, `g` holds at most one entry per row and per cell its
    /// bounds cover. After it, an entry stays only while a later group's
    /// bounds reach its grown cell, so `g` keeps the cells its bounds share
    /// with later groups' (each grown by the two cells a grown cell
    /// reaches), until the last such group. Footers say nothing of where in
    /// its bounds a group's rows lie, so each shared region keeps its share
    /// of the group's rows by area: overlapping, unsorted groups keep about
    /// all of them, sorted groups a thin edge. A group with more than
    /// [`Self::NEIGHBOURS`] neighbours at a level, followed by an
    /// unbounded group, or with cell indices past [`EXACT_INDEX`] there
    /// keeps all its entries to the end, which caps the cost on unsorted
    /// input; an unbounded group keeps one per row.
    fn predicted_peak(&self, widths: &[f64]) -> u64 {
        let n = self.ends.len();
        let grow = |[x0, y0, x1, y1]: [f64; 4], d: f64| [x0 - d, y0 - d, x1 + d, y1 + d];
        // Cells of width `w` a rectangle touches, with the slack the eviction
        // grows them by; none when it is empty.
        let cells = |[x0, y0, x1, y1]: [f64; 4], w: f64| {
            if x0 > x1 || y0 > y1 {
                0.0
            } else {
                (((x1 - x0) / w).ceil() + 3.0) * (((y1 - y0) / w).ceil() + 3.0)
            }
        };
        let meet = |a: [f64; 4], b: [f64; 4]| {
            [
                a[0].max(b[0]),
                a[1].max(b[1]),
                a[2].min(b[2]),
                a[3].min(b[3]),
            ]
        };
        // The fraction of `whole` that `part` (inside it) covers; all of it
        // when `whole` has no area.
        let share = |part: [f64; 4], whole: [f64; 4]| {
            let area = |[x0, y0, x1, y1]: [f64; 4]| (x1 - x0).max(0.0) * (y1 - y0).max(0.0);
            let whole = area(whole);
            if whole > 0.0 {
                (area(part) / whole).min(1.0)
            } else {
                1.0
            }
        };
        let mut delta = vec![0f64; n + 1];
        for g in 0..n {
            let rows = (self.ends[g] - g.checked_sub(1).map_or(0, |p| self.ends[p])) as f64;
            let later_unbounded = self.last_unbounded.get(g + 1).copied().flatten();
            for &w in widths {
                let (open, kept, last) = match self.bounds[g] {
                    // Indices past [`EXACT_INDEX`] keep their cells to the end
                    // (`grown_cell`); one cell of margin covers `floor` and
                    // the 1e-6 the bounds grew by.
                    Some(b)
                        if b.iter().any(|v| {
                            !(v / w).is_finite() || (v / w).abs() + 2.0 >= EXACT_INDEX
                        }) =>
                    {
                        let open = rows.min(cells(b, w));
                        (open, open, n - 1)
                    }
                    Some(b) => {
                        let open = rows.min(cells(b, w));
                        let reach = 3.0 * w;
                        let envelope = AABB::from_corners(
                            [b[0] - reach, b[1] - reach],
                            [b[2] + reach, b[3] + reach],
                        );
                        // Every neighbour counts toward the cap, earlier ones
                        // too, as in [`Self::expiry_at`]: this envelope holds
                        // every grown cell of `g`, so a cell that hits the cap
                        // there does here.
                        let found: Vec<usize> = self
                            .tree
                            .locate_in_envelope_intersecting(&envelope)
                            .map(|e| e.data)
                            .take(Self::NEIGHBOURS + 1)
                            .collect();
                        if found.len() > Self::NEIGHBOURS || later_unbounded.is_some() {
                            (open, open, n - 1)
                        } else {
                            let (mut kept, mut last) = (0.0, g);
                            for j in found.into_iter().filter(|&j| j > g) {
                                let bj = self.bounds[j].expect("the tree holds bounded groups");
                                let shared = meet(grow(b, w), grow(bj, 2.0 * w));
                                let touched = cells(shared, w);
                                if touched > 0.0 {
                                    kept += touched.min(rows * share(shared, grow(b, w)));
                                    last = last.max(j);
                                }
                            }
                            (open, kept.min(open), last)
                        }
                    }
                    None => (rows, rows, n - 1),
                };
                delta[g] += open;
                delta[g + 1] -= open - kept;
                delta[last + 1] -= kept;
            }
        }
        let (mut live, mut peak) = (0f64, 0f64);
        for d in &delta[..n] {
            live += d;
            peak = peak.max(live);
        }
        peak as u64
    }

    /// Groups a rectangle may meet before the search for its last one gives
    /// up and keeps it to the end: the bound on the work per cell, patch and
    /// predicted group on unsorted input, whose groups all overlap.
    const NEIGHBOURS: usize = 64;

    /// Move to `row`'s group, returning the groups finished on the way.
    fn advance(&mut self, row: usize) -> std::ops::Range<usize> {
        let from = self.current;
        while self.current < self.ends.len() && row >= self.ends[self.current] {
            self.current += 1;
        }
        from..self.current
    }

    /// Whether `center` lies inside the footer bounds of `row`'s group.
    fn contains_row(&self, row: usize, (x, y): (f64, f64)) -> bool {
        let group = self.ends.partition_point(|&end| end <= row);
        match self.bounds.get(group) {
            Some(Some([x0, y0, x1, y1])) => x >= *x0 && x <= *x1 && y >= *y0 && y <= *y1,
            _ => true,
        }
    }

    /// The last group that can still reach `rect`: the one to close it after.
    fn expiry(&self, rect: [f64; 4]) -> usize {
        self.expiry_at(self.current, rect)
    }

    /// [`Self::expiry`] for an entry opened while the stream is in group
    /// `current`. The last group when more than [`Self::NEIGHBOURS`] groups
    /// meet `rect`: closing late is always correct.
    fn expiry_at(&self, current: usize, [x0, y0, x1, y1]: [f64; 4]) -> usize {
        let end = self.ends.len() - 1;
        let current = current.min(end);
        let unbounded = self.last_unbounded[current];
        if unbounded == Some(end) {
            return end;
        }
        let envelope = AABB::from_corners([x0, y0], [x1, y1]);
        let mut last = unbounded.unwrap_or(current).max(current);
        for (met, g) in self
            .tree
            .locate_in_envelope_intersecting(&envelope)
            .enumerate()
        {
            if met == Self::NEIGHBOURS {
                return end;
            }
            last = last.max(g.data);
        }
        last
    }

    /// Schedule `due` to close after group `last` (its [`Self::expiry`]).
    /// Nothing to do for the final group: `finish` closes what is left.
    fn schedule(&mut self, due: Due, last: usize) {
        if last + 1 == self.ends.len() {
            return;
        }
        let list = &mut self.due[last];
        let before = list.capacity();
        list.push(due);
        self.live_cap += list.capacity() - before;
        self.peak_cap = self.peak_cap.max(self.live_cap);
    }

    fn take_due(&mut self, group: usize) -> Vec<Due> {
        let due = std::mem::take(&mut self.due[group]);
        self.live_cap -= due.capacity();
        due
    }

    /// Peak schedule bytes ([`Self::bytes_at`] the due lists' peak capacity).
    fn peak_bytes(&self) -> u64 {
        self.bytes_at(self.peak_cap)
    }

    /// Schedule bytes allocated now.
    fn live_bytes(&self) -> u64 {
        self.bytes_at(self.live_cap)
    }

    /// Bytes with due lists of capacity `cap`, plus the per-group index
    /// (ends, bounds, the unbounded suffix, empty list heads, and the
    /// R-tree's leaves).
    fn bytes_at(&self, cap: usize) -> u64 {
        let per_group = 8 + 40 + 16 + 24;
        let index = self.ends.len() * per_group + self.tree.size() * 48;
        (cap * std::mem::size_of::<Due>() + index) as u64
    }
}

/// What one grid or accumulator opened in a segment: how many entries, and
/// each one's expiry group when an eviction will close it.
#[derive(Default)]
struct Opened {
    count: usize,
    due: Vec<(Due, usize)>,
}

impl Opened {
    fn push(&mut self, evict: Option<&Eviction>, due: Due, rect: [f64; 4]) {
        self.count += 1;
        if let Some(evict) = evict {
            self.due.push((due, evict.expiry(rect)));
        }
    }
}

/// Cells and patches that can open between two memory-budget checks, over
/// every level, however large the read batch is: a few tens of MB.
const BUDGET_CHECK_ENTRIES: usize = 1 << 18;

/// Line grids per level: the contests of one level fan out this wide.
const GRID_SHARDS: usize = 8;

/// The shard of `key`'s grid within its level.
fn grid_shard((_, ix, iy): CellKey) -> usize {
    let h = (ix as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ (iy as u64);
    (h.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 61) as usize % GRID_SHARDS
}

/// Allocated bytes of the line grids.
fn grid_bytes(grids: &[HashMap<CellKey, Incumbent>]) -> u64 {
    let slot = std::mem::size_of::<(CellKey, Incumbent)>() + 1;
    grids.iter().map(|g| (g.capacity() * slot) as u64).sum()
}

/// One scan chunk handed to [`StreamAssigner::push_batch`]: its table,
/// areas, first row and row count.
pub(super) type ChunkRef<'a> = (&'a FeatureTable, &'a [f32], usize, usize);

/// A placed row: the row, its area, and the coarsest level it wins.
type Placed = (FeatureRow, f32, u8);

/// The streaming assignment's result, row-indexed like `WinnerTables`.
pub(super) struct StreamAssigned {
    pub(super) min_levels: Vec<u8>,
    pub(super) kinds: Option<Vec<FeatureKind>>,
    pub(super) carriers: Vec<CarrierRows>,
    pub(super) features: usize,
    /// `(points, lines, polygons)`.
    pub(super) kind_counts: (usize, usize, usize),
    pub(super) memory: StreamMemory,
}

/// Level assignment fed one scan chunk at a time, in ascending row order.
pub(super) struct StreamAssigner {
    allowed: KindSet,
    config: AssignConfig,
    /// The level thinning counts from ([`ConvertOptions::thinning_level`]).
    finest: u8,
    /// Per level coarser than that: GSD in meters.
    gsd_units: Vec<f64>,
    reprs: Vec<Representation>,
    /// Per coarse level, [`GRID_SHARDS`] grids split by cell key: a cell's
    /// contests stay in one grid, in row order, so sharding changes nothing.
    grids: Vec<HashMap<CellKey, Incumbent>>,
    /// Per planned level.
    accs: Vec<LevelAccumulator>,
    any_acc: bool,
    min_levels: Vec<u8>,
    kinds: Option<Vec<FeatureKind>>,
    features: usize,
    kind_counts: (usize, usize, usize),
    evict: Option<Eviction>,
    peak_cells: usize,
    live_cells: usize,
    peak_patches: usize,
    live_patches: usize,
    /// The preflight's map prediction, until the maps outgrow it.
    estimate: Option<Estimate>,
    /// The warning that they did, until the caller records it.
    low_estimate: Option<Diagnostic>,
    /// `[profile]` split: placement, level contests, scheduling.
    timers: [std::time::Duration; 3],
}

/// The preflight's predicted map bytes, and the input the warning names.
struct Estimate {
    map_bytes: u64,
    input: String,
    parts: usize,
}

impl StreamAssigner {
    /// The assigner for `options`' resolved plan; `rows` pre-sizes the
    /// row-indexed tables. `spans` are the stream's row groups, for the
    /// eviction; empty keeps every cell and patch to the end.
    pub(super) fn new(
        allowed: KindSet,
        options: &ConvertOptions,
        level_specs: &[(f64, Option<u8>)],
        level_reprs: &[Representation],
        (rows, spans): (usize, &[GroupSpan]),
    ) -> Self {
        let level_gsds: Vec<f64> = level_specs.iter().map(|(g, _)| *g).collect();
        // Coarser levels thin; what is left lands here.
        let finest = options.thinning_level(level_specs);
        let accs: Vec<LevelAccumulator> =
            super::stream::accumulate_levels(options, level_specs, level_reprs)
                .iter()
                .map(LevelAccumulator::new)
                .collect();
        let want_kinds = options.coalesce_lines || options.save_plan.is_some();
        let mut min_levels = Vec::new();
        let _ = min_levels.try_reserve_exact(rows);
        let kinds = want_kinds.then(|| {
            let mut k = Vec::new();
            let _ = k.try_reserve_exact(rows);
            k
        });
        Self {
            allowed,
            config: options.assign,
            finest: finest.min(usize::from(u8::MAX)) as u8,
            gsd_units: level_gsds[..finest].to_vec(),
            reprs: (0..finest)
                .map(|l| level_reprs.get(l).copied().unwrap_or_default())
                .collect(),
            grids: (0..finest * GRID_SHARDS)
                .map(|_| HashMap::default())
                .collect(),
            any_acc: accs.iter().any(LevelAccumulator::is_active),
            accs,
            min_levels,
            kinds,
            features: 0,
            kind_counts: (0, 0, 0),
            evict: Eviction::new(spans, rows),
            peak_cells: 0,
            live_cells: 0,
            peak_patches: 0,
            live_patches: 0,
            estimate: None,
            low_estimate: None,
            timers: Default::default(),
        }
    }

    /// Warn, once, when the live maps outgrow `map_bytes` (the preflight's
    /// prediction) by 4x and [`SMALL_MAPS`]: the area-share estimate
    /// ([`Eviction::predicted_peak`]) misread where `input`'s rows lie.
    pub(super) fn watch_estimate(&mut self, map_bytes: u64, input: String, parts: usize) {
        self.estimate = Some(Estimate {
            map_bytes,
            input,
            parts,
        });
    }

    /// The [`Self::watch_estimate`] warning, once it fired.
    pub(super) fn take_warning(&mut self) -> Option<Diagnostic> {
        self.low_estimate.take()
    }

    /// Fail with `BudgetExceeded` once the allocated state outgrows `budget`.
    /// The preflight prices the maps by an estimate (an allowance for patches
    /// without an eviction), so maps past it would otherwise grow until the
    /// process is OOM-killed.
    fn require_fits(&self, budget: &MemoryBudget) -> Result<(), ConvertError> {
        budget.require(MemoryPhase::Assign, self.resident_bytes())
    }

    /// Bytes allocated now, from capacities: the row tables, the line grids,
    /// the patch maps, the carrier lists and the eviction schedule.
    fn resident_bytes(&self) -> u64 {
        let kinds = self
            .kinds
            .as_ref()
            .map_or(0, |k| k.capacity() * std::mem::size_of::<FeatureKind>());
        let accs: u64 = self
            .accs
            .iter()
            .map(|a| a.patch_map_bytes().1 + a.carrier_bytes())
            .sum();
        (self.min_levels.capacity() + kinds) as u64
            + grid_bytes(&self.grids)
            + accs
            + self.evict.as_ref().map_or(0, Eviction::live_bytes)
    }

    fn check_estimate(&mut self) {
        let Some(estimate) = &self.estimate else {
            return;
        };
        let live = ((self.live_cells + self.live_patches) as u64).saturating_mul(MAP_ENTRY_BYTES);
        if live > SMALL_MAPS.max(estimate.map_bytes.saturating_mul(4)) {
            let estimate = self.estimate.take().expect("checked above");
            self.low_estimate = Some(Diagnostic::AssignMemoryUnderestimated {
                count: 1,
                input: estimate.input,
                parts: estimate.parts,
                predicted_bytes: estimate.map_bytes,
                observed_bytes: live,
            });
        }
    }

    /// Whether the eviction is on (the stream's row groups are known).
    pub(super) fn evicts(&self) -> bool {
        self.evict.is_some()
    }

    /// Close everything due after the row groups `row` has moved past, each
    /// level's cells and patches in parallel.
    fn advance(&mut self, row: usize) {
        let Some(evict) = &mut self.evict else {
            return;
        };
        let groups = evict.advance(row);
        if groups.is_empty() {
            return;
        }
        let mut cells: Vec<Vec<Due>> = vec![Vec::new(); self.grids.len()];
        let mut patches: Vec<Vec<Due>> = vec![Vec::new(); self.gsd_units.len()];
        for group in groups {
            for due in evict.take_due(group) {
                let li = usize::from(due.level);
                if due.kind == Due::PATCH {
                    patches[li].push(due);
                } else {
                    let key = (due.kind, due.ix, due.iy);
                    cells[li * GRID_SHARDS + grid_shard(key)].push(due);
                }
            }
        }
        let (won, closed): (Vec<Vec<usize>>, usize) = rayon::join(
            || {
                self.grids
                    .par_iter_mut()
                    .zip(cells)
                    .map(|(grid, dues)| {
                        dues.iter()
                            .map(|d| {
                                grid.remove(&(d.kind, d.ix, d.iy))
                                    .expect("a scheduled cell is live")
                                    .index
                            })
                            .collect()
                    })
                    .collect()
            },
            || {
                self.accs
                    .par_iter_mut()
                    .zip(patches)
                    .map(|(acc, dues)| {
                        for d in &dues {
                            acc.close_patch((d.ix, d.iy));
                        }
                        dues.len()
                    })
                    .sum()
            },
        );
        self.live_patches -= closed;
        for (gi, won) in won.into_iter().enumerate() {
            self.live_cells -= won.len();
            // `fold_wave_winners`: the coarsest level a row wins.
            let level = (gi / GRID_SHARDS) as u8;
            for index in won {
                let slot = &mut self.min_levels[index];
                *slot = (*slot).min(level);
            }
        }
    }

    /// Features assigned so far.
    pub(super) fn features(&self) -> usize {
        self.features
    }

    /// Assign consecutive scan chunks `(chunk, areas, base, rows)`: each
    /// `chunk` holds chunk-local indices, `areas` is parallel to it (empty
    /// unless the accumulator is on), and it covers rows `base..base + rows`. The per-row placement fans out
    /// over rows; the order-dependent contests and patch sums fan out over
    /// levels, each level still reading its rows in ascending order, so
    /// tie-breaks and the dither are those of a serial pass.
    ///
    /// # Errors
    ///
    /// A row of a kind the footers did not declare, or outside its row
    /// group's bounds: the streamed path cannot fall back once rows are
    /// folded. The first such row in row order is the one reported. Also
    /// `BudgetExceeded` once the state outgrows `budget`, checked before
    /// [`BUDGET_CHECK_ENTRIES`] more entries can open.
    pub(super) fn push_batch(
        &mut self,
        chunks: &[ChunkRef<'_>],
        budget: &MemoryBudget,
    ) -> Result<(), ConvertError> {
        let Some(&(_, _, last_base, last_rows)) = chunks.last() else {
            return Ok(());
        };
        // The row tables are reserved whole but fill as rows arrive, kept or
        // filtered out, so a batch that keeps none is checked too.
        self.require_fits(budget)?;
        let end = last_base + last_rows;
        self.min_levels.resize(end, super::stream::UNASSIGNED_LEVEL);
        if let Some(k) = &mut self.kinds {
            k.resize(end, FeatureKind::Point);
        }
        let t = std::time::Instant::now();
        // Each chunk writes its own slice of the row tables, in parallel.
        let first = chunks[0].2;
        let mut min_levels = std::mem::take(&mut self.min_levels);
        let mut kinds = self.kinds.take();
        let mut ml_rest = &mut min_levels[first..end];
        let mut kind_rest = kinds.as_mut().map(|k| &mut k[first..end]);
        let mut slices = Vec::with_capacity(chunks.len());
        for &(_, _, _, rows) in chunks {
            let (ml, rest) = std::mem::take(&mut ml_rest).split_at_mut(rows);
            ml_rest = rest;
            let kind = kind_rest.take().map(|k| {
                let (kind, rest) = k.split_at_mut(rows);
                kind_rest = Some(rest);
                kind
            });
            slices.push((ml, kind));
        }
        let placed: Vec<_> = chunks
            .par_iter()
            .zip(slices)
            .map(
                |(&(chunk, areas, base, _), (ml, mut kind))| -> Result<_, ConvertError> {
                    let mut out = Vec::with_capacity(chunk.len());
                    let mut counts = [0usize; 3];
                    for pos in 0..chunk.len() {
                        let mut row = chunk.row(pos);
                        let local = row.index;
                        row.index += base;
                        let level = self.place(row)?;
                        ml[local] = level;
                        if let Some(k) = kind.as_deref_mut() {
                            k[local] = row.kind;
                        }
                        counts[row.kind as usize] += 1;
                        let area = areas.get(pos).copied().unwrap_or(0.0);
                        out.push((row, area, level));
                    }
                    Ok((out, counts))
                },
            )
            .collect();
        self.min_levels = min_levels;
        self.kinds = kinds;
        let mut rows = Vec::with_capacity(placed.iter().flatten().map(|(o, _)| o.len()).sum());
        for p in placed {
            // In chunk order, so the first bad row in row order is reported.
            let (out, [points, lines, polygons]) = p?;
            self.kind_counts.0 += points;
            self.kind_counts.1 += lines;
            self.kind_counts.2 += polygons;
            rows.extend(out);
        }
        self.features += rows.len();
        self.timers[0] += t.elapsed();
        // One segment per row group, so closes still happen at group ends.
        let mut a = 0;
        while a < rows.len() {
            let t = std::time::Instant::now();
            self.advance(rows[a].0.index);
            self.timers[2] += t.elapsed();
            let group_end = self
                .evict
                .as_ref()
                .and_then(|e| e.ends.get(e.current).copied())
                .unwrap_or(usize::MAX);
            let b = a + rows[a..].partition_point(|(r, _, _)| r.index < group_end);
            // A row opens at most one entry a level.
            let step = (BUDGET_CHECK_ENTRIES / self.accs.len().max(1)).max(1);
            for part in rows[a..b].chunks(step) {
                self.assign_segment(part);
                self.check_estimate();
                self.require_fits(budget)?;
            }
            a = b;
        }
        Ok(())
    }

    /// The pure per-row part: the row's checks and the coarsest level it
    /// wins outright.
    fn place(&self, row: FeatureRow) -> Result<u8, ConvertError> {
        if !self.allowed.has(row.kind) {
            return Err(undeclared(row.index, row.kind));
        }
        if self
            .evict
            .as_ref()
            .is_some_and(|e| !e.contains_row(row.index, row.center))
        {
            return Err(outside_bounds(row.index));
        }
        debug_assert!(!row.sort_key.is_finite() && row.entry_level.is_none());
        let mut ml = self.finest;
        for li in 0..self.gsd_units.len() {
            match place_feature(row, &self.config, self.gsd_units[li], self.reprs[li]) {
                Placement::Skip => {}
                Placement::Wins => ml = ml.min(li as u8),
                // A polygon's level must be final before the accumulator
                // reads it; the gate rules this out.
                Placement::Cell(_) if row.kind == FeatureKind::Polygon => {
                    return Err(undeclared(row.index, row.kind));
                }
                Placement::Cell(_) => {}
            }
        }
        Ok(ml)
    }

    /// Run the cell contests and patch sums of `rows` (ascending, within one
    /// row group) on every level at once, then schedule what they opened.
    fn assign_segment(&mut self, rows: &[Placed]) {
        let config = &self.config;
        let dir = config.sort_direction;
        let any_acc = self.any_acc;
        let t = std::time::Instant::now();
        let evict = self.evict.as_ref();
        // The R-tree lookups run in the tasks; only the due-list pushes stay
        // serial.
        let (gsd_units, reprs) = (&self.gsd_units, &self.reprs);
        let lines = self.allowed.lines;
        let (cells, patches): (Vec<Opened>, Vec<Opened>) = rayon::join(
            || {
                // With thinning off every line wins its level outright.
                if !lines || config.line_thinning == 0.0 {
                    return Vec::new();
                }
                self.grids
                    .par_chunks_mut(GRID_SHARDS)
                    .enumerate()
                    .flat_map_iter(|(li, grids)| {
                        let level = li as u8;
                        let cs = gsd_units[li] * config.line_thinning;
                        // Each row is placed once, then contests in its shard.
                        let mut shards: [Vec<(CellKey, Incumbent)>; GRID_SHARDS] =
                            Default::default();
                        for &(row, _, _) in rows {
                            if row.kind != FeatureKind::Line {
                                continue;
                            }
                            if let Placement::Cell(key) =
                                place_feature(row, config, gsd_units[li], reprs[li])
                            {
                                let challenger = Incumbent {
                                    diag_sq: row.diag_sq,
                                    index: row.index,
                                };
                                shards[grid_shard(key)].push((key, challenger));
                            }
                        }
                        grids
                            .par_iter_mut()
                            .zip(shards)
                            .map(|(grid, contests)| {
                                let mut opened = Opened::default();
                                for (key, challenger) in contests {
                                    match grid.entry(key) {
                                        Entry::Occupied(mut slot) => {
                                            if challenger
                                                .priority(dir)
                                                .beats(&slot.get().priority(dir))
                                            {
                                                *slot.get_mut() = challenger;
                                            }
                                        }
                                        Entry::Vacant(slot) => {
                                            slot.insert(challenger);
                                            let (_, ix, iy) = key;
                                            let rect = grown_cell(ix, iy, cs);
                                            opened.push(evict, Due::cell(level, key), rect);
                                        }
                                    }
                                }
                                opened
                            })
                            .collect::<Vec<_>>()
                    })
                    .collect()
            },
            || {
                if !any_acc {
                    return Vec::new();
                }
                self.accs
                    .par_iter_mut()
                    .take(gsd_units.len())
                    .enumerate()
                    .map(|(li, acc)| {
                        let level = li as u8;
                        let mut opened = Opened::default();
                        let Some(w) = acc.patch_width() else {
                            return opened;
                        };
                        for &(row, area, ml) in rows {
                            if row.kind != FeatureKind::Polygon || usize::from(ml) <= li {
                                continue;
                            }
                            // The gate keeps every row index within a `CarrierRow`.
                            if let Some((ix, iy)) =
                                acc.add(row.index as CarrierRow, row.center, area)
                            {
                                let rect = grown_cell(ix, iy, w);
                                opened.push(evict, Due::patch(level, (ix, iy)), rect);
                            }
                        }
                        opened
                    })
                    .collect()
            },
        );
        self.timers[1] += t.elapsed();
        let t = std::time::Instant::now();
        self.live_cells += cells.iter().map(|o| o.count).sum::<usize>();
        self.live_patches += patches.iter().map(|o| o.count).sum::<usize>();
        if let Some(evict) = &mut self.evict {
            for (d, last) in cells.into_iter().chain(patches).flat_map(|o| o.due) {
                evict.schedule(d, last);
            }
        }
        self.timers[2] += t.elapsed();
        // Nothing closes inside a segment, so its end is its peak.
        self.peak_cells = self.peak_cells.max(self.live_cells);
        self.peak_patches = self.peak_patches.max(self.live_patches);
    }

    /// Fold the line grids' winners and close the accumulator.
    pub(super) fn finish(self, num_rows: usize) -> StreamAssigned {
        let Self {
            grids,
            accs,
            mut min_levels,
            kinds,
            features,
            kind_counts,
            evict,
            peak_cells,
            peak_patches,
            timers,
            ..
        } = self;
        log::debug!(
            "[profile] streamed assignment: place {:.2}s, levels {:.2}s, schedule {:.2}s",
            timers[0].as_secs_f64(),
            timers[1].as_secs_f64(),
            timers[2].as_secs_f64()
        );
        let mut memory = StreamMemory {
            cells: peak_cells,
            patches: peak_patches,
            eviction: evict.as_ref().map_or(0, Eviction::peak_bytes),
            ..StreamMemory::default()
        };
        memory.cell_maps = grid_bytes(&grids);
        for acc in &accs {
            memory.patch_maps += acc.patch_map_bytes().1;
        }
        min_levels.resize(num_rows, super::stream::UNASSIGNED_LEVEL);
        // `fold_wave_winners`: a row takes the coarsest level it wins.
        for (gi, grid) in grids.into_iter().enumerate() {
            let level = (gi / GRID_SHARDS) as u8;
            for inc in grid.into_values() {
                let slot = &mut min_levels[inc.index];
                if level < *slot {
                    *slot = level;
                }
            }
        }
        let kinds = kinds.map(|mut k| {
            k.resize(num_rows, FeatureKind::Point);
            k
        });
        let per_level: Vec<(Vec<CarrierRow>, Option<f64>)> =
            accs.into_iter().map(LevelAccumulator::finish).collect();
        let floored: Vec<f64> = per_level.iter().filter_map(|(_, z)| *z).collect();
        log_floored_zooms(&floored);
        memory.min_levels = min_levels.capacity() as u64;
        memory.kinds = kinds.as_ref().map_or(0, |k| k.capacity() as u64);
        memory.carriers = per_level
            .iter()
            .map(|(c, _)| (c.capacity() * std::mem::size_of::<CarrierRow>()) as u64)
            .sum();
        let carriers = per_level
            .into_iter()
            .map(|(c, _)| CarrierRows::Narrow(c))
            .collect();
        StreamAssigned {
            min_levels,
            kinds,
            carriers,
            features,
            kind_counts,
            memory,
        }
    }
}

/// Cell `(ix, iy)` of width `w`, grown by one cell on every side so float
/// rounding in `floor(c / w)` can never place a row outside it.
///
/// Covers everything when the key cannot be mapped back exactly: an index
/// past 2^52 (a saturated `floor(c / w) as i64`, or one `f64` cannot
/// hold), or a non-finite result. Such a cell then stays open to the end.
fn grown_cell(ix: i64, iy: i64, w: f64) -> [f64; 4] {
    const EXACT: u64 = EXACT_INDEX as u64;
    let (x, y) = (ix as f64 * w, iy as f64 * w);
    let rect = [x - w, y - w, x + 2.0 * w, y + 2.0 * w];
    if ix.unsigned_abs() >= EXACT
        || iy.unsigned_abs() >= EXACT
        || !rect.iter().all(|v| v.is_finite())
    {
        return [f64::MIN, f64::MIN, f64::MAX, f64::MAX];
    }
    rect
}

// Both are corrupt-input errors (`ErrorKind::Runtime`): the footers
// contradict the rows, and rows already folded cannot move to the table path.
fn outside_bounds(row: usize) -> ConvertError {
    ConvertError::Io(std::io::Error::new(
        std::io::ErrorKind::InvalidData,
        format!(
            "row {row}'s bbox centre lies outside its row group's footer bounds: the \
             input's bbox covering statistics do not match its rows. Rewrite the input with \
             `gpio add bbox --force <input> <output>` to recompute them"
        ),
    ))
}

fn undeclared(row: usize, kind: FeatureKind) -> ConvertError {
    ConvertError::Io(std::io::Error::new(
        std::io::ErrorKind::InvalidData,
        format!(
            "row {row} is a {kind:?}, but the input's GeoParquet metadata declares \
             `geometry_types` without it. Fix the `geo` metadata so `geometry_types` lists \
             every kind the file holds (an empty list allows any kind)"
        ),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn eligible() -> ConvertOptions {
        ConvertOptions {
            coalesce_lines: false,
            ..ConvertOptions::pre_964()
        }
    }

    fn gate(options: &ConvertOptions, declared: Option<KindSet>) -> Result<KindSet, &'static str> {
        stream_path(&StreamGate {
            options,
            declared,
            size_fallback_ranking: true,
            accumulate_columns: false,
            shared_nodes: false,
            level_reprs: &[],
            line_widths: vec![],
            patch_widths: vec![],
            bounded_profile: false,
        })
    }

    const BOTH: KindSet = KindSet {
        polygons: true,
        lines: true,
    };
    const LINES: KindSet = KindSet {
        polygons: false,
        lines: true,
    };
    const POLYS: KindSet = KindSet {
        polygons: true,
        lines: false,
    };

    /// A footer whose bounds do not contain a row's centre stops the run:
    /// evicting on it could close a cell a later row still contests.
    #[test]
    fn rows_outside_their_footer_bounds_stop_the_run() {
        use super::super::assign::AssignFeature;
        let options = eligible();
        let specs = options.levels.resolve(options.gsd_base).unwrap();
        let reprs = super::super::convert::level_representations(&specs, &options.representation);
        let line = |x: f64| AssignFeature {
            index: 0,
            bbox: [x, x, x + 10.0, x + 10.0],
            kind: FeatureKind::Line,
            sort_key: None,
            entry_level: None,
        };
        let spans = [GroupSpan {
            rows: 1,
            bounds: Some([0.0, 0.0, 20.0, 20.0]),
        }];
        let push = |x: f64| {
            let mut a = StreamAssigner::new(BOTH, &options, &specs, &reprs, (1, &spans));
            assert!(a.evicts());
            a.push_batch(
                &[(&[line(x)].iter().collect(), &[], 0, 1)],
                &MemoryBudget::with_available(None),
            )
        };
        assert!(push(1.0).is_ok());
        let err = push(500.0).unwrap_err().to_string();
        assert!(err.contains("outside its row group"), "{err}");
    }

    #[test]
    fn a_due_entry_is_24_bytes() {
        assert_eq!(std::mem::size_of::<Due>(), 24);
    }

    #[test]
    fn declared_kinds_accept_polygons_and_lines_only() {
        let types = |t: &[&str]| Some(t.iter().map(|s| (*s).to_string()).collect::<Vec<_>>());
        assert_eq!(
            declared_kinds([
                types(&["MultiPolygon", "Polygon Z"]),
                types(&["LineString"])
            ]),
            Some(BOTH)
        );
        assert_eq!(declared_kinds([types(&["Polygon"])]), Some(POLYS));
        assert_eq!(declared_kinds([types(&["Polygon", "Point"])]), None);
        assert_eq!(declared_kinds([types(&["GeometryCollection"])]), None);
        assert_eq!(declared_kinds([types(&[])]), None, "unknown kinds");
        assert_eq!(
            declared_kinds([types(&["Polygon"]), None]),
            None,
            "a part declares none"
        );
    }

    /// The schedule reports its due lists' largest simultaneous capacity,
    /// and holds nothing for the final group, which `finish` closes.
    #[test]
    fn the_schedule_reports_its_peak_capacity() {
        let far = |g: usize| {
            let x = 100.0 * g as f64;
            Some([x, 0.0, x + 1.0, 1.0])
        };
        let mut e = Eviction::new(&spans(3, far), 3 * ROWS).unwrap();
        let empty = e.live_bytes();
        assert_eq!(e.peak_bytes(), empty);
        for i in 0..100 {
            e.schedule(Due::patch(0, (i, 0)), 0);
            e.schedule(Due::patch(0, (i, 1)), 1);
            e.schedule(Due::patch(0, (i, 2)), 2);
        }
        let (cap0, cap1) = (e.due[0].capacity(), e.due[1].capacity());
        assert!(e.due[2].is_empty(), "the final group needs no schedule");
        let peak = empty + ((cap0 + cap1) * std::mem::size_of::<Due>()) as u64;
        assert_eq!((e.live_bytes(), e.peak_bytes()), (peak, peak));
        assert_eq!(e.take_due(0).len(), 100);
        let left = empty + (cap1 * std::mem::size_of::<Due>()) as u64;
        assert_eq!((e.live_bytes(), e.peak_bytes()), (left, peak));
    }

    /// A filter that keeps no row still fills the row tables, so they stop
    /// the run at the budget on their own.
    #[test]
    fn row_tables_past_the_budget_stop_a_run_that_keeps_no_row() {
        const HUGE: usize = 8 << 20;
        let options = eligible();
        let specs = options.levels.resolve(options.gsd_base).unwrap();
        let reprs = super::super::convert::level_representations(&specs, &options.representation);
        let run = |available| {
            let shape = (HUGE, &[][..]);
            let mut a = StreamAssigner::new(LINES, &options, &specs, &reprs, shape);
            let budget = MemoryBudget::with_available(Some(available));
            a.push_batch(&[(&FeatureTable::new(), &[], 0, 1)], &budget)
        };
        assert!(run(1 << 30).is_ok());
        assert!(matches!(
            run(1 << 20),
            Err(ConvertError::BudgetExceeded { .. })
        ));
    }

    /// Row groups that are listed but carry no bounds keep the eviction off,
    /// and the winners are those of a run that knows no row groups.
    #[test]
    fn unbounded_row_groups_never_evict() {
        use super::super::assign::AssignFeature;
        let options = ConvertOptions {
            levels: super::super::convert::LevelPlan::Gsds(vec![100.0, 50.0, 10.0]),
            ..eligible()
        };
        let specs = options.levels.resolve(options.gsd_base).unwrap();
        let reprs = super::super::convert::level_representations(&specs, &options.representation);
        let feats: Vec<AssignFeature> = (0..2 * ROWS)
            .map(|i| {
                let (x, size) = ((i * 7 % 500) as f64 * 40.0, 10.0 * (1 + i % 90) as f64);
                AssignFeature {
                    index: i,
                    bbox: [x, x, x + size, x + size],
                    kind: FeatureKind::Line,
                    sort_key: None,
                    entry_level: None,
                }
            })
            .collect();
        let run = |spans: &[GroupSpan]| {
            let shape = (2 * ROWS, spans);
            let mut a = StreamAssigner::new(LINES, &options, &specs, &reprs, shape);
            assert!(!a.evicts());
            a.push_batch(
                &[(&feats.iter().collect(), &[], 0, 2 * ROWS)],
                &MemoryBudget::with_available(None),
            )
            .unwrap();
            let out = a.finish(2 * ROWS);
            assert_eq!(out.memory.eviction, 0);
            assert!(out.memory.cells > 0, "the lines must contest cells");
            out.min_levels
        };
        assert_eq!(run(&spans(2, |_| None)), run(&[]));
    }

    /// Groups that all overlap give up the search for a cell's last group
    /// past the cap, and keep the cell to the end.
    #[test]
    fn a_cell_that_meets_too_many_groups_stays_to_the_end() {
        let unit = |_| Some([0.0, 0.0, 1.0, 1.0]);
        let far =
            |g: usize| Some([[0.0, 0.0, 1.0, 1.0], [90.0, 90.0, 91.0, 91.0]][usize::from(g > 9)]);
        let expiry = |spans: Vec<GroupSpan>| {
            let rows = spans.iter().map(|s| s.rows).sum();
            let e = Eviction::new(&spans, rows).unwrap();
            e.expiry_at(0, [0.0, 0.0, 1.0, 1.0])
        };
        assert_eq!(expiry(spans(50, far)), 9);
        assert_eq!(expiry(spans(2 * Eviction::NEIGHBOURS, unit)), 127);
    }

    /// Only a run that keeps carriers is held to the `u32` row limit.
    #[test]
    fn the_carrier_row_limit_spares_line_only_input() {
        let huge = |declared| {
            let x = |g: usize| 10.0 * g as f64;
            let spans: Vec<GroupSpan> = (0..5)
                .map(|g| GroupSpan {
                    rows: 1 << 30,
                    bounds: Some([x(g), 0.0, x(g) + 1.0, 1.0]),
                })
                .collect();
            decide(declared, spans, false)
        };
        assert!(matches!(huge(LINES), AssignPath::Streamed { .. }));
        assert!(matches!(huge(POLYS), AssignPath::Table(_)));
    }

    /// The path for `declared` kinds over `spans`, with one coarse level
    /// whose line cells and patches are 1 unit wide.
    fn decide(declared: KindSet, spans: Vec<GroupSpan>, bounded_profile: bool) -> AssignPath {
        decide_at(declared, spans, bounded_profile, 1.0)
    }

    /// [`decide`] with line cells and patches `width` units wide.
    fn decide_at(
        declared: KindSet,
        spans: Vec<GroupSpan>,
        bounded_profile: bool,
        width: f64,
    ) -> AssignPath {
        let options = eligible();
        let gate = StreamGate {
            options: &options,
            declared: Some(declared),
            size_fallback_ranking: true,
            accumulate_columns: false,
            shared_nodes: false,
            level_reprs: &[],
            line_widths: vec![width],
            patch_widths: vec![width],
            bounded_profile,
        };
        let rows = spans.iter().map(|s| s.rows as u64).sum();
        AssignPath::decide(&gate, rows, spans)
    }

    const ROWS: usize = 1000;

    /// `groups` groups of [`ROWS`] rows; `bounds(g)` gives each group's bounds.
    fn spans(groups: usize, bounds: impl Fn(usize) -> Option<[f64; 4]>) -> Vec<GroupSpan> {
        (0..groups)
            .map(|g| GroupSpan {
                rows: ROWS,
                bounds: bounds(g),
            })
            .collect()
    }

    /// `spans` at a million rows a group, so maps that stay open are far
    /// past [`SMALL_MAPS`].
    fn big(spans: Vec<GroupSpan>) -> Vec<GroupSpan> {
        spans
            .into_iter()
            .map(|s| GroupSpan {
                rows: 1_000_000,
                ..s
            })
            .collect()
    }

    /// #928: a large line input streams only when the footers give the
    /// eviction bounds; unevicted line grids would outgrow the table path.
    #[test]
    fn lines_without_footer_bounds_take_the_table_path() {
        let unit = |_| Some([0.0, 0.0, 1.0, 1.0]);
        assert!(matches!(
            decide(BOTH, big(spans(1, |_| None)), false),
            AssignPath::Table(_)
        ));
        // With line thinning off (no cell width) there are no grids to grow.
        assert!(matches!(
            decide_at(LINES, big(spans(1, |_| None)), false, 0.0),
            AssignPath::Streamed { map_bytes: 0, .. }
        ));
        // 25 predicted cells (the grown bounds span 2 cells a side, plus the
        // 3 an entry's grown cell reaches) over 1000 rows: 5 + 2 + 2 for the patches.
        assert!(matches!(
            decide(BOTH, spans(1, unit), false),
            AssignPath::Streamed {
                bytes_per_row: 9,
                ..
            }
        ));
        // Polygons stream either way, priced by whether their maps evict.
        assert!(matches!(
            decide(POLYS, spans(1, |_| None), false),
            AssignPath::Streamed {
                bytes_per_row: 13,
                ..
            }
        ));
        assert!(matches!(
            decide(POLYS, spans(1, unit), false),
            AssignPath::Streamed {
                bytes_per_row: 7,
                ..
            }
        ));
    }

    /// #928 review: footer bounds that all overlap keep every group's cells
    /// live to the end, as no bounds would, so the table path runs; the same
    /// rows in disjoint, sorted groups stream.
    #[test]
    fn overlapping_footer_bounds_take_the_table_path() {
        let overlapping = |_| Some([0.0, 0.0, 1000.0, 1000.0]);
        let sorted = |g: usize| {
            let x = 10.0 * g as f64;
            Some([x, 0.0, x + 1.0, 1.0])
        };
        assert!(matches!(
            decide(LINES, big(spans(100, overlapping)), false),
            AssignPath::Table(_)
        ));
        assert!(matches!(
            decide(LINES, big(spans(100, sorted)), false),
            AssignPath::Streamed { .. }
        ));
        // Polygons hold the table path's own patch maps, except under
        // `--profile bounded`, whose table path holds one level at a time.
        assert!(matches!(
            decide(POLYS, big(spans(100, overlapping)), false),
            AssignPath::Streamed { .. }
        ));
        assert!(matches!(
            decide(POLYS, big(spans(100, overlapping)), true),
            AssignPath::Table(_)
        ));
        assert!(matches!(
            decide(POLYS, big(spans(100, sorted)), true),
            AssignPath::Streamed { .. }
        ));
        // About 75 B/row predicted, as on NZ parcels, which hold 5.
        let partly = |g| if g < 70 { overlapping(g) } else { sorted(g) };
        assert!(matches!(
            decide(POLYS, big(spans(100, partly)), true),
            AssignPath::Streamed { .. }
        ));
    }

    /// #928 review: cell indices past 2^52 keep every cell open to the end
    /// (`grown_cell`), so disjoint, sorted groups that would evict at a
    /// coarser width are priced through EOF and take the table path.
    #[test]
    fn cells_past_exact_indices_are_priced_to_the_end() {
        let sorted = |g: usize| {
            let x = 1e7 + 10.0 * g as f64;
            Some([x, 1e7, x + 1.0, 1e7 + 1.0])
        };
        assert!(matches!(
            decide_at(LINES, big(spans(100, sorted)), false, 1.0),
            AssignPath::Streamed { .. }
        ));
        assert!(matches!(
            decide_at(LINES, big(spans(100, sorted)), false, 1e-9),
            AssignPath::Table(_)
        ));
    }

    #[test]
    fn the_eligible_config_streams() {
        assert_eq!(gate(&eligible(), Some(BOTH)), Ok(BOTH));
        // Coalescing only matters with lines.
        assert_eq!(gate(&ConvertOptions::default(), Some(POLYS)), Ok(POLYS));
    }

    #[test]
    fn each_gate_falls_back() {
        let base = eligible();
        let mut cases: Vec<(ConvertOptions, Option<KindSet>)> = vec![
            (base.clone(), None),
            (
                ConvertOptions {
                    cluster: true,
                    ..base.clone()
                },
                Some(BOTH),
            ),
            (
                ConvertOptions {
                    coalesce_lines: true,
                    ..base.clone()
                },
                Some(BOTH),
            ),
            (
                ConvertOptions {
                    entry_zoom: Some(super::super::ladder::EntryZoomSpec::new(
                        "rank",
                        super::super::ladder::EntryZoomKind::Explicit(vec![(1.0, 3)]),
                    )),
                    ..base.clone()
                },
                Some(POLYS),
            ),
        ];
        let mut thinned = base.clone();
        thinned.assign.polygon_thinning = 1.0;
        cases.push((thinned, Some(POLYS)));
        let mut budget_polys = base.clone();
        budget_polys.density.kinds.polygons = true;
        cases.push((budget_polys, Some(POLYS)));
        let mut budget_lines = base.clone();
        budget_lines.density.kinds.lines = true;
        cases.push((budget_lines, Some(BOTH)));
        for (i, (options, declared)) in cases.iter().enumerate() {
            assert!(gate(options, *declared).is_err(), "case {i} must fall back");
        }
        let with = |f: &dyn Fn(&mut StreamGate<'_>)| {
            let mut g = StreamGate {
                options: &base,
                declared: Some(BOTH),
                size_fallback_ranking: true,
                accumulate_columns: false,
                shared_nodes: false,
                level_reprs: &[],
                line_widths: vec![],
                patch_widths: vec![],
                bounded_profile: false,
            };
            f(&mut g);
            stream_path(&g)
        };
        assert!(
            with(&|g| g.size_fallback_ranking = false).is_err(),
            "ranked lines"
        );
        assert!(
            with(&|g| g.accumulate_columns = true).is_err(),
            "accumulate"
        );
        assert!(with(&|g| g.shared_nodes = true).is_err(), "shared nodes");
        assert!(
            with(&|g| g.level_reprs = &[Representation::Point]).is_err(),
            "point band"
        );
        // The ranking gate is about lines: polygons never contest a cell.
        assert!(with(&|g| {
            g.declared = Some(POLYS);
            g.size_fallback_ranking = false;
        })
        .is_ok());
    }
}
