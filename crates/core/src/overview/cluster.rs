//! Point clustering + attribute aggregation for overview levels (plan Q4/Q6).
//!
//! This is a **pure** stage layered on top of the final level assignment
//! (cell-winner + density budget). It answers, per level: *which present
//! point row represents each source point feature, how many features does
//! each present row represent (`point_count`), and what are the aggregated
//! attribute values of the features it absorbed?*
//!
//! # Model
//!
//! At each overview level `L` the cell-winner assignment keeps one winner
//! point per occupied grid cell; with clustering enabled the winner **absorbs**
//! the losers in its cell at that level instead of them simply vanishing:
//!
//! - Every source point feature is assigned exactly one representative among
//!   the rows *present* at `L` (`min_level <= L`): itself if present, else the
//!   best-priority present point feature in its level-`L` grid cell (the same
//!   cell size and `Priority` order the cell-winner stage used).
//! - `point_count` of a present row at level `L` = the number of source
//!   features it represents at that level (itself + absorbed). At the
//!   canonical (finest) level every cluster is a singleton (`point_count = 1`).
//! - Absorption is **per level, from source values**: a feature absorbed at
//!   level `L` may itself be a winner at finer level `L+1`, and each level's
//!   aggregates are computed over the full set of *source* features in the
//!   winner's cell at that level's grid — never from already-aggregated
//!   values, so `mean` is numerically exact at every level.
//!
//! Lines and polygons are unaffected (their rows carry `point_count = 1`).
//!
//! # Orphan cells (density-budget interaction)
//!
//! Without the Q2 density budget, every occupied point cell's winner is
//! present at the level it won, so every source point finds a representative
//! in its own cell. The budget, however, can *defer* a cell winner to a finer
//! level, leaving the cell with no present row ("orphan cell"). Orphan cells
//! are resolved deterministically: the cell's features attach to the present
//! point feature nearest (Euclidean) to the orphan cell's center, over every
//! present point of the level, found through an R-tree (ties broken by `Priority`, then input position). This keeps
//! the invariant *Σ `point_count` over a level's point rows = total source
//! point count* whenever the level has at least one point row.
//!
//! # DIVERGENCE FROM SUPERCLUSTER
//!
//! The winner keeps its **own geometry** (and its own values for every
//! non-accumulated column). Supercluster re-centers a cluster at the weighted
//! centroid of its members; we deliberately do not — keeping the winner's
//! geometry is deterministic, preserves a real feature location, and requires
//! no geometry rewrite at coarse levels.

use std::collections::HashMap;

// Only the docs name `AssignFeature` (its `index` is what the cluster tables
// key on); the code takes the column-major `FeatureTable`.
#[cfg(doc)]
use super::assign::AssignFeature;
use super::assign::{AssignConfig, CellKey, FeatureKind, FeatureTable, LevelCells, Representation};
use super::number::Number;
use arrow_schema::DataType;
use foldhash::fast::FixedState;
use hashbrown::hash_table::HashTable;
use rstar::primitives::GeomWithData;
use rstar::RTree;

/// Name of the mandatory cluster-size column written when clustering is
/// enabled (tippecanoe / supercluster convention).
pub const POINT_COUNT_COLUMN: &str = "point_count";

/// Numeric aggregation operators for `--accumulate-attribute` (Q6).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum AccumulateOp {
    /// Sum of the non-null values.
    Sum,
    /// Maximum of the non-null values.
    Max,
    /// Minimum of the non-null values.
    Min,
    /// Arithmetic mean of the non-null values (sum + count accumulated
    /// internally; exact per level, never a mean of means).
    Mean,
    /// Percent of a cell's area, in a pyramid's tables of H3 or A5 cells: a
    /// parent's is `sum(value * child area) / parent area`.
    PctCell,
}

impl AccumulateOp {
    /// Parse an operator name (case-insensitive): `sum`, `max`, `min`, `mean`,
    /// `pct_cell`.
    pub fn parse(s: &str) -> Option<Self> {
        match s.to_ascii_lowercase().as_str() {
            "sum" => Some(Self::Sum),
            "max" => Some(Self::Max),
            "min" => Some(Self::Min),
            "mean" => Some(Self::Mean),
            "pct_cell" => Some(Self::PctCell),
            _ => None,
        }
    }

    /// Canonical lower-case name (footer provenance / display).
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Sum => "sum",
            Self::Max => "max",
            Self::Min => "min",
            Self::Mean => "mean",
            Self::PctCell => "pct_cell",
        }
    }

    /// The type of a `source` column's aggregate: a sum of integers has 64
    /// bits, as it can pass a narrower type (#974).
    pub(super) fn output_type(self, source: &DataType) -> DataType {
        match self {
            Self::Sum if source.is_signed_integer() => DataType::Int64,
            Self::Sum if source.is_unsigned_integer() => DataType::UInt64,
            _ => source.clone(),
        }
    }
}

/// One `--accumulate-attribute col:op` request.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct AccumulateSpec {
    /// Numeric source column whose values are aggregated across a cluster.
    pub column: String,
    /// Aggregation operator.
    pub op: AccumulateOp,
}

impl AccumulateSpec {
    /// Aggregate `column` with `op`.
    pub fn new(column: impl Into<String>, op: AccumulateOp) -> Self {
        Self {
            column: column.into(),
            op,
        }
    }
}

/// A non-singleton cluster at one level, as a [`ClusterTable`] holds it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ClusterEntry<'a> {
    /// Number of source features this row represents at the level (>= 2;
    /// singleton winners are omitted from the table and default to 1).
    pub point_count: i64,
    /// Finalized aggregate per [`AccumulateSpec`], parallel to the spec list.
    /// `None` = no non-null contributor; the winner's own (null) value stands.
    pub aggregates: &'a [Option<Number>],
    /// Members per `--cluster-categories` slot (#827), as
    /// [`CategoryCounts::as_slice`] gives them; empty when the option is off.
    /// They sum to `point_count` when it is on.
    pub categories: &'a [(u32, i64)],
}

/// Per-category member counts: a sum of one per member, by category slot
/// (#827).
///
/// Sparse and sorted by slot, holding only non-zero counts. Counts are sums,
/// so [`merge`](Self::merge) is commutative and associative: any split of
/// the members (partitions, waves, shards, or H3/S2 parents for #332)
/// merges back to the same counts in any order.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CategoryCounts(Vec<(u32, i64)>);

impl CategoryCounts {
    /// Count one member in `slot`.
    pub fn add(&mut self, slot: u32) {
        self.add_n(slot, 1);
    }

    pub(crate) fn add_n(&mut self, slot: u32, n: i64) {
        match self.0.binary_search_by_key(&slot, |e| e.0) {
            Ok(i) => self.0[i].1 += n,
            Err(i) => self.0.insert(i, (slot, n)),
        }
    }

    /// Add every count of `other` into `self`.
    pub fn merge(&mut self, other: &Self) {
        for &(slot, n) in &other.0 {
            self.add_n(slot, n);
        }
    }

    /// Bytes the counts hold on the heap: their allocated capacity, spare
    /// slots included.
    pub(crate) fn heap_bytes(&self) -> u64 {
        (self.0.capacity() * std::mem::size_of::<(u32, i64)>()) as u64
    }

    /// `(slot, count)` pairs, ascending by slot, every count `>= 1`.
    pub fn as_slice(&self) -> &[(u32, i64)] {
        &self.0
    }

    /// Total members counted.
    pub fn total(&self) -> i64 {
        self.0.iter().map(|e| e.1).sum()
    }

    /// Rebuild from stored pairs, rejecting any that [`as_slice`](Self::as_slice)
    /// could not have produced (unsorted, repeated, or non-positive).
    pub fn from_pairs(pairs: Vec<(u32, i64)>) -> Option<Self> {
        let sorted = pairs.windows(2).all(|w| w[0].0 < w[1].0);
        (sorted && pairs.iter().all(|e| e.1 >= 1)).then_some(Self(pairs))
    }
}

/// Most distinct `--cluster-categories` values that get their own column
/// (#827); the rest count under [`OTHER_CATEGORY`]. Matches tippecanoe's
/// default `--tile-stats-values-limit`.
pub const MAX_CLUSTER_CATEGORIES: usize = 100;

/// Label of the category slot that counts every value past
/// [`MAX_CLUSTER_CATEGORIES`], nulls, and a literal `other` value.
pub const OTHER_CATEGORY: &str = "other";

/// Pick the category slots for `--cluster-categories` (#827).
///
/// `ids` is each feature's interned value (`null_id` for null), indexing
/// `values`. The `cap` most frequent values keep a slot each, in descending
/// frequency then ascending value, so the choice is deterministic. Every
/// other feature goes to a trailing [`OTHER_CATEGORY`] slot, which exists only
/// when some feature needs it. Returns each feature's slot and the slot
/// labels.
pub fn category_slots(
    ids: &[u32],
    values: &[String],
    cap: usize,
    null_id: u32,
) -> (Vec<u32>, Vec<String>) {
    let mut freq = vec![0u64; values.len()];
    for &id in ids.iter().filter(|&&id| id != null_id) {
        freq[id as usize] += 1;
    }
    let (slot_of, mut labels) = rank_categories(&freq, values, cap);
    let other = labels.len() as u32;
    let slots: Vec<u32> = ids
        .iter()
        .map(|&id| {
            if id == null_id {
                other
            } else {
                slot_of[id as usize]
            }
        })
        .collect();
    if slots.contains(&other) {
        labels.push(OTHER_CATEGORY.to_string());
    }
    (slots, labels)
}

/// The ranking [`category_slots`] applies, from each value's frequency:
/// each value's slot, and the labels of the ranked slots. A value past the
/// `cap`, or never seen, or a literal `other`, gets slot `labels.len()`, the
/// [`OTHER_CATEGORY`] slot, whose label the caller adds when it is used.
pub(crate) fn rank_categories(
    freq: &[u64],
    values: &[String],
    cap: usize,
) -> (Vec<u32>, Vec<String>) {
    let mut ranked: Vec<usize> = (0..values.len())
        .filter(|&id| freq[id] > 0 && values[id] != OTHER_CATEGORY)
        .collect();
    ranked.sort_by(|&a, &b| {
        freq[b]
            .cmp(&freq[a])
            .then_with(|| values[a].cmp(&values[b]))
    });
    ranked.truncate(cap);
    let other = ranked.len() as u32;
    let mut slot_of = vec![other; values.len()];
    for (slot, &id) in ranked.iter().enumerate() {
        slot_of[id] = slot as u32;
    }
    let labels = ranked.iter().map(|&id| values[id].clone()).collect();
    (slot_of, labels)
}

/// What [`build_cluster_tables_summing`] adds up over each cluster's members.
#[derive(Debug, Clone, Copy)]
pub struct ClusterSums<'a> {
    /// Per [`AccumulateSpec`], the per-feature source values (parallel to
    /// `features`; `None` = null).
    pub values: &'a [Vec<Option<Number>>],
    /// The operators, parallel to `values`.
    pub ops: &'a [AccumulateOp],
    /// Per feature, its `--cluster-categories` slot (#827), or `None` when
    /// the option is off.
    pub categories: Option<&'a [u32]>,
}

/// One level's non-singleton clusters, by ascending row.
///
/// In columns, 16 bytes a cluster without aggregates or categories (#980):
/// pass 2 writes each row once, so it holds the tables of every level.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ClusterTable {
    rows: Vec<usize>,
    point_counts: Vec<i64>,
    /// As many a cluster as there are specs.
    aggregates: Vec<Option<Number>>,
    /// Where each cluster's `categories` end; none past the last that has any.
    category_ends: Vec<usize>,
    categories: Vec<(u32, i64)>,
}

impl ClusterTable {
    /// Add the cluster of `row`, which no row before it may exceed.
    pub fn push(
        &mut self,
        row: usize,
        point_count: i64,
        aggregates: impl IntoIterator<Item = Option<Number>>,
        categories: &[(u32, i64)],
    ) {
        debug_assert!(self.rows.last().is_none_or(|&last| last <= row));
        if !categories.is_empty() {
            self.category_ends
                .resize(self.rows.len(), self.categories.len());
            self.categories.extend_from_slice(categories);
            self.category_ends.push(self.categories.len());
        }
        self.rows.push(row);
        self.point_counts.push(point_count);
        self.aggregates.extend(aggregates);
    }

    /// Number of clusters.
    pub fn len(&self) -> usize {
        self.rows.len()
    }

    /// Whether every row is a singleton.
    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    /// The cluster of `row`; `None` for a singleton.
    pub fn get(&self, row: usize) -> Option<ClusterEntry<'_>> {
        self.find(row, &mut 0).map(|slot| self.entry(slot))
    }

    /// Every cluster and its row, by ascending row.
    pub fn iter(&self) -> impl Iterator<Item = (usize, ClusterEntry<'_>)> {
        (0..self.len()).map(|slot| (self.rows[slot], self.entry(slot)))
    }

    /// Where the cluster of `row` is, the first if rows repeat. `cursor`
    /// starts at 0 and keeps the place, so that a call for the same row or a
    /// little later one is cheap; any order is allowed.
    pub(super) fn find(&self, row: usize, cursor: &mut usize) -> Option<usize> {
        if *cursor > 0 && self.rows[*cursor - 1] >= row {
            *cursor = 0;
        }
        let rest = &self.rows[*cursor..];
        let mut end = 1;
        while end < rest.len() && rest[end - 1] < row {
            end *= 2;
        }
        let start = end / 2;
        let end = end.min(rest.len());
        *cursor += start + rest[start..end].partition_point(|&r| r < row);
        (self.rows.get(*cursor) == Some(&row)).then_some(*cursor)
    }

    pub(super) fn entry(&self, slot: usize) -> ClusterEntry<'_> {
        let specs = self.aggregates.len() / self.rows.len();
        let categories = self.category_ends.get(slot).map_or(0..0, |&end| {
            slot.checked_sub(1).map_or(0, |s| self.category_ends[s])..end
        });
        ClusterEntry {
            point_count: self.point_counts[slot],
            aggregates: &self.aggregates[slot * specs..(slot + 1) * specs],
            categories: &self.categories[categories],
        }
    }
}

/// Per-level cluster tables, parallel to `level_gsds`.
///
/// Keyed by the winner's
/// [`AssignFeature::index`]. Only non-singleton clusters are stored (memory is
/// `O(actual clusters)`), and the canonical (finest) level's table is always
/// empty: every cluster there is a singleton and rows pass through verbatim
/// (spec §2.3).
///
/// The [`AssignFeature::index`] of every POINT feature must be unique. The
/// writer applies an entry to every row that carries its index, so a shared
/// index would stamp one cluster's `point_count` on several rows and break
/// the spec §12.1 sum invariant. [`verify_sum_invariant`] rejects a table
/// where a clustered row shares its index with another (#609).
pub type ClusterTables = Vec<ClusterTable>;

/// Per-cluster running aggregate state for one [`AccumulateSpec`].
#[derive(Debug, Clone, Copy)]
pub(crate) struct AggState {
    sum: f64,
    min: f64,
    max: f64,
    /// Non-null contributors.
    count: u64,
}

impl AggState {
    pub(crate) fn new() -> Self {
        Self {
            sum: 0.0,
            min: f64::INFINITY,
            max: f64::NEG_INFINITY,
            count: 0,
        }
    }

    pub(crate) fn add(&mut self, v: f64) {
        self.sum += v;
        self.min = self.min.min(v);
        self.max = self.max.max(v);
        self.count += 1;
    }

    /// Add `n` contributors whose mean is `v`, for a mean of means (#945).
    pub(crate) fn add_mean(&mut self, v: f64, n: u64) {
        if n > 0 {
            self.merge(&Self {
                sum: v * n as f64,
                min: v,
                max: v,
                count: n,
            });
        }
    }

    /// Rescale the sum: a percentage of one area as that of another (#945).
    pub(crate) fn scale(&mut self, factor: f64) {
        self.sum *= factor;
    }

    /// Fold another partial state in: the result is the state of both
    /// contributor sets, in either order.
    pub(crate) fn merge(&mut self, other: &Self) {
        self.sum += other.sum;
        self.min = self.min.min(other.min);
        self.max = self.max.max(other.max);
        self.count += other.count;
    }

    pub(crate) fn finalize(&self, op: AccumulateOp) -> Option<f64> {
        if self.count == 0 {
            return None;
        }
        Some(match op {
            AccumulateOp::Sum | AccumulateOp::PctCell => self.sum,
            AccumulateOp::Max => self.max,
            AccumulateOp::Min => self.min,
            // Rounding must not move the mean of equal values off them.
            AccumulateOp::Mean => match self.sum / self.count as f64 {
                mean if mean.is_nan() => mean,
                mean => mean.clamp(self.min, self.max),
            },
        })
    }
}

/// Build the per-level cluster tables from the **final** level assignment.
///
/// - `features`: the exact inputs given to the assignment engine (any kinds;
///   only [`FeatureKind::Point`] features participate in clustering).
/// - `min_levels`: final per-feature coarsest level, parallel to `features`
///   (after [`assign_levels`](super::assign::assign_levels) and any
///   [`apply_density_budget`](super::assign::apply_density_budget)).
/// - `level_gsds`: level GSDs in meters, coarse→fine, as used for assignment.
/// - `config`: the assignment configuration (point thinning factor
///   drives the grid; sort direction drives the priority order).
/// - `values`: per [`AccumulateSpec`], the per-feature source values
///   (parallel to `features`; `None` = null).
/// - `ops`: the operators, parallel to `values`.
pub fn build_cluster_tables(
    features: &FeatureTable,
    min_levels: &[u8],
    level_gsds: &[f64],
    config: &AssignConfig,
    values: &[Vec<Option<Number>>],
    ops: &[AccumulateOp],
) -> ClusterTables {
    build_cluster_tables_summing(
        features,
        min_levels,
        level_gsds,
        config,
        ClusterSums {
            values,
            ops,
            categories: None,
        },
    )
}

/// [`build_cluster_tables`], plus the per-category member counts of
/// [`ClusterSums::categories`] (#827).
pub fn build_cluster_tables_summing(
    features: &FeatureTable,
    min_levels: &[u8],
    level_gsds: &[f64],
    config: &AssignConfig,
    sums: ClusterSums<'_>,
) -> ClusterTables {
    debug_assert_eq!(features.len(), min_levels.len());
    debug_assert_eq!(sums.values.len(), sums.ops.len());

    let num_levels = level_gsds.len();
    let mut tables: ClusterTables = vec![ClusterTable::default(); num_levels];
    if !(0..features.len()).any(|p| features.kind(p) == FeatureKind::Point) {
        return tables;
    }

    // Thinning off (`--verbatim`, or `--point-thinning 0`) makes every cell
    // guard below fail, so no cluster table is built and every `point_count`
    // defaults to 1. That answer is CORRECT — with no thinning every point
    // survives at every level, so every cluster genuinely is a singleton — but
    // the run still appends the column and records `clustering.enabled: true`
    // in the footer, which overstates what happened. Say so rather than
    // leaving the caller to infer it from a column of 1s.
    if config.point_thinning == 0.0 {
        log::warn!(
            "--cluster with point thinning off: every point survives at every \
             level, so every cluster is a singleton and every point_count is 1. \
             The point_count column and the clustering provenance are still \
             written. Set --point-thinning above 0 to actually cluster."
        );
    }

    let exact = specs_past_f64(sums);

    // Non-canonical levels only: at the finest level every point is present,
    // every cluster is a singleton, and rows pass through verbatim.
    let coarse = level_gsds
        .iter()
        .zip(&mut tables)
        .take(num_levels.max(1) - 1);
    for (level, (&gsd_units, table)) in coarse.enumerate() {
        let cell_size = gsd_units * config.point_thinning;
        if cell_size <= 0.0 || cell_size.is_nan() {
            continue;
        }
        let cells = LevelCells {
            features,
            config,
            gsd_units,
            repr: Representation::Geometry,
        };
        *table = level_table(
            &cells,
            cell_size,
            |p| usize::from(min_levels[p]) <= level,
            sums,
            &exact,
        );
    }

    tables
}

/// Per spec, whether it adds up or picks integers that `f64` may round.
fn specs_past_f64(sums: ClusterSums<'_>) -> Vec<bool> {
    let largest = |(values, op): (&Vec<Option<Number>>, &AccumulateOp)| {
        let ints = values.iter().flatten().filter_map(|v| v.int());
        let sizes = ints.map(i128::unsigned_abs);
        match op {
            AccumulateOp::Sum => sizes.sum(),
            AccumulateOp::Max | AccumulateOp::Min => sizes.max().unwrap_or(0),
            AccumulateOp::Mean | AccumulateOp::PctCell => 0,
        }
    };
    let specs = sums.values.iter().zip(sums.ops);
    specs.map(|spec| largest(spec) > 1 << 53).collect()
}

/// The table of one level, whose rows are the points that are `present`.
fn level_table(
    cells: &LevelCells<'_>,
    cell_size: f64,
    present: impl Fn(usize) -> bool,
    sums: ClusterSums<'_>,
    exact: &[bool],
) -> ClusterTable {
    let features = cells.features;
    let points = || (0..features.len()).filter(|&p| features.kind(p) == FeatureKind::Point);

    // Best-priority PRESENT point feature per occupied grid cell.
    let mut winners: HashTable<usize> = HashTable::new();
    points()
        .filter(|&p| present(p))
        .for_each(|p| cells.contest(&mut winners, p));
    if winners.is_empty() {
        // No point row at this level at all (pathological: e.g. every
        // point deferred in a mixed dataset): nothing to attach counts to.
        return ClusterTable::default();
    }

    // Resolve orphan cells (density-budget deferrals): nearest present
    // feature through an R-tree of the present winners (see
    // `nearest_present`), deterministic. Before the sums, so that the tree is
    // gone by then.
    let mut adopted: HashMap<CellKey, usize> = HashMap::new();
    let mut index = None;
    for pos in points().filter(|&p| !present(p)) {
        if cells.holder(&winners, pos).is_none() {
            adopted.entry(cells.key(pos)).or_insert_with_key(|key| {
                let index = index.get_or_insert_with(|| PresentIndex::new(&winners, features));
                nearest_present((key.1, key.2), &winners, index, cells, cell_size)
            });
        }
    }
    drop(index);

    // One pass in position order. A cluster starts at its first absorbed
    // point (#980), so a present row that absorbs none costs nothing. The
    // winner counts at its own position, whichever comes first, so a sum of
    // floats has one order.
    let mut clusters = LevelClusters::new(sums, exact);
    for pos in points() {
        let winner = if present(pos) {
            pos
        } else {
            let held = cells.holder(&winners, pos);
            held.unwrap_or_else(|| adopted[&cells.key(pos)])
        };
        let slot = match clusters.slots.get(&winner) {
            Some(&slot) => slot,
            None if winner == pos => continue,
            None => clusters.start(winner, pos),
        };
        clusters.add(slot, pos);
    }
    drop((winners, adopted));
    clusters.finish(features)
}

/// The clusters of one level while their members are added.
struct LevelClusters<'a> {
    sums: ClusterSums<'a>,
    /// Slot of each winner that absorbed a point, by position.
    slots: HashMap<usize, usize, FixedState>,
    /// By slot, as are the rest.
    winners: Vec<usize>,
    point_counts: Vec<i64>,
    /// One an operator and slot.
    states: Vec<AggState>,
    /// The specs whose aggregate is taken from `ints`.
    exact: &'a [bool],
    /// Parallel to `states`; empty when no spec is `exact`.
    ints: Vec<i128>,
    /// Empty when the option is off.
    categories: Vec<CategoryCounts>,
}

impl<'a> LevelClusters<'a> {
    fn new(sums: ClusterSums<'a>, exact: &'a [bool]) -> Self {
        Self {
            sums,
            slots: HashMap::default(),
            winners: Vec::new(),
            point_counts: Vec::new(),
            states: Vec::new(),
            exact,
            ints: Vec::new(),
            categories: Vec::new(),
        }
    }

    /// Open the cluster of `winner`, which `pos` is the first to join.
    fn start(&mut self, winner: usize, pos: usize) -> usize {
        let slot = self.winners.len();
        self.slots.insert(winner, slot);
        self.winners.push(winner);
        self.point_counts.push(0);
        self.states
            .extend(self.sums.ops.iter().map(|_| AggState::new()));
        if self.exact.contains(&true) {
            self.ints.extend(self.sums.ops.iter().map(|op| match op {
                AccumulateOp::Max => i128::MIN,
                AccumulateOp::Min => i128::MAX,
                _ => 0,
            }));
        }
        if self.sums.categories.is_some() {
            self.categories.push(CategoryCounts::default());
        }
        if winner < pos {
            self.add(slot, winner);
        }
        slot
    }

    fn add(&mut self, slot: usize, pos: usize) {
        self.point_counts[slot] += 1;
        let specs = self.sums.ops.len();
        let states = &mut self.states[slot * specs..(slot + 1) * specs];
        for (s, (state, values)) in states.iter_mut().zip(self.sums.values).enumerate() {
            let Some(v) = values[pos] else { continue };
            state.add(v.as_f64());
            if let Some(v) = v.int().filter(|_| self.exact[s]) {
                let int = &mut self.ints[slot * specs + s];
                *int = match self.sums.ops[s] {
                    AccumulateOp::Max => v.max(*int),
                    AccumulateOp::Min => v.min(*int),
                    _ => v + *int,
                };
            }
        }
        if let Some(slots) = self.sums.categories {
            self.categories[slot].add(slots[pos]);
        }
    }

    fn finish(self, features: &FeatureTable) -> ClusterTable {
        let Self {
            sums,
            slots,
            winners,
            point_counts,
            states,
            exact,
            ints,
            categories,
        } = self;
        drop(slots);
        let mut order: Vec<usize> = (0..winners.len()).collect();
        order.sort_unstable_by_key(|&slot| (features.index(winners[slot]), winners[slot]));
        let specs = sums.ops.len();
        let mut table = ClusterTable::default();
        for slot in order {
            let aggregate = |s: usize| {
                let at = slot * specs + s;
                let rounded = states[at].finalize(sums.ops[s])?;
                Some(match exact[s] {
                    true => Number::from_int(ints[at]),
                    false => Number::Float(rounded),
                })
            };
            table.push(
                features.index(winners[slot]),
                point_counts[slot],
                (0..specs).map(aggregate),
                categories.get(slot).map_or(&[], CategoryCounts::as_slice),
            );
        }
        table
    }
}

/// Verify the strict §12.1 accounting / sum invariant over freshly built cluster tables.
///
/// At every level, every source point feature is counted in
/// exactly one point row of that level, so `Σ point_count` over a level's
/// point rows equals the total source point count exactly — under any drop
/// mechanism (cell-winner thinning, density budget, their interactions).
/// Two present point rows sharing an [`AssignFeature::index`] at a level are
/// a violation too: the writer applies an entry to every row carrying its
/// index, so the rows would repeat one cluster's `point_count`.
///
/// Also asserts the derived producer obligation: a clustered level MUST NOT
/// thin its points to zero while the source contains points — there must be
/// a surviving point row to absorb the re-assignments.
///
/// Inputs are the exact arguments/results of [`build_cluster_tables`]
/// (`min_levels` parallel to `features`). Returns a human-readable violation
/// description; callers surface it as a conversion error.
///
/// # Errors
///
/// Returns a human-readable description of the first violation found.
pub fn verify_sum_invariant(
    features: &FeatureTable,
    min_levels: &[u8],
    tables: &ClusterTables,
) -> Result<(), String> {
    debug_assert_eq!(features.len(), min_levels.len());
    let total: i64 = (0..features.len())
        .filter(|&p| features.kind(p) == FeatureKind::Point)
        .count() as i64;
    if total == 0 {
        return Ok(()); // no source points: nothing to account for
    }
    // #827: categories are on iff any entry carries them.
    let categories_on = tables.iter().any(|t| !t.categories.is_empty());
    for (level, table) in tables.iter().enumerate() {
        let mut sum = 0i64;
        let mut point_rows = 0usize;
        // The clusters seen at this level, to reject a present point that
        // shares its index with one of them (#609). Two singletons that share
        // an index are fine: each row writes point_count 1.
        let mut seen = vec![false; table.len()];
        let mut cursor = 0;
        for (pos, &ml) in min_levels.iter().enumerate() {
            if features.kind(pos) != FeatureKind::Point || ml as usize > level {
                continue;
            }
            let f_index = features.index(pos);
            point_rows += 1;
            match table.find(f_index, &mut cursor) {
                Some(slot) => {
                    let e = table.entry(slot);
                    if std::mem::replace(&mut seen[slot], true) {
                        return Err(format!(
                            "clustered level {level}: two present point rows \
                             share feature index {}; cluster tables are keyed \
                             by index, so each row would carry the same \
                             point_count (point feature indices must be unique)",
                            f_index
                        ));
                    }
                    let cats: i64 = e.categories.iter().map(|c| c.1).sum();
                    if categories_on && cats != e.point_count {
                        return Err(format!(
                            "clustered level {level}: feature index {f_index} has \
                             point_count {} but its category counts sum to {cats}",
                            e.point_count
                        ));
                    }
                    sum += e.point_count;
                }
                None => sum += 1,
            }
        }
        if point_rows == 0 {
            return Err(format!(
                "clustered level {level} has no surviving point row to absorb \
                 {total} source points (spec §12.1: a clustered level cannot \
                 thin points to zero while the source contains points)"
            ));
        }
        if sum != total {
            return Err(format!(
                "clustered level {level}: sum(point_count) over point rows = \
                 {sum}, expected the source point count {total} (spec §12.1 \
                 sum invariant)"
            ));
        }
    }
    Ok(())
}

/// The present cell winners with finite centers, in an R-tree, for
/// [`nearest_present`]. Built once per level, and only when the level has
/// orphan cells.
struct PresentIndex {
    tree: RTree<GeomWithData<[f64; 2], usize>>,
}

impl PresentIndex {
    fn new(winners: &HashTable<usize>, features: &FeatureTable) -> Self {
        let points = winners
            .iter()
            .filter_map(|&w| {
                let (x, y) = features.center(w);
                (x.is_finite() && y.is_finite()).then(|| GeomWithData::new([x, y], w))
            })
            .collect();
        Self {
            tree: RTree::bulk_load(points),
        }
    }
}

/// Deterministic nearest present point feature to the center of `cell_key`.
///
/// The rule: over EVERY present cell winner, the smallest squared Euclidean
/// distance from the feature's center to the orphan cell's center wins;
/// exact ties fall back to the cell-winner
/// [`Priority`](super::assign::Priority) order, and a full `Priority` tie
/// (only possible when two features share an `index`) to the smaller
/// position. A NaN distance (a NaN center, reachable only through the
/// public API) counts as infinitely far. The comparison is therefore a strict
/// total order, and the answer does not depend on `HashMap` iteration order.
///
/// # An R-tree
///
/// The answer comes from `index`: the nearest winner, and every winner at
/// exactly that squared distance, which then go through the tie-break
/// above. rstar's squared distance is the same `dx*dx + dy*dy` in `f64`, so
/// it ranks exactly as a scan of the winners does, in `O(log |present|)`.
///
/// The tree holds only winners with finite centers. Where it has no finite
/// distance to offer (a non-finite orphan center, no winner with a finite
/// one, or a best distance that overflowed, with coordinates near `1e300`),
/// every winner is infinitely far, so the tie-break alone decides.
///
/// # Saturated keys (#611)
///
/// Every point more than about `9.2e18` cells from the origin shares the
/// saturated cell, and an orphan in that cell is measured from the saturated
/// cell's center, not from its points, so the representative chosen for it
/// has no spatial meaning; it only keeps the point counted (§12.1).
fn nearest_present(
    cell_key: (i64, i64),
    winners: &HashTable<usize>,
    index: &PresentIndex,
    cells: &LevelCells<'_>,
    cell_size: f64,
) -> usize {
    let dir = cells.config.sort_direction;
    let preferred = |a: usize, b: usize| {
        let (pa, pb) = (
            cells.features.priority(a, dir),
            cells.features.priority(b, dir),
        );
        if pb.beats(&pa) || (!pa.beats(&pb) && b < a) {
            b
        } else {
            a
        }
    };
    let center = [
        (cell_key.0 as f64 + 0.5) * cell_size,
        (cell_key.1 as f64 + 0.5) * cell_size,
    ];
    let finite = center.iter().all(|c| c.is_finite());
    let mut nearest = finite
        .then(|| index.tree.nearest_neighbor_iter_with_distance_2(&center))
        .into_iter()
        .flatten();
    match nearest.next() {
        Some((first, d0)) if d0.is_finite() => nearest
            .take_while(|&(_, d)| d <= d0)
            .fold(first.data, |best, (w, _)| preferred(best, w.data)),
        _ => (winners.iter().copied().reduce(preferred)).expect("present is non-empty"),
    }
}

#[cfg(test)]
mod tests {
    use super::super::assign::AssignFeature;

    /// Array-of-structs fixture → the column-major table the engine takes
    /// (#543). Tests build small `Vec<AssignFeature>`/array fixtures; the
    /// pipeline fills a [`FeatureTable`] directly from the scan, so this
    /// conversion exists only here.
    fn table(feats: &[AssignFeature]) -> FeatureTable {
        feats.iter().collect()
    }
    use super::*;

    fn floats<const N: usize>(values: [Option<f64>; N]) -> Vec<Option<Number>> {
        values.map(|v| v.map(Number::Float)).to_vec()
    }

    /// [`nearest_present`] through a freshly built index, as
    /// [`level_table`] calls it.
    fn nearest_present_indexed(
        cell_key: (i64, i64),
        present: &HashMap<(i64, i64), usize>,
        features: &FeatureTable,
        sort_direction: SortDirection,
        cell_size: f64,
    ) -> usize {
        let mut winners = HashTable::new();
        for &pos in present.values() {
            winners.insert_unique(pos as u64, pos, |&p| p as u64);
        }
        let config = AssignConfig {
            sort_direction,
            ..AssignConfig::default()
        };
        let cells = LevelCells {
            features,
            config: &config,
            gsd_units: cell_size,
            repr: Representation::Geometry,
        };
        let index = PresentIndex::new(&winners, features);
        nearest_present(cell_key, &winners, &index, &cells, cell_size)
    }
    use crate::overview::assign::{assign_levels, Priority, SortDirection};
    use proptest::prelude::*;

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

    /// Sum of `point_count` over a level's PRESENT point rows (singletons = 1).
    fn level_count_sum(
        features: &[AssignFeature],
        min_levels: &[u8],
        table: &ClusterTable,
        level: u8,
    ) -> i64 {
        features
            .iter()
            .zip(min_levels)
            .filter(|(f, &ml)| f.kind == FeatureKind::Point && ml <= level)
            .map(|(f, _)| table.get(f.index).map_or(1, |e| e.point_count))
            .sum()
    }

    #[test]
    fn accumulate_op_parse_and_names() {
        assert_eq!(AccumulateOp::parse("sum"), Some(AccumulateOp::Sum));
        assert_eq!(AccumulateOp::parse("MAX"), Some(AccumulateOp::Max));
        assert_eq!(AccumulateOp::parse("Min"), Some(AccumulateOp::Min));
        assert_eq!(AccumulateOp::parse("mean"), Some(AccumulateOp::Mean));
        assert_eq!(AccumulateOp::parse("median"), None);
        assert_eq!(AccumulateOp::Mean.as_str(), "mean");
    }

    /// 10 points in 2 far-apart clumps (6 + 4) with one coarse level whose
    /// point cell swallows each clump whole: the two winners get `point_count`
    /// 6 and 4, and the canonical table is empty (all singletons).
    #[test]
    fn ten_points_two_cells_counts_six_and_four() {
        // Level 0: gsd(2) ≈ 9784 m; point cell = 4·gsd ≈ 39 km. Clump A at
        // origin (spread 1 km), clump B at x = 10_000 km.
        let mut feats: Vec<AssignFeature> = Vec::new();
        for i in 0..6 {
            feats.push(point(i, i as f64 * 200.0, 0.0));
        }
        for j in 0..4 {
            feats.push(point(6 + j, 1.0e7 + j as f64 * 200.0, 0.0));
        }
        let gsds = [gsd(2), gsd(10)];
        let cfg = AssignConfig::default();
        let assignment = assign_levels(&table(&feats), &gsds, &cfg);
        let min_levels = assignment.min_levels;

        let tables = build_cluster_tables(&table(&feats), &min_levels, &gsds, &cfg, &[], &[]);
        assert_eq!(tables.len(), 2);

        // Exactly two present rows at level 0, with counts {6, 4}.
        let present0: Vec<usize> = (0..feats.len()).filter(|&i| min_levels[i] == 0).collect();
        assert_eq!(present0.len(), 2, "one winner per clump at level 0");
        let mut counts: Vec<i64> = present0
            .iter()
            .map(|&i| tables[0].get(feats[i].index).map_or(1, |e| e.point_count))
            .collect();
        counts.sort_unstable();
        assert_eq!(counts, vec![4, 6]);

        // Sum over level-0 point rows == total source point count.
        assert_eq!(level_count_sum(&feats, &min_levels, &tables[0], 0), 10);
        // Canonical table empty; per-row counts default to 1; sum still 10.
        assert!(tables[1].is_empty(), "canonical level has no clusters");
        assert_eq!(level_count_sum(&feats, &min_levels, &tables[1], 1), 10);
    }

    #[test]
    fn aggregation_ops_including_nulls() {
        // One cluster of 4 points at level 0 (all within one coarse cell).
        // Values: 10, 30, null, 20 → sum 60, max 30, min 10, mean 20.
        let feats: Vec<AssignFeature> = (0..4).map(|i| point(i, i as f64 * 100.0, 0.0)).collect();
        let gsds = [gsd(2), gsd(10)];
        let cfg = AssignConfig::default();
        let assignment = assign_levels(&table(&feats), &gsds, &cfg);
        let min_levels = assignment.min_levels;

        let vals = vec![floats([Some(10.0), Some(30.0), None, Some(20.0)]); 4];
        let ops = [
            AccumulateOp::Sum,
            AccumulateOp::Max,
            AccumulateOp::Min,
            AccumulateOp::Mean,
        ];
        let tables = build_cluster_tables(&table(&feats), &min_levels, &gsds, &cfg, &vals, &ops);

        assert_eq!(tables[0].len(), 1, "one cluster at level 0");
        let entry = tables[0].iter().next().unwrap().1;
        assert_eq!(entry.point_count, 4);
        assert_eq!(
            entry.aggregates,
            floats([Some(60.0), Some(30.0), Some(10.0), Some(20.0)])
        );
    }

    /// #428: what the accumulate path does with the two kinds of "not an
    /// ordinary number". A NaN is skipped — it would poison every aggregate
    /// it touched and it is nodata far more often than a value — so it does
    /// not even count as a contributor. An infinity is a real summand: the
    /// canonical level copies the source value verbatim, so dropping it at
    /// the coarse levels would make the pyramid contradict itself (`max` over
    /// `{1.0, +inf}` reporting `1.0` up top and `inf` at the bottom).
    ///
    /// The NaN is filed under `None` upstream, by
    /// `convert::extract_numbers`; this pins what the aggregation then
    /// makes of `{None, 1.0, +inf}`.
    #[test]
    fn nan_is_skipped_but_infinity_aggregates() {
        let feats: Vec<AssignFeature> = (0..3).map(|i| point(i, i as f64 * 100.0, 0.0)).collect();
        let gsds = [gsd(2), gsd(10)];
        let cfg = AssignConfig::default();
        let assignment = assign_levels(&table(&feats), &gsds, &cfg);
        let min_levels = assignment.min_levels;

        // Specs 0..3 read the source column {NaN, 1.0, +inf} as the extractor
        // hands it over; spec 4 is an all-finite {NaN, 1.0, 3.0} whose mean
        // pins the contributor COUNT, which `inf / n` cannot distinguish.
        let mut vals = vec![floats([None, Some(1.0), Some(f64::INFINITY)]); 4];
        vals.push(floats([None, Some(1.0), Some(3.0)]));
        let ops = [
            AccumulateOp::Sum,
            AccumulateOp::Max,
            AccumulateOp::Min,
            AccumulateOp::Mean,
            AccumulateOp::Mean,
        ];
        let tables = build_cluster_tables(&table(&feats), &min_levels, &gsds, &cfg, &vals, &ops);

        assert_eq!(tables[0].len(), 1, "one cluster at level 0");
        let entry = tables[0].iter().next().unwrap().1;
        assert_eq!(
            entry.point_count, 3,
            "point_count counts ROWS, NaN value or not"
        );
        assert_eq!(
            entry.aggregates,
            floats([
                Some(f64::INFINITY), // sum: 1.0 + inf, the NaN contributes nothing
                Some(f64::INFINITY), // max
                Some(1.0),           // min: inf loses to the real value
                Some(f64::INFINITY), // mean
                Some(2.0),           // mean over 2 contributors, not 4/3 over 3
            ]),
            "the NaN is not a contributor (count = 2), the infinity is"
        );
    }

    #[test]
    fn all_null_values_yield_none_aggregate() {
        let feats: Vec<AssignFeature> = (0..3).map(|i| point(i, i as f64 * 100.0, 0.0)).collect();
        let gsds = [gsd(2), gsd(10)];
        let cfg = AssignConfig::default();
        let assignment = assign_levels(&table(&feats), &gsds, &cfg);
        let min_levels = assignment.min_levels;
        let vals = vec![vec![None, None, None]];
        let tables = build_cluster_tables(
            &table(&feats),
            &min_levels,
            &gsds,
            &cfg,
            &vals,
            &[AccumulateOp::Sum],
        );
        let entry = tables[0].iter().next().unwrap().1;
        assert_eq!(entry.point_count, 3);
        assert_eq!(entry.aggregates, [None]);
    }

    /// Mean is exact per level (computed from source values, not a mean of
    /// per-cluster means): two sub-clusters of unequal size merging at the
    /// coarse level must yield the true source mean, not the mean-of-means.
    #[test]
    fn mean_is_exact_across_levels_not_mean_of_means() {
        // Level 1 grid (gsd(6)·4 ≈ 2446 m cells): clump A = 3 points (values
        // 0,0,0) in one cell, clump B = 1 point (value 8) in a nearby cell.
        // Level 0 grid (gsd(2)·4 ≈ 39 km): both clumps in ONE cell.
        // True mean = 8/4 = 2. Mean of level-1 cluster means = (0+8)/2 = 4.
        let mut feats = vec![
            point(0, 0.0, 0.0),
            point(1, 100.0, 0.0),
            point(2, 200.0, 0.0),
            point(3, 5000.0, 0.0), // separate level-1 cell, same level-0 cell
        ];
        // Make feature 3 the level-0 winner-independent: give 0 high priority
        // via sort key so the level-0 winner is deterministic (id 0).
        feats[0].sort_key = Some(1.0);
        let gsds = [gsd(2), gsd(6), gsd(12)];
        let cfg = AssignConfig::default();
        let assignment = assign_levels(&table(&feats), &gsds, &cfg);
        let min_levels = assignment.min_levels;

        let vals = vec![floats([Some(0.0), Some(0.0), Some(0.0), Some(8.0)])];
        let tables = build_cluster_tables(
            &table(&feats),
            &min_levels,
            &gsds,
            &cfg,
            &vals,
            &[AccumulateOp::Mean],
        );

        // Level 0: a single 4-point cluster with the exact source mean 2.0.
        let e0 = tables[0].get(0).expect("feature 0 wins level 0");
        assert_eq!(e0.point_count, 4);
        assert_eq!(e0.aggregates, floats([Some(2.0)]));

        // Level 1: clump A collapses to one 3-point cluster (mean 0); the
        // clump-B point is its own singleton (absent from the table).
        let sum1 = level_count_sum(&feats, &min_levels, &tables[1], 1);
        assert_eq!(sum1, 4, "level-1 counts partition the source set");
        let e1 = tables[1]
            .iter()
            .map(|(_, e)| e)
            .find(|e| e.point_count == 3)
            .expect("3-point cluster at level 1");
        assert_eq!(e1.aggregates, floats([Some(0.0)]));
    }

    /// Per-level absorption: a feature absorbed at level 0 is a winner at
    /// level 1 with its own (smaller) cluster — counts reflect each level's
    /// grid independently and always partition the source set.
    #[test]
    fn per_level_absorption_partitions_at_every_level() {
        // 12 points in 3 clumps 5 km apart: one level-0 cell (39 km) holds
        // all; level-1 cells (2.4 km) separate the clumps.
        let mut feats = Vec::new();
        for c in 0..3 {
            for i in 0..4 {
                feats.push(point(c * 4 + i, c as f64 * 5000.0 + i as f64 * 50.0, 0.0));
            }
        }
        let gsds = [gsd(2), gsd(6), gsd(12)];
        let cfg = AssignConfig::default();
        let assignment = assign_levels(&table(&feats), &gsds, &cfg);
        let min_levels = assignment.min_levels;

        let tables = build_cluster_tables(&table(&feats), &min_levels, &gsds, &cfg, &[], &[]);

        // Level 0: one winner holding all 12.
        let l0_winners: Vec<usize> = (0..feats.len()).filter(|&i| min_levels[i] == 0).collect();
        assert_eq!(l0_winners.len(), 1);
        assert_eq!(tables[0].get(l0_winners[0]).unwrap().point_count, 12);

        // Level 1: three present rows (one per clump), each holding 4 — the
        // level-0 winner's count SHRINKS to its own clump at the finer grid.
        assert_eq!(level_count_sum(&feats, &min_levels, &tables[1], 1), 12);
        let present1: Vec<usize> = (0..feats.len()).filter(|&i| min_levels[i] <= 1).collect();
        assert_eq!(present1.len(), 3, "one winner per clump at level 1");
        for &w in &present1 {
            assert_eq!(
                tables[1].get(w).map_or(1, |e| e.point_count),
                4,
                "each level-1 winner holds its own clump"
            );
        }

        // Canonical: all singletons.
        assert!(tables[2].is_empty());
        assert_eq!(level_count_sum(&feats, &min_levels, &tables[2], 2), 12);
    }

    /// Orphan cells (budget-deferred winners) attach to the nearest present
    /// feature; the per-level sum invariant survives.
    #[test]
    fn orphan_cell_attaches_to_nearest_present_winner() {
        // Three points in three separate level-0 cells. Simulate a density
        // budget having deferred point 1's cell winner: min_levels says only
        // points 0 and 2 are present at level 0.
        let cell = 4.0 * gsd(2); // level-0 point cell size in meters (3857)
        let feats = vec![
            point(0, 0.5 * cell, 0.0),
            point(1, 1.5 * cell, 0.0), // orphan cell (deferred winner)
            point(2, 4.5 * cell, 0.0),
        ];
        let min_levels = vec![0u8, 1, 0];
        let gsds = [gsd(2), gsd(10)];
        let cfg = AssignConfig::default();

        let tables = build_cluster_tables(&table(&feats), &min_levels, &gsds, &cfg, &[], &[]);

        // Point 1 attaches to point 0 (1 cell away) not point 2 (3 cells).
        assert_eq!(tables[0].get(0).map(|e| e.point_count), Some(2));
        assert!(tables[0].get(2).is_none(), "far winner stays a singleton");
        assert_eq!(level_count_sum(&feats, &min_levels, &tables[0], 0), 3);
    }

    /// Lines/polygons never participate: no table entries, and point counts
    /// ignore them entirely.
    #[test]
    fn non_point_features_are_ignored() {
        let mut feats = vec![
            point(0, 0.0, 0.0),
            point(1, 100.0, 0.0),
            AssignFeature {
                index: 2,
                bbox: [0.0, 0.0, 50_000.0, 50_000.0],
                kind: FeatureKind::Polygon,
                sort_key: None,
                entry_level: None,
            },
            AssignFeature {
                index: 3,
                bbox: [0.0, 0.0, 60_000.0, 60_000.0],
                kind: FeatureKind::Line,
                sort_key: None,
                entry_level: None,
            },
        ];
        feats[0].sort_key = Some(1.0);
        let gsds = [gsd(2), gsd(10)];
        let cfg = AssignConfig::default();
        let assignment = assign_levels(&table(&feats), &gsds, &cfg);
        let min_levels = assignment.min_levels;

        let tables = build_cluster_tables(&table(&feats), &min_levels, &gsds, &cfg, &[], &[]);
        // Only the two points cluster (into one 2-point cluster on feature 0).
        assert_eq!(tables[0].len(), 1);
        assert_eq!(tables[0].get(0).map(|e| e.point_count), Some(2));
        assert!(tables[0].get(2).is_none());
        assert!(tables[0].get(3).is_none());
    }

    /// Winner priority alignment: the clustering representative in a cell is
    /// the same feature the cell-winner stage picked (sort-key order).
    #[test]
    fn representative_matches_cell_winner_priority() {
        let mut feats: Vec<AssignFeature> =
            (0..5).map(|i| point(i, i as f64 * 10.0, 0.0)).collect();
        feats[3].sort_key = Some(99.0); // highest priority wins the cell
        let gsds = [gsd(2), gsd(10)];
        let cfg = AssignConfig {
            sort_direction: SortDirection::Desc,
            ..Default::default()
        };
        let assignment = assign_levels(&table(&feats), &gsds, &cfg);
        let min_levels = assignment.min_levels;
        assert_eq!(min_levels[3], 0, "sort-key holder wins the coarse cell");

        let tables = build_cluster_tables(&table(&feats), &min_levels, &gsds, &cfg, &[], &[]);
        assert_eq!(tables[0].get(3).map(|e| e.point_count), Some(5));
    }

    #[test]
    fn empty_inputs_and_no_points_are_noops() {
        let gsds = [gsd(2), gsd(6)];
        let cfg = AssignConfig::default();
        let t = build_cluster_tables(&table(&[]), &[], &gsds, &cfg, &[], &[]);
        assert!(t.iter().all(|m| m.is_empty()));

        let poly = AssignFeature {
            index: 0,
            bbox: [0.0, 0.0, 50_000.0, 50_000.0],
            kind: FeatureKind::Polygon,
            sort_key: None,
            entry_level: None,
        };
        let t = build_cluster_tables(&table(&[poly]), &[0], &gsds, &cfg, &[], &[]);
        assert!(t.iter().all(|m| m.is_empty()));
    }

    /// §12.1 verifier: a healthy table set (including a simulated
    /// density-budget orphan) passes; the pathological zero-survivor level
    /// (every point deferred past a level) is rejected with the derived
    /// producer obligation, and a doctored table is rejected by the sum rule.
    #[test]
    fn verify_sum_invariant_pass_orphan_and_zero_survivor() {
        let cell = 4.0 * gsd(2);
        let feats = vec![
            point(0, 0.5 * cell, 0.0),
            point(1, 1.5 * cell, 0.0), // orphan cell (deferred winner)
            point(2, 4.5 * cell, 0.0),
        ];
        let gsds = [gsd(2), gsd(10)];
        let cfg = AssignConfig::default();

        // Orphan absorbed by nearest survivor: invariant holds.
        let min_levels = vec![0u8, 1, 0];
        let tables = build_cluster_tables(&table(&feats), &min_levels, &gsds, &cfg, &[], &[]);
        verify_sum_invariant(&table(&feats), &min_levels, &tables).unwrap();

        // Zero survivors at level 0 (every point deferred): build silently
        // skips the level, the verifier MUST reject it (spec §12.1).
        let all_deferred = vec![1u8, 1, 1];
        let tables = build_cluster_tables(&table(&feats), &all_deferred, &gsds, &cfg, &[], &[]);
        let err = verify_sum_invariant(&table(&feats), &all_deferred, &tables).unwrap_err();
        assert!(
            err.contains("no surviving point row"),
            "unexpected message: {err}"
        );

        // Doctored table (a lost absorption): sum rule rejects.
        let min_levels = vec![0u8, 1, 0];
        let mut tables = build_cluster_tables(&table(&feats), &min_levels, &gsds, &cfg, &[], &[]);
        tables[0] = ClusterTable::default(); // drop the 2-point cluster entry → sum 2, not 3
        let err = verify_sum_invariant(&table(&feats), &min_levels, &tables).unwrap_err();
        assert!(err.contains("sum invariant"), "unexpected message: {err}");
    }

    /// The verifier is a no-op for point-free inputs (lines/polygons only).
    #[test]
    fn verify_sum_invariant_no_points_is_ok() {
        let poly = AssignFeature {
            index: 0,
            bbox: [0.0, 0.0, 50_000.0, 50_000.0],
            kind: FeatureKind::Polygon,
            sort_key: None,
            entry_level: None,
        };
        let gsds = [gsd(2), gsd(6)];
        let cfg = AssignConfig::default();
        let feats = vec![poly];
        let min_levels = vec![0u8];
        let tables = build_cluster_tables(&table(&feats), &min_levels, &gsds, &cfg, &[], &[]);
        verify_sum_invariant(&table(&feats), &min_levels, &tables).unwrap();
    }

    /// #609: two present points sharing an `AssignFeature::index` give the
    /// same table on every call, and the verifier rejects it, because the
    /// writer would stamp one `point_count` on both rows.
    #[test]
    fn duplicate_present_index_is_deterministic_and_rejected() {
        // Level 0 cell = 100 m (point_thinning 1). Level 1 is canonical.
        let gsds = [100.0, 1.0];
        let cfg = AssignConfig {
            point_thinning: 1.0,
            ..AssignConfig::default()
        };
        // Cell A: present point at x=10 plus two absent points.
        // Cell B: present point at x=1010 plus one absent point.
        // Both present points carry index 7.
        let feats = vec![
            point(7, 10.0, 10.0),
            point(1, 20.0, 20.0),
            point(2, 30.0, 30.0),
            point(7, 1010.0, 10.0),
            point(3, 1020.0, 20.0),
        ];
        let min_levels = [0u8, 1, 1, 0, 1];
        let vals = floats([
            Some(1.0),
            Some(10.0),
            Some(100.0),
            Some(1000.0),
            Some(10000.0),
        ]);
        let build = || {
            build_cluster_tables(
                &table(&feats),
                &min_levels,
                &gsds,
                &cfg,
                std::slice::from_ref(&vals),
                &[AccumulateOp::Sum],
            )
        };
        let first = build();
        for _ in 0..200 {
            assert_eq!(
                build(),
                first,
                "cluster tables differ between identical calls"
            );
        }
        let err = verify_sum_invariant(&table(&feats), &min_levels, &first).unwrap_err();
        assert!(err.contains("share feature index 7"), "{err}");
    }

    /// #609: a singleton that shares its index with a cluster would be
    /// written with that cluster's count, so the verifier rejects it, on
    /// either side of the cluster. Two singletons that share one are each
    /// written with 1, which is right.
    #[test]
    fn a_singleton_sharing_a_clusters_index_is_rejected() {
        let gsds = [100.0, 1.0];
        let cfg = AssignConfig {
            point_thinning: 1.0,
            ..AssignConfig::default()
        };
        let verify = |feats: &[AssignFeature], min_levels: &[u8]| {
            let t = build_cluster_tables(&table(feats), min_levels, &gsds, &cfg, &[], &[]);
            verify_sum_invariant(&table(feats), min_levels, &t)
        };
        let (single, first, second) = (
            point(4, 1010.0, 10.0),
            point(4, 10.0, 10.0),
            point(5, 20.0, 20.0),
        );
        for (feats, min_levels) in [
            ([single, first, second], [0, 0, 1]),
            ([first, second, single], [0, 1, 0]),
        ] {
            let err = verify(&feats, &min_levels).unwrap_err();
            assert!(err.contains("share feature index 4"), "{err}");
        }
        verify(&[single, first], &[0, 0]).unwrap();
    }

    /// #611: an orphan point with a huge finite coordinate saturates its
    /// grid key to `i64::MAX` / `i64::MIN`; resolving it must not overflow
    /// `i64`, and it joins the only present point.
    #[test]
    fn huge_coordinate_orphan_does_not_overflow() {
        let cfg = AssignConfig {
            point_thinning: 1.0,
            ..AssignConfig::default()
        };
        let gsds = [1.0, 0.5];
        for (x_present, x_orphan) in [(-10.0, 1e300), (10.0, -1e300), (-1e300, 1e300)] {
            let feats = vec![point(0, x_present, 0.0), point(1, x_orphan, 0.0)];
            let t = build_cluster_tables(&table(&feats), &[0, 1], &gsds, &cfg, &[], &[]);
            assert_eq!(t[0].len(), 1, "x_present={x_present} x_orphan={x_orphan}");
            assert_eq!(t[0].get(0).map(|e| e.point_count), Some(2));
        }
        // Saturated keys on both axes.
        let feats = vec![point(0, -5.0, -5.0), point(1, 1e300, -1e300)];
        let t = build_cluster_tables(&table(&feats), &[0, 1], &gsds, &cfg, &[], &[]);
        assert_eq!(t[0].get(0).map(|e| e.point_count), Some(2));
    }

    /// #610: resolving an orphan `d` cells from the nearest present cell
    /// must not cost O(d^2). At d = 8000 the old ring search did ~2.6e8
    /// hash lookups (75 s in a debug build); the R-tree does one lookup.
    #[test]
    fn far_orphan_resolves_without_quadratic_ring_search() {
        let cfg = AssignConfig {
            point_thinning: 1.0,
            ..AssignConfig::default()
        };
        let gsds = [1.0, 0.5];
        let d = 8_000.0;
        let feats = vec![point(0, 0.5, 0.5), point(1, d + 0.5, 0.5)];
        let t0 = std::time::Instant::now();
        let t = build_cluster_tables(&table(&feats), &[0, 1], &gsds, &cfg, &[], &[]);
        let elapsed = t0.elapsed();
        assert_eq!(t[0].get(0).map(|e| e.point_count), Some(2));
        assert!(
            elapsed < std::time::Duration::from_secs(1),
            "orphan {d} cells away took {elapsed:?}"
        );
    }

    /// The nearest point can lie two or more Chebyshev rings beyond the
    /// nearest present cell: a point in the far corner of a ring-2 cell is
    /// farther than one on the axis of a ring-4 cell. The orphan (#12, at
    /// (0.5, 0.5)) must join #11 (distance 3.5), not #10 (distance 3.521).
    /// The ring search, and the first version of the scan that kept its
    /// "rings r and r + 1" candidate set, picked #10.
    #[test]
    fn orphan_joins_true_nearest_beyond_next_ring() {
        let cfg = AssignConfig {
            point_thinning: 1.0,
            ..AssignConfig::default()
        };
        let feats = vec![
            point(10, 2.99, 2.99), // cell (2, 2), ring 2
            point(11, 4.0, 0.5),   // cell (4, 0), ring 4
            point(12, 0.5, 0.5),   // orphan cell (0, 0)
        ];
        let t = build_cluster_tables(&table(&feats), &[0, 0, 1], &[1.0, 0.5], &cfg, &[], &[]);
        assert_eq!(t[0].len(), 1, "{:?}", t[0]);
        assert_eq!(t[0].get(11).map(|e| e.point_count), Some(2));
    }

    /// Of two outer candidates that both beat the nearest ring's best, the
    /// nearer wins whatever its ring order (#610): here cell (2, -1), over (2,
    /// 0).
    #[test]
    fn nearest_present_picks_nearest_of_outer_ring_candidates() {
        let features = vec![
            point(0, 1.99, 1.99), // cell (1, 1), ring 1, d² ≈ 4.44
            point(1, 2.0, -0.01), // cell (2, -1), ring 2, d² ≈ 2.51
            point(2, 2.2, 0.5),   // cell (2, 0), ring 2, d² = 2.89
        ];
        let present: HashMap<(i64, i64), usize> = [((1, 1), 0), ((2, -1), 1), ((2, 0), 2)]
            .into_iter()
            .collect();
        let got = nearest_present_indexed(
            (0, 0),
            &present,
            &table(&features),
            SortDirection::Desc,
            1.0,
        );
        assert_eq!(got, 1);
    }

    /// A present feature with a NaN center (reachable through the public API
    /// only; `scan_feature` rejects non-finite coordinates) is treated as
    /// infinitely far, so the comparison stays a strict total order and the
    /// answer does not depend on `HashMap` iteration order. Each map built
    /// below gets a fresh `RandomState`, so the 200 runs see many orders.
    #[test]
    fn nan_center_does_not_make_answer_order_dependent() {
        let features = vec![
            point(1, f64::NAN, 0.5), // cell (1, 1) by key, NaN center
            point(2, 1.9, 0.5),      // cell (1, 0), d² = 1.96
            point(3, -0.2, 0.5),     // cell (-1, 0), d² = 0.49
        ];
        let entries = [((1i64, 1i64), 0usize), ((1, 0), 1), ((-1, 0), 2)];
        for _ in 0..200 {
            let present: HashMap<(i64, i64), usize> = entries.iter().copied().collect();
            let got = nearest_present_indexed(
                (0, 0),
                &present,
                &table(&features),
                SortDirection::Desc,
                1.0,
            );
            assert_eq!(got, 2);
        }
    }

    /// Deterministic generator for the randomized comparisons below
    /// (splitmix64 over an LCG state).
    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 = self
                .0
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            let mut z = self.0;
            z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            z ^ (z >> 31)
        }

        fn below(&mut self, m: u64) -> u64 {
            self.next() % m
        }

        fn unit(&mut self) -> f64 {
            (self.next() >> 11) as f64 / (1u64 << 53) as f64
        }
    }

    /// Exhaustive reference: the minimum over EVERY present cell winner of
    /// (squared distance to the orphan cell center, `Priority`, position).
    #[cfg(test)]
    fn nearest_present_exhaustive(
        cell_key: (i64, i64),
        present: &HashMap<(i64, i64), usize>,
        features: &FeatureTable,
        dir: SortDirection,
        cell_size: f64,
    ) -> usize {
        let center = (
            (cell_key.0 as f64 + 0.5) * cell_size,
            (cell_key.1 as f64 + 0.5) * cell_size,
        );
        let d = |p: usize| {
            let (x, y) = features.center(p);
            let (dx, dy) = (x - center.0, y - center.1);
            let d = dx * dx + dy * dy;
            if d.is_nan() {
                f64::INFINITY
            } else {
                d
            }
        };
        let better = |a: usize, b: usize| {
            let (da, db) = (d(a), d(b));
            if da != db {
                return da < db;
            }
            let (pa, pb) = (
                Priority::new(features.row(a), dir),
                Priority::new(features.row(b), dir),
            );
            if pa.beats(&pb) {
                true
            } else if pb.beats(&pa) {
                false
            } else {
                a < b
            }
        };
        let mut all: Vec<usize> = present.values().copied().collect();
        all.sort_unstable();
        all.into_iter()
            .reduce(|a, b| if better(b, a) { b } else { a })
            .expect("present is non-empty")
    }

    /// `nearest_present` agrees with the exhaustive scan on random layouts:
    /// points anywhere inside their cells (and, every third layout, on cell
    /// centers, for exact distance ties), spans up to 41 cells with up to 20
    /// present cells, grid bases near 0, -1e6 and ±2^40, sort keys from
    /// {None, 0, 1}, both sort directions, and (every fifth layout) indices
    /// from {0, 1, 2} so `Priority` ties fully and the position decides.
    /// The mismatch count must be 0.
    #[test]
    fn nearest_present_matches_exhaustive_scan() {
        let mut rng = Rng(12_345);
        let (mut checked, mut mismatches) = (0usize, 0usize);
        let mut first: Option<String> = None;
        for trial in 0..20_000u32 {
            let lattice = trial % 3 == 0;
            let dup = trial % 5 == 0;
            let base: (i64, i64) = match trial % 4 {
                0 => (0, 0),
                1 => (-1_000_000, 777),
                2 => (-37, -91),
                _ => (1 << 40, -(1 << 40)),
            };
            let dir = if trial % 2 == 0 {
                SortDirection::Desc
            } else {
                SortDirection::Asc
            };
            let n = 1 + rng.below(20) as usize;
            let span = 2 + rng.below(40) as i64;
            let mut features = Vec::new();
            let mut present: HashMap<(i64, i64), usize> = HashMap::new();
            for i in 0..n {
                let cx = base.0 + rng.below(span as u64) as i64 - span / 2;
                let cy = base.1 + rng.below(span as u64) as i64 - span / 2;
                if present.contains_key(&(cx, cy)) {
                    continue;
                }
                let (ox, oy) = if lattice {
                    (0.5, 0.5)
                } else {
                    (rng.unit(), rng.unit())
                };
                let index = if dup { rng.below(3) as usize } else { 1000 - i };
                let mut f = point(index, cx as f64 + ox, cy as f64 + oy);
                f.sort_key = match rng.below(3) {
                    0 => None,
                    1 => Some(0.0),
                    _ => Some(1.0),
                };
                present.insert((cx, cy), features.len());
                features.push(f);
            }
            for _ in 0..4 {
                let key = (
                    base.0 + rng.below(span as u64 + 20) as i64 - span / 2 - 10,
                    base.1 + rng.below(span as u64 + 20) as i64 - span / 2 - 10,
                );
                if present.contains_key(&key) {
                    continue;
                }
                checked += 1;
                let want = nearest_present_exhaustive(key, &present, &table(&features), dir, 1.0);
                let got = nearest_present_indexed(key, &present, &table(&features), dir, 1.0);
                if got != want {
                    mismatches += 1;
                    first.get_or_insert_with(|| {
                        format!("orphan {key:?}: got {got}, want {want}, present {present:?}")
                    });
                }
            }
        }
        assert!(checked > 50_000, "only {checked} orphans checked");
        assert_eq!(
            mismatches, 0,
            "{mismatches}/{checked} mismatches; first: {first:?}"
        );
    }

    /// Keys at or near `i64::MAX` / `i64::MIN` on either axis (the #611
    /// saturation case): no overflow, and the same answer as the exhaustive
    /// scan. Distances there are huge but finite in `f64`.
    #[test]
    fn nearest_present_saturated_keys_match_exhaustive_scan() {
        let mut rng = Rng(999);
        let mut checked = 0usize;
        let pick = |rng: &mut Rng| -> i64 {
            match rng.below(6) {
                0 => i64::MAX,
                1 => i64::MIN,
                2 => i64::MAX - rng.below(3) as i64,
                3 => i64::MIN + rng.below(3) as i64,
                4 => rng.below(7) as i64 - 3,
                _ => -(rng.below(7) as i64),
            }
        };
        for _ in 0..20_000 {
            let mut features = Vec::new();
            let mut present: HashMap<(i64, i64), usize> = HashMap::new();
            for i in 0..=rng.below(6) {
                let k = (pick(&mut rng), pick(&mut rng));
                if present.contains_key(&k) {
                    continue;
                }
                let mut f = point(50 - i as usize, k.0 as f64 + 0.5, k.1 as f64 + 0.5);
                f.sort_key = Some(rng.below(2) as f64);
                present.insert(k, features.len());
                features.push(f);
            }
            let key = (pick(&mut rng), pick(&mut rng));
            if present.contains_key(&key) {
                continue;
            }
            let want = nearest_present_exhaustive(
                key,
                &present,
                &table(&features),
                SortDirection::Desc,
                1.0,
            );
            let got =
                nearest_present_indexed(key, &present, &table(&features), SortDirection::Desc, 1.0);
            assert_eq!(got, want, "orphan {key:?} present {present:?}");
            checked += 1;
        }
        assert!(checked > 10_000, "only {checked} orphans checked");
    }

    /// The reference tables: each point joins the cluster of its cell's winner,
    /// and singletons go at the end.
    fn reference_table(
        features: &FeatureTable,
        present: &dyn Fn(usize) -> bool,
        config: &AssignConfig,
        cell_size: f64,
        sums: ClusterSums<'_>,
    ) -> ClusterTable {
        let dir = config.sort_direction;
        let points = || (0..features.len()).filter(|&p| features.kind(p) == FeatureKind::Point);
        let cell = |p: usize| {
            let (x, y) = features.center(p);
            (
                (x / cell_size).floor() as i64,
                (y / cell_size).floor() as i64,
            )
        };
        let mut winners: HashMap<(i64, i64), usize> = HashMap::new();
        for pos in points().filter(|&p| present(p)) {
            let held = winners.entry(cell(pos)).or_insert(pos);
            if (features.priority(pos, dir)).beats(&features.priority(*held, dir)) {
                *held = pos;
            }
        }
        if winners.is_empty() {
            return ClusterTable::default();
        }
        let mut members: std::collections::BTreeMap<usize, Vec<usize>> = Default::default();
        for pos in points() {
            let winner = if present(pos) {
                pos
            } else {
                winners.get(&cell(pos)).copied().unwrap_or_else(|| {
                    nearest_present_exhaustive(cell(pos), &winners, features, dir, cell_size)
                })
            };
            members.entry(winner).or_default().push(pos);
        }
        members.retain(|_, m| m.len() > 1);
        let mut clusters: Vec<_> = members.into_iter().collect();
        clusters.sort_by_key(|&(winner, _)| features.index(winner));
        let mut table = ClusterTable::default();
        for (winner, members) in clusters {
            let aggregates = sums.values.iter().zip(sums.ops).map(|(values, &op)| {
                let mut state = AggState::new();
                members
                    .iter()
                    .filter_map(|&m| values[m])
                    .for_each(|v| state.add(v.as_f64()));
                state.finalize(op).map(Number::Float)
            });
            let mut counts = CategoryCounts::default();
            if let Some(slots) = sums.categories {
                members.iter().for_each(|&m| counts.add(slots[m]));
            }
            table.push(
                features.index(winner),
                members.len() as i64,
                aggregates,
                counts.as_slice(),
            );
        }
        table
    }

    proptest! {
        /// #980: any points, drawn from any level on (so that whole cells
        /// may be left without a row), give the tables of the reference, to
        /// the bit of each sum. Every index is found or missed as in a map,
        /// in any order.
        #[test]
        fn tables_match_the_reference(
            rows in prop::collection::vec(
                (
                    (-12.0..12.0f64, -12.0..12.0f64),
                    0u8..8,
                    0u8..4,
                    prop::option::of(0u8..3),
                    prop::option::of(-1e6..1e6f64),
                    0u32..4,
                    1usize..4,
                ),
                0..80,
            ),
            thinning in prop::sample::select(vec![0.0, 0.5, 1.0, 4.0]),
            descending in any::<bool>(),
            with_categories in any::<bool>(),
            ops in prop::sample::subsequence(
                vec![AccumulateOp::Sum, AccumulateOp::Max, AccumulateOp::Min, AccumulateOp::Mean],
                0..=4,
            ),
            lookups in prop::collection::vec(0usize..250, 0..40),
        ) {
            let mut index = 0;
            let feats: Vec<AssignFeature> = rows
                .iter()
                .map(|&((x, y), kind, _, sort_key, _, _, step)| {
                    index += step; // skipped rows leave gaps
                    AssignFeature {
                        kind: if kind == 0 { FeatureKind::Line } else { FeatureKind::Point },
                        sort_key: sort_key.map(f64::from),
                        entry_level: (kind == 1).then_some(0),
                        ..point(index, x, y)
                    }
                })
                .collect();
            let features = table(&feats);
            let min_levels: Vec<u8> = rows.iter().map(|r| r.2).collect();
            let values = vec![rows.iter().map(|r| r.4.map(Number::Float)).collect::<Vec<_>>(); ops.len()];
            let slots: Vec<u32> = rows.iter().map(|r| r.5).collect();
            let sums = ClusterSums {
                values: &values,
                ops: &ops,
                categories: with_categories.then_some(&slots[..]),
            };
            let config = AssignConfig {
                point_thinning: thinning,
                sort_direction: if descending { SortDirection::Desc } else { SortDirection::Asc },
                ..AssignConfig::default()
            };
            let gsds = [8.0, 2.0, 1.0, 0.5];
            let tables =
                build_cluster_tables_summing(&features, &min_levels, &gsds, &config, sums);
            prop_assert!(tables[3].is_empty());
            for (level, &gsd) in gsds.iter().enumerate().take(3) {
                let present = |p: usize| usize::from(min_levels[p]) <= level;
                let want = if thinning > 0.0 {
                    reference_table(&features, &present, &config, gsd * thinning, sums)
                } else {
                    ClusterTable::default()
                };
                prop_assert_eq!(&tables[level], &want);
                let bits = |t: &ClusterTable| -> Vec<_> {
                    t.aggregates.iter().map(|a| a.map(|a| a.as_f64().to_bits())).collect()
                };
                prop_assert_eq!(bits(&tables[level]), bits(&want));

                let map: HashMap<usize, i64> =
                    want.iter().map(|(row, e)| (row, e.point_count)).collect();
                let mut cursor = 0;
                for row in (0..250).chain(lookups.iter().copied()) {
                    let slot = tables[level].find(row, &mut cursor);
                    let count = slot.map(|s| tables[level].entry(s).point_count);
                    prop_assert_eq!(count, map.get(&row).copied(), "row {}", row);
                }
            }
        }
    }

    /// #827: a cluster's category counts are a sum of one per member, so
    /// they partition its `point_count`.
    #[test]
    fn category_counts_sum_to_point_count() {
        let feats: Vec<AssignFeature> = (0..4).map(|i| point(i, i as f64 * 100.0, 0.0)).collect();
        let gsds = [gsd(2), gsd(10)];
        let cfg = AssignConfig::default();
        let assignment = assign_levels(&table(&feats), &gsds, &cfg);
        let min_levels = assignment.min_levels;
        let tables = build_cluster_tables_summing(
            &table(&feats),
            &min_levels,
            &gsds,
            &cfg,
            ClusterSums {
                values: &[],
                ops: &[],
                categories: Some(&[0, 2, 2, 1]),
            },
        );
        let entry = tables[0].iter().next().unwrap().1;
        assert_eq!(entry.point_count, 4);
        assert_eq!(entry.categories, [(0, 1), (1, 1), (2, 2)]);
        verify_sum_invariant(&table(&feats), &min_levels, &tables).unwrap();

        let mut bad = vec![ClusterTable::default(); 2];
        bad[0].push(tables[0].rows[0], 4, [], &[(0, 1)]);
        let err = verify_sum_invariant(&table(&feats), &min_levels, &bad).unwrap_err();
        assert!(err.contains("category counts"), "{err}");
    }

    /// #827: counts merge by summing, so the order partitions, waves or
    /// shards arrive in does not change the result.
    #[test]
    fn category_counts_merge_in_any_order() {
        let mut a = CategoryCounts::default();
        [3, 1, 3].iter().for_each(|&s| a.add(s));
        let mut b = CategoryCounts::default();
        [1, 0].iter().for_each(|&s| b.add(s));
        let mut ab = a.clone();
        ab.merge(&b);
        let mut ba = b.clone();
        ba.merge(&a);
        assert_eq!(ab, ba);
        assert_eq!(ab.as_slice(), &[(0, 1), (1, 2), (3, 2)]);
        assert_eq!(ab.total(), 5);
    }

    /// #827: the most frequent values keep their own slot (ties by value);
    /// the rest, nulls, and a literal `other` share the `other` slot.
    #[test]
    fn category_slots_keep_the_most_frequent_values() {
        let values: Vec<String> = ["b", "a", "c", "other"].map(String::from).to_vec();
        const NULL: u32 = u32::MAX;
        // a×2, b×2, c×1, other×1, null×1; cap 2 keeps a and b.
        let ids = [0, 1, 1, 0, 2, 3, NULL];
        let (slots, labels) = category_slots(&ids, &values, 2, NULL);
        assert_eq!(labels, ["a", "b", "other"]);
        assert_eq!(slots, [1, 0, 0, 1, 2, 2, 2]);

        // Nothing falls outside the kept values: no `other` slot.
        let (slots, labels) = category_slots(&[0, 1], &values, 2, NULL);
        assert_eq!(labels, ["a", "b"]);
        assert_eq!(slots, [1, 0]);
    }
}

/// #980: the peak of building one level's table, in bytes a point. dhat's
/// heap stats are process-global, so this asserts only under nextest.
#[cfg(all(test, feature = "dhat-heap"))]
mod cost_tests {
    use super::super::assign::{assign_levels, AssignFeature};
    use super::*;

    /// This was 179: a map entry for each point drawn at the
    /// level, most of which cluster nothing.
    #[test]
    fn cluster_level_peak_live_bytes_is_bounded() {
        const POINTS: usize = 200_000;
        const BYTES_PER_POINT: usize = 30;
        if std::env::var_os("NEXTEST_EXECUTION_MODE").as_deref()
            != Some(std::ffi::OsStr::new("process-per-test"))
        {
            eprintln!("skipped: the dhat peak is only valid with one test per process (nextest)");
            return;
        }
        // About one point in every five cells of the one clustered level.
        let side = (POINTS as f64 * 5.0).sqrt();
        let features: FeatureTable = (0..POINTS)
            .map(|index| {
                // One point in ten repeats another, and clusters with it.
                let i = index - usize::from(index % 10 == 1);
                let at = |k: f64| (i as f64 * k).fract() * side;
                let (x, y) = (at(0.754_877_666_246_693), at(0.569_840_290_998_053));
                AssignFeature {
                    index,
                    bbox: [x, y, x, y],
                    kind: FeatureKind::Point,
                    sort_key: None,
                    entry_level: None,
                }
            })
            .collect();
        let config = AssignConfig::default().with_point_thinning(1.0);
        let gsds = [1.0, 0.001];
        let min_levels = assign_levels(&features, &gsds, &config).min_levels;

        let profiler = dhat::Profiler::builder().testing().build();
        let tables = build_cluster_tables(&features, &min_levels, &gsds, &config, &[], &[]);
        let peak = dhat::HeapStats::get().max_bytes;
        drop(profiler);
        let clusters = tables[0].len();
        eprintln!(
            "cluster level peak: {} B a point, {clusters} clusters",
            peak / POINTS
        );
        assert!(clusters > POINTS / 50, "only {clusters} clusters");
        assert!(peak <= POINTS * BYTES_PER_POINT, "peak {peak} B");
    }
}
