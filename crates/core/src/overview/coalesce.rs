//! Line network coalescing for overview levels (plan Q3).
//!
//! At coarse levels, line networks (roads, rivers) degrade into scattered
//! dashes: segments whose bbox diagonal is below the visibility gate
//! (`line_visibility × GSD`, see [`super::assign`]) are dropped, and
//! cell-winner thinning keeps disconnected fragments of what remains. This
//! stage glues touching same-class segments into single "stroke"
//! LineStrings **before** the visibility gate and thinning run, so a chain
//! of individually sub-visibility segments survives as one long, visible
//! artery. That ordering — chain first, gate/thin the *chains* — is the
//! entire payoff.
//!
//! # Model (duplicating mode, non-canonical levels only)
//!
//! Per overview level:
//!
//! 1. **Group** line features by a compatibility key: the class value of
//!    the active class-ranking column (Q1 explicit `--class-rank` or the
//!    auto-detected Overture `class`/`road_class`), else all lines are
//!    compatible. Chaining never crosses groups.
//! 2. **Chain** segments within a group whose endpoints coincide, in two
//!    phases: **exact** coordinate matching first (GSD-independent — the
//!    dominant case, since OSM/Overture segments share exact node
//!    coordinates), then an optional **snap** pass that joins the resulting chains'
//!    free endpoints quantized to `snap_gsd_factor × GSD` grid cells
//!    (closing sub-resolution digitization gaps). Both phases join nodes
//!    of **degree 2** unconditionally. At junctions (degree >= 3), incident
//!    pairs that continue each other within
//!    [`CoalesceParams::junction_angle_deg`] of straight merge best-pair
//!    first (default 60 degrees). Set the angle to 0 to stop at junctions.
//! 3. The merged feature takes the attributes of its **highest-priority
//!    member** (the same `Priority` order the cell-winner stage uses),
//!    and records the number of merged source segments
//!    (`coalesced_count`, 1 for unmerged).
//! 4. The **visibility gate** and optional **cell-winner thinning** then run on the
//!    merged chains (gate on the chain's bbox diagonal; one chain per
//!    `line_thinning × GSD` grid cell, best `Priority` wins).
//!
//! The canonical level is NEVER coalesced (spec §2.4 value fidelity), and
//! coalescing is INERT in partitioning mode (merged geometries violate
//! §2.3's feature-once / geometry-verbatim contract; spec §13.5).
//! Coalescing is ON by default in the conversion options (maintainer
//! render review 2026-07-03: defaults should look right), with an opt-out.
//!
//! # DIVERGENCE FROM TIPPECANOE
//!
//! Tippecanoe's `--coalesce` merges *consecutive* same-attribute features
//! into multi-geometries without topological chaining (tile.cpp, coalesce
//! path); its shared-node machinery protects junction vertices during
//! simplification rather than building strokes. Our endpoint chaining
//! through degree-2 nodes (plus angle-limited junction continuation)
//! matches planetiler's `mergeLineStrings` behavior (the standard
//! cartographic stroke-building operation), while keeping tippecanoe's
//! *philosophy*: never merge across attribute (class) boundaries,
//! deterministic output. By default, we join only exactly equal endpoints;
//! an optional GSD-based snap pass can join nearby endpoints, where
//! planetiler uses exact matches after tile-grid quantization (an
//! equivalent idea in tile space).
//!
//! # Determinism
//!
//! Segments are processed in input order; joins are a pure function of the
//! endpoint grid; walk starts are chosen by smallest feature index; ties in
//! gating/thinning fall back to the strict `Priority` total order. No
//! result depends on hash-map iteration order.

use std::borrow::Cow;
use std::collections::HashMap;

use geo::{BoundingRect, Geometry, LineString};
use rayon::prelude::*;

use super::assign::{
    sort_unstable_maybe_par, AssignConfig, AssignFeature, FeatureKind, Priority, SortDirection,
};
use super::level::Crs;

/// Name of the merged-segment-count column written when coalescing is
/// enabled (INT32, 1 for unmerged rows; always 1 at the canonical level).
pub const COALESCED_COUNT_COLUMN: &str = "coalesced_count";

/// Default endpoint snap tolerance, in GSD multiples: 0 joins only
/// exactly equal endpoints.
pub const DEFAULT_SNAP_GSD_FACTOR: f64 = 0.0;

/// Default junction continuation threshold, in degrees.
///
/// At a junction (node degree >= 3), the pair of incident lines that best
/// continue each other merge when their deviation from straight is at most
/// 60 degrees. Set `--coalesce-junction-angle 0` for strict degree-2 chaining.
/// See `corpus/SWEEPS.md`, Decision 14, for the maintainer render review.
pub const DEFAULT_JUNCTION_ANGLE_DEG: f64 = 60.0;

/// Default upper limit on candidate lines per level when no value is set.
///
/// Above 2,000,000 lines or 1.024 GB of modelled geometry, joining must also
/// fit the run's memory allowance. `--profile bounded` stops at 2,000,000
/// lines; `--profile speed` skips the memory check. A user-set limit replaces
/// this ceiling and skips the memory check. See `docs/reference/tuning.md`.
pub const DEFAULT_COALESCE_MAX_LEVEL_ROWS: usize = 10_000_000;

/// The ceiling a run that names none never goes below, and all it gets under
/// `--profile bounded` (#964). Above it the join must also fit the run's
/// memory (`chain_stage_price`).
pub const BOUNDED_COALESCE_MAX_LEVEL_ROWS: usize = 2_000_000;

/// Nominal retained bytes per candidate line, used to read the
/// [`DEFAULT_COALESCE_MAX_LEVEL_ROWS`] row ceiling as a **memory** ceiling
/// (#449).
///
/// A row count does not bound memory: 2M two-point road segments model at
/// 168 MiB of retained geometry, 2M 500-vertex contour lines at ~15 GiB. The
/// count and geometry guards trip on whichever comes first:
/// the resolved candidate limit, or that limit times
/// this many bytes of *modelled* line geometry ([`collected_line_bytes`]:
/// 56 B + 16 B per vertex). At the default ceiling that second limb is
/// 10M × 512 B = 5.12 GB (≈4.77 GiB) modelled. Resident memory is higher:
/// the model omits allocator headers, `Vec` growth slack and the side vectors.
///
/// **Where the byte limb binds.** 512 B is 56 + 16 × 28.5, so on a line set
/// averaging more than ~28 vertices per line it trips *before* the row limb:
/// at the default ceiling, once the input's lines total more than ~285–320
/// million vertices while numbering under 10M (e.g. 10M lines × 29 vertices,
/// 5M × 61, 1.25M × 253). Road networks split at intersections sit well under it
/// (Overture transportation segments average ≈8 vertices, ≈190 B modelled),
/// but **unsplit** line data does not: OSM ways, rivers and streams,
/// admin/coastline boundaries, contours, GPS tracks. Such inputs lose
/// coalescing where the row-only guard used to allow it — the one intended
/// output change of #449. To restore it, raise `--coalesce-max-level-rows`
/// (it scales both limbs: 20,000,000 allows 20M lines / 10.24 GB modelled
/// and skips the default memory check), at
/// the cost of that much more resident geometry plus the chain-stage peak
/// on top (`docs/reference/tuning.md`, "Line coalescing").
///
/// (The synthetic 37-vertex lines of #569's germany-segments benchmark
/// proxy, at 648 B modelled per line, would trip the byte limb above ~7.90M
/// lines, before the 10M row ceiling. Its 6M lines fit both limits.
/// The proxy is not a typical road segment.)
pub(crate) const COALESCE_NOMINAL_BYTES_PER_LINE: u64 = 512;

/// Modelled bytes of one line's `Geometry<f64>` slot in the coalescing
/// scratch vector.
///
/// **Deliberately a fixed constant, not `size_of::<Geometry<f64>>()`**: the
/// guard's verdict decides whether the output is coalesced, so the model must
/// not move when a `geo` upgrade changes the enum's layout — the same input
/// and options must produce the same file across tylertoo versions. 56 is the
/// layout at the time of #449 (the `Polygon` variant, two `Vec`s + tag);
/// `geometry_slot_model_covers_the_real_slot` fails if a future layout grows
/// past it, which is the cue to revisit (not silently re-derive) the model.
pub(crate) const COALESCE_MODEL_SLOT_BYTES: u64 = 56;

/// Modelled bytes per coordinate (`Coord<f64>`: two `f64`s). Fixed for the
/// same reason as [`COALESCE_MODEL_SLOT_BYTES`].
pub(crate) const COALESCE_MODEL_COORD_BYTES: u64 = 16;

/// Retained footprint of one line geometry held in the pass-1 coalescing
/// scratch: its `Geometry<f64>` slot in the scratch vector plus the heap
/// coordinate run behind it —
/// [`COALESCE_MODEL_SLOT_BYTES`] + [`COALESCE_MODEL_COORD_BYTES`] × vertices.
///
/// Deliberately a *model*, not a measurement: it must be a pure function of
/// the geometry so the [`super::convert::coalesce_effective`] verdict is
/// identical on every platform, allocator, batch size and `geo` version (the
/// streaming and buffered engines are byte-identical by contract, and both
/// evaluate it). It undercounts the true resident cost — per-allocation
/// malloc headers, `Vec` growth slack, and the parallel
/// `rows`/`sort_keys`/`groups` side vectors (~100–120 B per line all told) —
/// which the row limb of the ceiling covers.
pub(crate) fn collected_line_bytes(g: &Geometry<f64>) -> u64 {
    use geo::coords_iter::CoordsIter;
    COALESCE_MODEL_SLOT_BYTES + (g.coords_count() as u64) * COALESCE_MODEL_COORD_BYTES
}

/// Resident bytes per collected line that [`collected_line_bytes`] leaves
/// out, measured with dhat on 594,621 Overture segments (#851): the scratch
/// `Vec`s' growth slack and its `rows`/`sort_keys`/`groups` side vectors,
/// 162 MiB held against 118 MiB modelled, about 77 B per line.
///
/// A price, not part of the guard's model: [`collected_line_bytes`] decides
/// whether a file is coalesced, so it must not move; this only sizes memory.
pub(crate) const LINE_SCRATCH_UNMODELLED_BYTES_PER_LINE: u64 = 80;

/// Bytes per collected line of the exact-endpoint join every level of the
/// chain stage shares ([`ExactChains`]): the borrowed inputs, the ranks, and
/// the joined pieces. Measured 145 B per line alongside
/// [`LINE_SCRATCH_UNMODELLED_BYTES_PER_LINE`].
pub(crate) const EXACT_JOIN_BYTES_PER_LINE: u64 = 150;

/// What the chain stage holds before any level runs: the line scratch
/// (`modelled` bytes of [`collected_line_bytes`] plus what that model leaves
/// out) and the exact join every level shares.
pub(crate) fn chain_stage_resident_bytes(lines: usize, modelled: u64) -> u64 {
    (lines as u64)
        .saturating_mul(LINE_SCRATCH_UNMODELLED_BYTES_PER_LINE + EXACT_JOIN_BYTES_PER_LINE)
        .saturating_add(modelled)
}

/// Modelled transient of one level's chain stage, as a multiple of the
/// line scratch's modelled bytes ([`collected_line_bytes`]): the joinable
/// pieces and sorted endpoint incidences, the merged chain runs, and the
/// simplified table. Measured on 1.5M 7-vertex lines (240 MiB modelled):
/// ≈310 MiB per concurrently running level, about 1.3×; 2 leaves headroom
/// for longer merged strokes. Since #851 one level holds about 0.8× on
/// Overture segments. What every level shares (the scratch and the exact
/// join, [`chain_stage_resident_bytes`]) comes off the budget first.
pub(crate) const CHAIN_STAGE_TRANSIENT_FACTOR: u64 = 2;

/// The least the chain stage can run in: what every level shares, plus one
/// level's transient.
pub(crate) fn chain_stage_price(lines: usize, modelled: u64) -> u64 {
    chain_stage_resident_bytes(lines, modelled)
        .saturating_add(modelled.saturating_mul(CHAIN_STAGE_TRANSIENT_FACTOR))
}

/// One candidate line feature for a level's coalescing pass.
#[derive(Debug, Clone)]
pub struct CoalesceInput<'a> {
    /// Caller-owned feature identifier (typically the source row index).
    pub index: usize,
    /// The feature's geometry. Only single lines participate in chaining: a
    /// `LineString`, or a `MultiLineString` with one non-empty part.
    /// Everything else passes through as unmerged singletons (still gated
    /// and thinned as chains of one).
    pub geom: &'a Geometry<f64>,
    /// Cell-winner sort key (Q1 ranking), for priority inheritance.
    pub sort_key: Option<f64>,
    /// Compatibility group id (interned class value). Chaining never
    /// crosses groups.
    pub group: u32,
}

/// One surviving coalesced chain at a level.
#[derive(Debug, Clone, PartialEq)]
pub struct CoalescedLine<'a> {
    /// Index of the highest-priority member — the source row that donates
    /// the merged feature's attributes.
    pub rep: usize,
    /// Number of source segments merged into this chain (>= 1).
    pub count: i32,
    /// The merged geometry (a single `LineString` for merged chains; the
    /// original geometry for singletons, borrowed rather than copied).
    pub geom: Cow<'a, Geometry<f64>>,
}

/// End discriminant of a chainable segment: 0 = first vertex, 1 = last.
type End = u8;

/// A free end in `join_walks`' packed join table.
const NO_JOIN: u32 = u32::MAX;

/// Most candidate lines one level's chaining takes: [`join_walks`] packs a
/// piece and an end into a `u32`, and a level has at most one piece per
/// line. The pipeline's memory guard never admits more
/// ([`super::convert::coalesce_max_rows`]), so the guard skips coalescing
/// rather than `join_walks` panicking.
pub(super) const MAX_CHAIN_LINES: usize = (NO_JOIN >> 1) as usize - 1;

/// Quantized endpoint node key, namespaced by compatibility group.
type NodeKey = (u32, i64, i64);

/// Per-level chaining parameters for [`coalesce_level_lines`].
#[derive(Debug, Clone, Copy)]
pub struct CoalesceParams {
    /// Endpoint snap tolerance in GSD multiples. `<= 0` means exact
    /// coordinate matching only.
    pub snap_gsd_factor: f64,
    /// Junction continuation threshold in degrees
    /// ([`DEFAULT_JUNCTION_ANGLE_DEG`]): at nodes of degree >= 3, incident
    /// pairs that continue each other within this deviation from straight
    /// are joined (best pair first, repeatedly — a 4-way crossing continues
    /// both through-streets). `<= 0` restores strict degree-2-only chaining.
    pub junction_angle_deg: f64,
    /// OPTIONAL per-level `(max_chains, gamma)` density budget (Q2 applied
    /// to CHAINS): when more chains than `max_chains` survive the gate +
    /// thinning, the lowest-priority ones are dropped with the same
    /// super-cell spatial fairness the point/polygon budget uses. Without
    /// this, coalescing would bypass the Q2 budget entirely and re-inflate
    /// the mid-zoom counts the budget was calibrated to cap.
    pub budget: Option<(usize, f64)>,
}

impl Default for CoalesceParams {
    fn default() -> Self {
        Self {
            snap_gsd_factor: DEFAULT_SNAP_GSD_FACTOR,
            junction_angle_deg: DEFAULT_JUNCTION_ANGLE_DEG,
            budget: None,
        }
    }
}

/// Coalesce one level's candidate lines.
///
/// The lines chain within compatibility groups through endpoint nodes (degree-2 always; junction continuation per
/// [`CoalesceParams::junction_angle_deg`]), then apply the visibility gate,
/// cell-winner thinning, and the optional chain budget. Returns the
/// surviving chains ordered by ascending `rep` index.
///
/// - `gsd_m`: the level's GSD in meters (governs snap tolerance, gate, and
///   thinning grid). Non-positive GSD returns every input as an ungated
///   singleton (degenerate; callers pass canonical levels elsewhere).
/// - `config`: the assignment configuration; `line_visibility`,
///   `line_thinning`, and `sort_direction` are used.
///
/// # Panics
///
/// Does not panic in practice: the chain builder never yields a chain without
/// members.
pub fn coalesce_level_lines(
    lines: &[CoalesceInput<'_>],
    gsd_m: f64,
    crs: Crs,
    config: &AssignConfig,
    params: &CoalesceParams,
) -> Vec<CoalescedLine<'static>> {
    if lines.is_empty() {
        return Vec::new();
    }
    let exact = ExactChains::new(
        lines.to_vec(),
        params.junction_angle_deg,
        config.sort_direction,
    );
    // One level only, so the chains take the exact join's runs instead of
    // borrowing them: the owned result then copies input lines only.
    let (chains, prio) = exact.into_chains(snap_tol(gsd_m, crs, params));
    let count = chains.len();
    coalesce_chains(chains, count, lines, &prio, gsd_m, crs, config, params)
        .into_iter()
        .map(|c| CoalescedLine {
            rep: c.rep,
            count: c.count,
            geom: Cow::Owned(c.geom.into_owned()),
        })
        .collect()
}

/// A level's snap tolerance: `snap_gsd_factor` GSDs, or none at a
/// non-positive GSD.
fn snap_tol(gsd_m: f64, crs: Crs, params: &CoalesceParams) -> f64 {
    let gsd_units = crs.meters_to_units(gsd_m);
    if gsd_units > 0.0 {
        params.snap_gsd_factor * gsd_units
    } else {
        0.0
    }
}

/// [`coalesce_level_lines`] over an [`ExactChains`] already built with
/// `params.junction_angle_deg`, so the levels of one ladder share it.
///
/// # Panics
///
/// Does not panic in practice: the chain builder never yields a chain without
/// members.
pub fn coalesce_level_lines_with<'e>(
    exact: &'e ExactChains<'_>,
    gsd_m: f64,
    crs: Crs,
    config: &AssignConfig,
    params: &CoalesceParams,
) -> Vec<CoalescedLine<'e>> {
    debug_assert_eq!(
        exact.junction_angle_deg.to_bits(),
        params.junction_angle_deg.to_bits(),
        "the exact join was built with another junction angle"
    );
    debug_assert_eq!(
        exact.sort_direction, config.sort_direction,
        "the lines were ranked under another sort direction"
    );
    if exact.lines.is_empty() {
        return Vec::new();
    }
    // --- 1+2. Build chains (grouped endpoint joins + junction continuation).
    let (count, chains) = exact.chains(snap_tol(gsd_m, crs, params));
    coalesce_chains(
        chains,
        count,
        &exact.lines,
        &exact.prio,
        gsd_m,
        crs,
        config,
        params,
    )
}

/// Steps 3-4 of a level over its `count` chains: merge, gate, thin, budget.
/// `prio` holds each line's cell-winner priority (Q1), parallel to `lines`.
#[expect(
    clippy::too_many_arguments,
    reason = "the level's chains, their count, and the level's inputs"
)]
fn coalesce_chains<'g>(
    chains: impl IntoIterator<Item = RawChain<'g>>,
    count: usize,
    lines: &[CoalesceInput<'_>],
    prio: &[Priority],
    gsd_m: f64,
    crs: Crs,
    config: &AssignConfig,
    params: &CoalesceParams,
) -> Vec<CoalescedLine<'g>> {
    let budget = params.budget;
    let gsd_units = crs.meters_to_units(gsd_m);

    // --- 3. Merge geometry + inherit the best member's attributes, and
    // --- 4a. gate on the CHAIN's bbox diagonal, one chain at a time: no
    // per-level `Vec` of chains or of merged lines between the steps (#851).
    let gate = config.line_visibility * gsd_units;
    let gate_sq = gate * gate;
    let mut gated: Vec<(CoalescedLine, AssignFeature)> = Vec::with_capacity(count);
    for chain in chains {
        // The winning member's position in `lines`: its sort key ranks the
        // chain in thinning.
        let rep_pos = chain
            .members
            .iter()
            .copied()
            .reduce(|best, m| if prio[m].beats(&prio[best]) { m } else { best })
            .expect("chain has at least one member");
        let line = CoalescedLine {
            rep: lines[rep_pos].index,
            count: chain.members.len() as i32,
            geom: chain.geom,
        };
        let bbox = geom_bbox(&line.geom);
        let (dx, dy) = (bbox[2] - bbox[0], bbox[3] - bbox[1]);
        if gate > 0.0 && dx * dx + dy * dy < gate_sq {
            continue; // whole chain still below visibility at this level
        }
        // The chain competes in thinning with its rep member's sort key but
        // its OWN bbox: a long merged artery out-ranks the short fragments a
        // non-coalesced run would have fielded in the same cell.
        let feat = AssignFeature {
            index: line.rep,
            bbox,
            kind: FeatureKind::Line,
            sort_key: lines[rep_pos].sort_key,
            entry_level: None,
        };
        gated.push((line, feat));
    }

    // --- 4b. Cell-winner thinning among the surviving chains. ----------------
    let cell_size = gsd_units * config.line_thinning;
    let mut survivors = gated;
    if cell_size > 0.0 && !cell_size.is_nan() {
        let gated = &survivors;
        // Ranked as compared rather than held: a `Vec<Priority>` was
        // 32 B per chain per level (#851).
        let prio = |pos: usize| Priority::new(gated[pos].1.row(), config.sort_direction);
        // cell -> position of the best chain so far in `gated`.
        let mut grid: HashMap<(i64, i64), usize> = HashMap::new();
        for (pos, (_, feat)) in gated.iter().enumerate() {
            let (cx, cy) = feat.center();
            let key = (
                (cx / cell_size).floor() as i64,
                (cy / cell_size).floor() as i64,
            );
            grid.entry(key)
                .and_modify(|best| {
                    if prio(pos).beats(&prio(*best)) {
                        *best = pos;
                    }
                })
                .or_insert(pos);
        }
        // Keep winners in ascending position order (stable, deterministic;
        // O(n) — a per-winner `Vec::remove` here is quadratic on real data).
        let mut keep = vec![false; gated.len()];
        for pos in grid.into_values() {
            keep[pos] = true;
        }
        let mut keep = keep.into_iter();
        survivors.retain(|_| keep.next().expect("one flag per chain"));
    }

    // --- 4c. Per-level density budget on chains (Q2 analog). -----------------
    if let Some((max_chains, gamma)) = budget {
        if survivors.len() > max_chains {
            // No priority table: `select_budget_survivors` derives each
            // candidate's from `feats.row(pos)` (#565). `feats` is built with
            // `index: pos` precisely so the derived priority — hash and index
            // tie-break included — is the one the removed table held. It is a
            // `FeatureTable` (#543) sized by the CHAIN count, not the dataset.
            let feats: super::assign::FeatureTable = survivors
                .iter()
                .enumerate()
                .map(|(pos, (_, f))| AssignFeature { index: pos, ..*f })
                .collect();
            let cands: Vec<usize> = (0..survivors.len()).collect();
            let mut chosen = super::assign::select_budget_survivors(
                &cands,
                &[],
                (max_chains, 0.0),
                &feats,
                config.sort_direction,
                gsd_m,
                crs,
                gamma,
            );
            chosen.sort_unstable();
            let mut keep = vec![false; survivors.len()];
            for pos in chosen {
                keep[pos] = true;
            }
            let mut keep = keep.into_iter();
            survivors.retain(|_| keep.next().expect("one flag per chain"));
        }
    }

    let mut survivors: Vec<CoalescedLine<'g>> = survivors.into_iter().map(|(l, _)| l).collect();
    survivors.sort_by_key(|c| c.rep);
    survivors
}

/// Unit direction of `p` at its `end`, pointing INTO the line away from
/// the endpoint (toward the first distinct vertex). `None` when every
/// vertex coincides (degenerate).
fn piece_direction(c: &[geo::Coord<f64>], end: End) -> Option<(f64, f64)> {
    let (anchor, inward) = if end == 0 {
        (c[0], c.iter().skip(1).find(|&&q| q != c[0]).copied())
    } else {
        let last = c[c.len() - 1];
        (last, c.iter().rev().skip(1).find(|&&q| q != last).copied())
    };
    let q = inward?;
    let (dx, dy) = (q.x - anchor.x, q.y - anchor.y);
    let len = (dx * dx + dy * dy).sqrt();
    if len > 0.0 {
        Some((dx / len, dy / len))
    } else {
        None
    }
}

/// Angular deviation (degrees) of continuing from a line with inward
/// direction `a` onto a line with inward direction `b` at a shared node:
/// `0°` = perfectly straight (the directions are opposite), `90°` = a
/// right-angle turn.
fn continuation_deviation_deg(a: (f64, f64), b: (f64, f64)) -> f64 {
    let dot = (a.0 * b.0 + a.1 * b.1).clamp(-1.0, 1.0);
    180.0 - dot.acos().to_degrees()
}

/// `[xmin, ymin, xmax, ymax]` of a geometry (`[0;4]` when undefined).
fn geom_bbox(g: &Geometry<f64>) -> [f64; 4] {
    match g.bounding_rect() {
        Some(r) => [r.min().x, r.min().y, r.max().x, r.max().y],
        None => [0.0, 0.0, 0.0, 0.0],
    }
}

/// An assembled chain before priority/gating: its ordered members and the
/// merged geometry.
///
/// Members are POSITIONS in the caller's `lines` slice, not
/// [`CoalesceInput::index`] values: the caller's priority and sort-key
/// tables are then plain position-indexed `Vec`s instead of two
/// `HashMap<usize, _>`s with one entry per input line (#570).
struct RawChain<'a> {
    members: Cow<'a, [usize]>,
    geom: Cow<'a, Geometry<f64>>,
}

/// The walks one endpoint-join round makes over its pieces, flat: each step
/// is `piece << 1 | entry end`, and walk `k` is
/// `steps[ends[k - 1]..ends[k]]`. 8 B per piece, where a `Vec` of borrowed
/// pieces was 64 B per piece per level (#851).
struct Walks {
    steps: Vec<u32>,
    ends: Vec<u32>,
}

impl Walks {
    fn iter(&self) -> impl Iterator<Item = &[u32]> + '_ {
        let mut start = 0usize;
        self.ends.iter().map(move |&end| {
            let walk = &self.steps[start..end as usize];
            start = end as usize;
            walk
        })
    }
}

/// One walk's merged members and coordinate run: each piece's members in
/// walk order, its run reversed where the walk entered at the far end.
fn assemble_walk<'c>(
    walk: &[u32],
    members: impl Fn(usize) -> &'c [usize],
    coords: impl Fn(usize) -> &'c [geo::Coord<f64>],
) -> (Vec<usize>, Vec<geo::Coord<f64>>) {
    let pieces = || walk.iter().map(|&s| (s as usize >> 1, s & 1 == 1));
    // Sized up front: grown push by push, the runs carried up to half their
    // bytes again as slack, per level (#851). The coordinate count is an
    // upper bound (joints dedupe).
    let mut out_members: Vec<usize> =
        Vec::with_capacity(pieces().map(|(pi, _)| members(pi).len()).sum());
    let mut out_coords: Vec<geo::Coord<f64>> =
        Vec::with_capacity(pieces().map(|(pi, _)| coords(pi).len()).sum());
    for (pi, flip) in pieces() {
        out_members.extend_from_slice(members(pi));
        append_run(&mut out_coords, coords(pi), flip);
    }
    // Runs of repeated vertices dedupe away: give back an upper bound that
    // overshot by more than one joint per piece.
    if out_coords.capacity() - out_coords.len() > walk.len() {
        out_coords.shrink_to_fit();
    }
    (out_members, out_coords)
}

/// The run a line chains by, of two or more vertices: a `LineString`'s, or
/// that of the only non-empty part of a `MultiLineString`. It is every vertex
/// the feature has, so a join drops nothing and the feature's bbox, which
/// ranks it, is the run's. `None` is not chainable.
fn chain_run(g: &Geometry<f64>) -> Option<&[geo::Coord<f64>]> {
    let parts = match g {
        Geometry::LineString(ls) => std::slice::from_ref(ls),
        Geometry::MultiLineString(mls) => &mls.0[..],
        _ => return None,
    };
    let mut runs = parts.iter().map(|p| &p.0[..]).filter(|c| !c.is_empty());
    runs.next()
        .filter(|c| c.len() >= 2 && runs.next().is_none())
}

/// Fewest lines [`ExactChains::new`] ranks in parallel.
const PAR_RANK_MIN_LINES: usize = 4096;

/// Exact node key: coordinate bit pattern (phase 1).
#[inline]
fn exact_key(group: u32, c: geo::Coord<f64>) -> NodeKey {
    (group, c.x.to_bits() as i64, c.y.to_bits() as i64)
}

/// Snapped node key: endpoints quantized to `tol`-sized grid cells (phase 2).
#[inline]
fn snap_key(group: u32, c: geo::Coord<f64>, tol: f64) -> NodeKey {
    (
        group,
        (c.x / tol).floor() as i64,
        (c.y / tol).floor() as i64,
    )
}

/// Build the chains for one level in **two phases**:
///
/// 1. **Exact matching**: chain segments whose endpoints are bit-identical
///    (the dominant case — OSM/Overture networks share exact node
///    coordinates). This is GSD-independent, so chains form even when
///    segments are far shorter than the snap tolerance (the coarse-zoom
///    norm, where a one-phase snapped graph would collapse a short
///    segment's own two endpoints into a single node and never join it).
/// 2. **Snap pass**: re-run the same join over the *resulting chains'*
///    free endpoints, quantized to `snap_tol` grid cells — closing small
///    digitization gaps at the level's resolution. Skipped when
///    `snap_tol <= 0` (exact matching only).
///
/// Both phases join degree-2 nodes unconditionally and, when
/// `junction_angle_deg > 0`, continue through junctions (degree >= 3) by
/// repeatedly pairing the incident lines that best continue each other
/// within that angular deviation (stroke building). Production runs the two
/// phases apart ([`ExactChains`]) so a ladder's levels share phase 1.
#[cfg(test)]
fn build_chains<'a>(
    lines: &[CoalesceInput<'a>],
    snap_tol: f64,
    junction_angle_deg: f64,
) -> Vec<RawChain<'static>> {
    ExactChains::new(lines.to_vec(), junction_angle_deg, SortDirection::Desc)
        .chains(snap_tol)
        .1
        .map(|c| RawChain {
            members: Cow::Owned(c.members.into_owned()),
            geom: Cow::Owned(c.geom.into_owned()),
        })
        .collect()
}

/// Phase 1 of `build_chains`, the exact-endpoint join, over one set of
/// candidate lines.
///
/// It depends on the lines and the junction angle only, not on the level's
/// GSD, so one run serves every level of a ladder (#817: run per level it
/// was 15 identical joins on a z0-z14 ladder, 0.75 s each on Oregon roads,
/// and one copy of every merged coordinate run per concurrent level). Each
/// level's `chains` call borrows the merged runs for its snap
/// pass.
pub struct ExactChains<'a> {
    /// The candidate lines the join was built from.
    lines: Vec<CoalesceInput<'a>>,
    /// Per joined piece: its members (positions in `lines`) and group.
    pieces: Vec<(Vec<usize>, u32)>,
    /// Per joined piece, its geometry: the source line itself when the
    /// join left it alone, else the merged run. Levels borrow these, so a
    /// chain the snap pass does not merge is never copied.
    geoms: Vec<Cow<'a, Geometry<f64>>>,
    /// Non-chainable positions in `lines`: unmerged singletons.
    singles: Vec<usize>,
    /// Each line's cell-winner priority (Q1), parallel to `lines`: also
    /// level-independent, and a bbox walk over every line to build.
    prio: Vec<Priority>,
    junction_angle_deg: f64,
    sort_direction: SortDirection,
}

impl<'a> ExactChains<'a> {
    /// Run the exact-endpoint join over `lines`, and rank them under
    /// `sort_direction`.
    ///
    /// # Panics
    ///
    /// Does not panic in practice: only lines that have a run are joined.
    pub fn new(
        lines: Vec<CoalesceInput<'a>>,
        junction_angle_deg: f64,
        sort_direction: SortDirection,
    ) -> Self {
        // What `chain_run` refuses (true multi-part, Line, degenerate) is an
        // unmerged singleton.
        let mut chainable: Vec<usize> = Vec::new(); // positions in `lines`
        let mut singles: Vec<usize> = Vec::new(); // positions in `lines`
        for (pos, l) in lines.iter().enumerate() {
            match chain_run(l.geom) {
                Some(_) => chainable.push(pos),
                None => singles.push(pos),
            }
        }
        #[cfg(test)]
        EXACT_JOINS.with(|c| c.set(c.get() + 1));
        // Position-indexed, matching `RawChain::members`: two `HashMap`s
        // with one entry per input line cost ~100 MiB at 1.5M lines, per
        // level, in parallel across levels (#570). Sort keys are read
        // straight off `lines`.
        let rank = |l: &CoalesceInput<'_>| {
            let feat = AssignFeature {
                index: l.index,
                bbox: geom_bbox(l.geom),
                kind: FeatureKind::Line,
                sort_key: l.sort_key,
                entry_level: None,
            };
            Priority::new(feat.row(), sort_direction)
        };
        // Entering the pool costs more than ranking a few lines.
        let prio: Vec<Priority> = if lines.len() < PAR_RANK_MIN_LINES {
            lines.iter().map(rank).collect()
        } else {
            lines.par_iter().map(rank).collect()
        };
        let run = |pi: usize| chain_run(lines[chainable[pi]].geom).expect("a chainable line");
        let walks = join_walks(
            chainable.len(),
            run,
            |pi| lines[chainable[pi]].group,
            exact_key,
            junction_angle_deg,
        );
        let (pieces, geoms) = walks
            .iter()
            .map(|walk| {
                let (members, geom) = if let [step] = walk {
                    // An unmerged piece is its source line, unchanged.
                    let pos = chainable[*step as usize >> 1];
                    (vec![pos], Cow::Borrowed(lines[pos].geom))
                } else {
                    let (members, coords) =
                        assemble_walk(walk, |pi| std::slice::from_ref(&chainable[pi]), run);
                    let geom = Geometry::LineString(LineString::new(coords));
                    (members, Cow::Owned(geom))
                };
                let group = lines[members[0]].group;
                ((members, group), geom)
            })
            .unzip();
        drop(walks);
        drop(chainable);
        Self {
            pieces,
            geoms,
            lines,
            singles,
            prio,
            junction_angle_deg,
            sort_direction,
        }
    }

    /// The candidate lines, in the order the join was built from.
    pub fn lines(&self) -> &[CoalesceInput<'a>] {
        &self.lines
    }

    /// Exact-join piece `src`'s coordinate run.
    fn run(&self, src: usize) -> &[geo::Coord<f64>] {
        match &*self.geoms[src] {
            // Not `chain_run`: joining 0.0 to -0.0 can merge to one vertex.
            Geometry::LineString(ls) => &ls.0[..],
            g => chain_run(g).expect("an unmerged piece is chainable"),
        }
    }

    /// One level's snap pass (phase 2) over the exact join's pieces at
    /// `snap_tol` (skipped when `snap_tol <= 0`): the number of chains, and
    /// per chain, in order, the exact-join piece it still is (`Ok`), or the
    /// run the pass merged (`Err`), assembled as the caller takes it.
    fn snap(
        &self,
        snap_tol: f64,
    ) -> (
        usize,
        impl Iterator<Item = Result<usize, RawChain<'static>>> + '_,
    ) {
        let walks = (snap_tol > 0.0).then(|| {
            join_walks(
                self.pieces.len(),
                |src| self.run(src),
                |src| self.pieces[src].1,
                |g, c| snap_key(g, c, snap_tol),
                self.junction_angle_deg,
            )
        });
        let len = walks.as_ref().map_or(self.pieces.len(), |w| w.ends.len());
        let (mut k, mut start) = (0usize, 0usize);
        let chains = std::iter::from_fn(move || {
            let Some(walks) = &walks else {
                k += 1;
                return (k <= self.pieces.len()).then_some(Ok(k - 1));
            };
            let end = *walks.ends.get(k)? as usize;
            let walk = &walks.steps[start..end];
            (k, start) = (k + 1, end);
            Some(if let [step] = walk {
                Ok(*step as usize >> 1)
            } else {
                let (members, coords) =
                    assemble_walk(walk, |src| &self.pieces[src].0[..], |src| self.run(src));
                Err(RawChain {
                    members: Cow::Owned(members),
                    geom: Cow::Owned(Geometry::LineString(LineString::new(coords))),
                })
            })
        });
        (len, chains)
    }

    /// One level's chains, borrowing the exact join's runs: the snap pass,
    /// then the singletons. With their count, so the caller consumes them as
    /// they are assembled instead of holding a `Vec` of them (#851).
    fn chains(&self, snap_tol: f64) -> (usize, impl Iterator<Item = RawChain<'_>> + '_) {
        let (len, snapped) = self.snap(snap_tol);
        let chains = snapped
            .map(|c| match c {
                Ok(src) => RawChain {
                    members: Cow::Borrowed(&self.pieces[src].0),
                    geom: Cow::Borrowed(&*self.geoms[src]),
                },
                Err(merged) => merged,
            })
            .chain(self.singletons());
        (len + self.singles.len(), chains)
    }

    /// [`chains`](Self::chains) for the one level of a join, taking its runs
    /// rather than borrowing them; with the lines' priorities.
    fn into_chains(mut self, snap_tol: f64) -> (Vec<RawChain<'a>>, Vec<Priority>) {
        let snapped: Vec<_> = self.snap(snap_tol).1.collect();
        let mut chains: Vec<RawChain<'a>> = Vec::with_capacity(snapped.len() + self.singles.len());
        for c in snapped {
            chains.push(match c {
                Ok(src) => RawChain {
                    members: Cow::Owned(std::mem::take(&mut self.pieces[src].0)),
                    geom: std::mem::replace(
                        &mut self.geoms[src],
                        Cow::Owned(Geometry::LineString(LineString::new(Vec::new()))),
                    ),
                },
                Err(merged) => merged,
            });
        }
        chains.extend(self.singletons());
        (chains, self.prio)
    }

    /// Non-chainable singletons: unmerged, original geometry.
    fn singletons(&self) -> impl Iterator<Item = RawChain<'a>> + '_ {
        self.singles.iter().map(|&pos| RawChain {
            members: Cow::Owned(vec![pos]),
            geom: Cow::Borrowed(self.lines[pos].geom),
        })
    }
}

#[cfg(test)]
thread_local! {
    /// Exact-endpoint joins (phase 1) run on this thread (#817 A2).
    pub(super) static EXACT_JOINS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
thread_local! {
    // Pairs examined and qualifying candidates materialized.
    static JUNCTION_WORK: std::cell::Cell<(u64, u64)> = const { std::cell::Cell::new((0, 0)) };
    static BASELINE_JUNCTION: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// One round of endpoint joining over pieces `0..n` (piece `pi` is the run
/// `coords(pi)` in group `group(pi)`), with node keys produced by
/// `key(group, endpoint)`; the walks it makes, for the caller to assemble.
///
/// - Nodes with exactly two incident endpoints from two DISTINCT pieces
///   join unconditionally (a degree-2 node is an unambiguous continuation).
/// - Junctions (degree >= 3): when `junction_angle_deg > 0`, incident pairs
///   from distinct pieces whose directions continue each other within that
///   deviation from straight are joined best-pair-first (so a 4-way
///   crossing continues BOTH through-streets); remaining incidents
///   terminate. `<= 0` restores strict degree-2-only behavior.
/// - Self-loops never join.
///
/// Deterministic: components are walked in ascending piece index, starting
/// from a free end (or the lowest-index piece of a cycle); junction pairs
/// are ordered by (deviation, incident order).
fn join_walks<'c>(
    n: usize,
    coords: impl Fn(usize) -> &'c [geo::Coord<f64>],
    group: impl Fn(usize) -> u32,
    key: impl Fn(u32, geo::Coord<f64>) -> NodeKey,
    junction_angle_deg: f64,
) -> Walks {
    // Endpoint incidences, grouped into per-node runs by sorting rather than
    // by a `HashMap<NodeKey, Vec<_>>` — which cost one heap `Vec` per node,
    // up to 2N of them (#570).
    //
    // Identical grouping AND identical per-node incident order: the old map
    // was filled in ascending piece index, pushing end 0 before end 1, so
    // every node's list was ordered `(piece asc, end asc)`. Packing the
    // incident as `piece << 1 | end` makes the sort tiebreaker exactly that
    // order, and each `(piece, end)` belongs to exactly one node, so the
    // runs partition the same way. Node processing only reads the runs and
    // writes this node's own `joins` slots, so the order the runs are
    // visited in cannot affect the result either (as before, when it was
    // hash order).
    assert!(n <= MAX_CHAIN_LINES, "{n} pieces overflow a packed u32 end");
    let mut incidents: Vec<Incident> = Vec::with_capacity(n * 2);
    for pi in 0..n {
        let c = coords(pi);
        let g = group(pi);
        incidents.push(Incident::new(key(g, c[0]), (pi as u32) << 1));
        incidents.push(Incident::new(key(g, c[c.len() - 1]), (pi as u32) << 1 | 1));
    }
    // Unique keys (`piece << 1 | end` is unique), so the parallel sort's
    // order is the serial one's.
    sort_unstable_maybe_par(&mut incidents, Ord::cmp);

    // Joins: per piece, the (other piece, other end) connected at each end,
    // packed as `piece << 1 | end` ([`NO_JOIN`] for a free end).
    let mut joins: Vec<[u32; 2]> = vec![[NO_JOIN; 2]; n];
    let unpack = |v: u32| (v != NO_JOIN).then_some((v as usize >> 1, (v & 1) as End));
    let mut run_start = 0usize;
    while run_start < incidents.len() {
        let mut run_end = run_start + 1;
        while run_end < incidents.len() && incidents[run_end].node() == incidents[run_start].node()
        {
            run_end += 1;
        }
        let run = &incidents[run_start..run_end];
        run_start = run_end;

        // `(piece, end)` of the run's k-th incident, in the old map's order.
        let inc = |k: usize| -> (usize, End) { (run[k].at as usize >> 1, (run[k].at & 1) as End) };
        let d = run.len();
        if d == 2 && inc(0).0 != inc(1).0 {
            joins[run[0].at as usize >> 1][(run[0].at & 1) as usize] = run[1].at;
            joins[run[1].at as usize >> 1][(run[1].at & 1) as usize] = run[0].at;
        } else if d >= 3 && junction_angle_deg > 0.0 {
            // Junction continuation (stroke building): pair up incidents
            // that continue each other within the angular threshold,
            // straightest pair first. Each node's pairing is independent of
            // every other node's (an end belongs to exactly one node), so
            // the order the nodes are visited in cannot affect the result.
            let dirs: Vec<Option<(f64, f64)>> = (0..d)
                .map(|k| {
                    let (pi, e) = inc(k);
                    piece_direction(coords(pi), e)
                })
                .collect();
            let piece_ids: Vec<_> = (0..d).map(|k| inc(k).0).collect();
            for (i, j) in junction_pairs(&dirs, &piece_ids, junction_angle_deg) {
                joins[run[i].at as usize >> 1][(run[i].at & 1) as usize] = run[j].at;
                joins[run[j].at as usize >> 1][(run[j].at & 1) as usize] = run[i].at;
            }
        }
    }
    drop(incidents);

    // Walk components deterministically (ascending piece index).
    let mut visited = vec![false; n];
    let mut walks = Walks {
        steps: Vec::with_capacity(n),
        ends: Vec::new(),
    };
    for start in 0..n {
        if visited[start] {
            continue;
        }
        // Find the walk head: follow joins backwards from `start`'s first
        // end until a free end, or detect a cycle (back at `start`).
        let (mut cur, mut cur_end) = (start, 0u8);
        loop {
            match unpack(joins[cur][cur_end as usize]) {
                None => break, // (cur, cur_end) is a free end: the head
                Some((prev, prev_end)) => {
                    if prev == start {
                        // Came back around: pure cycle. Walk from `start`;
                        // the forward walk's `visited` check closes it.
                        cur = start;
                        cur_end = 0;
                        break;
                    }
                    cur = prev;
                    cur_end = 1 - prev_end;
                }
            }
        }

        // Forward walk from the head, entering each piece at `entry` and
        // exiting at the opposite end.
        let (mut cur, mut entry) = (cur, cur_end);
        walks.steps.push((cur as u32) << 1 | u32::from(entry));
        visited[cur] = true;
        loop {
            let exit = 1 - entry;
            match unpack(joins[cur][exit as usize]) {
                Some((next, next_end)) if !visited[next] => {
                    walks.steps.push((next as u32) << 1 | u32::from(next_end));
                    visited[next] = true;
                    cur = next;
                    entry = next_end;
                }
                _ => break, // free end, junction, or cycle closed
            }
        }
        walks.ends.push(walks.steps.len() as u32);
    }
    walks
}

/// One endpoint incidence in [`join_walks`]: its node key and
/// `piece << 1 | end`. Ordered by (node, end) as the `(NodeKey, usize)`
/// tuple it replaces, in 24 B instead of 32 (#851).
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Incident {
    group: u32,
    x: i64,
    y: i64,
    at: u32,
}

impl Incident {
    fn new((group, x, y): NodeKey, at: u32) -> Self {
        Self { group, x, y, at }
    }

    fn node(&self) -> NodeKey {
        (self.group, self.x, self.y)
    }
}

/// Candidate keys reproduce the old lexicographic (deviation, i, j) sort.
/// `owner` only distinguishes duplicate heap entries for the same pair.
#[derive(Clone, Copy, Debug)]
struct JunctionCandidate {
    deviation: f64,
    i: usize,
    j: usize,
    owner: usize,
}

impl PartialEq for JunctionCandidate {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other).is_eq()
    }
}
impl Eq for JunctionCandidate {}
impl PartialOrd for JunctionCandidate {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for JunctionCandidate {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.deviation
            .partial_cmp(&other.deviation)
            .expect("qualifying deviations are finite")
            .then(self.i.cmp(&other.i))
            .then(self.j.cmp(&other.j))
            .then(self.owner.cmp(&other.owner))
    }
}

#[derive(Clone, Copy)]
struct DirectionBounds {
    lo: (f64, f64),
    hi: (f64, f64),
    first: usize,
}

impl DirectionBounds {
    const EMPTY: Self = Self {
        lo: (f64::INFINITY, f64::INFINITY),
        hi: (f64::NEG_INFINITY, f64::NEG_INFINITY),
        first: usize::MAX,
    };

    fn union(a: Self, b: Self) -> Self {
        Self {
            lo: (a.lo.0.min(b.lo.0), a.lo.1.min(b.lo.1)),
            hi: (a.hi.0.max(b.hi.0), a.hi.1.max(b.hi.1)),
            first: a.first.min(b.first),
        }
    }

    // For fixed a, multiplication and addition are monotone in each b
    // component (with the sign selecting its endpoint). Using exactly the
    // production dot/clamp/acos calculation therefore bounds every stored
    // direction, without relying on atan2's ordering or an angular epsilon.
    fn lower_deviation(self, a: (f64, f64)) -> f64 {
        continuation_deviation_deg(
            a,
            (
                if a.0 < 0.0 { self.hi.0 } else { self.lo.0 },
                if a.1 < 0.0 { self.hi.1 } else { self.lo.1 },
            ),
        )
    }
}

/// An angularly ordered tree of live directions. Bounding boxes are updated
/// after matching, so partner queries never materialize the quadratic edge
/// set. Angles affect locality only; exact dot bounds decide pruning.
struct JunctionIndex<'a> {
    dirs: &'a [Option<(f64, f64)>],
    order: Vec<usize>,
    positions: Vec<usize>,
    nodes: Vec<DirectionBounds>,
    base: usize,
}

struct PartnerQuery<'a> {
    origin: usize,
    direction: (f64, f64),
    pieces: &'a [usize],
    angle: f64,
    best: Option<(f64, usize)>,
}

impl<'a> JunctionIndex<'a> {
    fn new(dirs: &'a [Option<(f64, f64)>]) -> Self {
        let mut angles: Vec<_> = dirs
            .iter()
            .enumerate()
            .filter_map(|(i, d)| d.map(|(x, y)| (y.atan2(x), i)))
            .collect();
        angles.sort_unstable_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)));
        let order: Vec<_> = angles.into_iter().map(|(_, i)| i).collect();
        let base = order.len().max(1).next_power_of_two();
        let mut nodes = vec![DirectionBounds::EMPTY; base * 2];
        let mut positions = vec![usize::MAX; dirs.len()];
        for (pos, &i) in order.iter().enumerate() {
            let d = dirs[i].expect("indexed direction");
            nodes[base + pos] = DirectionBounds {
                lo: d,
                hi: d,
                first: i,
            };
            positions[i] = base + pos;
        }
        for n in (1..base).rev() {
            nodes[n] = DirectionBounds::union(nodes[n * 2], nodes[n * 2 + 1]);
        }
        Self {
            dirs,
            order,
            positions,
            nodes,
            base,
        }
    }

    fn remove(&mut self, i: usize) {
        let mut pos = self.positions[i];
        self.nodes[pos] = DirectionBounds::EMPTY;
        pos /= 2;
        while pos != 0 {
            self.nodes[pos] = DirectionBounds::union(self.nodes[pos * 2], self.nodes[pos * 2 + 1]);
            pos /= 2;
        }
    }

    fn best(&self, origin: usize, pieces: &[usize], angle: f64) -> Option<JunctionCandidate> {
        let mut query = PartnerQuery {
            origin,
            direction: self.dirs[origin]?,
            pieces,
            angle,
            best: None,
        };
        self.search(1, &mut query);
        query.best.map(|(deviation, other)| JunctionCandidate {
            deviation,
            i: origin.min(other),
            j: origin.max(other),
            owner: origin,
        })
    }

    fn search(&self, n: usize, query: &mut PartnerQuery<'_>) {
        let bounds = self.nodes[n];
        if bounds.first == usize::MAX {
            return;
        }
        let lower = bounds.lower_deviation(query.direction);
        if lower > query.angle {
            return;
        }
        if let Some((deviation, partner)) = query.best {
            // Equality is not discarded unless every incident in this run
            // also loses the original index tie-break. Rounded acos ties
            // consequently receive exactly the old (i,j) order.
            if lower > deviation || (lower == deviation && bounds.first >= partner) {
                return;
            }
        }
        if n >= self.base {
            let other = self.order[n - self.base];
            if query.pieces[other] == query.pieces[query.origin] {
                return;
            }
            #[cfg(test)]
            JUNCTION_WORK.with(|w| {
                let (pairs, candidates) = w.get();
                w.set((pairs + 1, candidates));
            });
            let deviation = continuation_deviation_deg(
                query.direction,
                self.dirs[other].expect("live direction"),
            );
            if deviation <= query.angle
                && query
                    .best
                    .is_none_or(|(d, i)| deviation < d || (deviation == d && other < i))
            {
                query.best = Some((deviation, other));
            }
            return;
        }
        let left = self.nodes[n * 2];
        let right = self.nodes[n * 2 + 1];
        let left_key = (left.lower_deviation(query.direction), left.first);
        let right_key = (right.lower_deviation(query.direction), right.first);
        if left_key
            .partial_cmp(&right_key)
            .is_some_and(std::cmp::Ordering::is_le)
        {
            self.search(n * 2, query);
            self.search(n * 2 + 1, query);
        } else {
            self.search(n * 2 + 1, query);
            self.search(n * 2, query);
        }
    }
}

fn sorted_junction_pairs(
    dirs: &[Option<(f64, f64)>],
    pieces: &[usize],
    angle: f64,
) -> Vec<(usize, usize)> {
    let mut candidates = Vec::new();
    for i in 0..dirs.len() {
        for j in i + 1..dirs.len() {
            #[cfg(test)]
            JUNCTION_WORK.with(|w| {
                let (pairs, candidates) = w.get();
                w.set((pairs + 1, candidates));
            });
            if pieces[i] == pieces[j] {
                continue;
            }
            if let (Some(a), Some(b)) = (dirs[i], dirs[j]) {
                let dev = continuation_deviation_deg(a, b);
                if dev <= angle {
                    #[cfg(test)]
                    JUNCTION_WORK.with(|w| {
                        let (pairs, candidates) = w.get();
                        w.set((pairs, candidates + 1));
                    });
                    candidates.push((dev, i, j));
                }
            }
        }
    }
    candidates.sort_by(|x, y| x.partial_cmp(y).unwrap_or(std::cmp::Ordering::Equal));
    let mut used = vec![false; dirs.len()];
    let mut pairs = Vec::new();
    for (_, i, j) in candidates {
        if !used[i] && !used[j] {
            used[i] = true;
            used[j] = true;
            pairs.push((i, j));
        }
    }
    pairs
}

/// Only the first three live owners of an identical direction need heap
/// entries. Any later owner's edge loses to an earlier identical-direction
/// owner: at most two earlier incidences can belong to its partner's piece.
/// This prevents quadratic stale-entry refreshes on duplicate directions
/// while preserving every rounded deviation and the original index order.
struct JunctionOwners {
    groups: Vec<Vec<usize>>,
    group_of: Vec<usize>,
    next: Vec<usize>,
    active: Vec<bool>,
}
impl JunctionOwners {
    fn new(dirs: &[Option<(f64, f64)>]) -> Self {
        let mut groups: Vec<Vec<usize>> = Vec::new();
        let mut group_of = vec![usize::MAX; dirs.len()];
        let mut by_direction = HashMap::new();
        for (i, direction) in dirs.iter().enumerate() {
            if let Some((x, y)) = direction {
                let group = *by_direction
                    .entry((x.to_bits(), y.to_bits()))
                    .or_insert_with(|| {
                        groups.push(Vec::new());
                        groups.len() - 1
                    });
                groups[group].push(i);
                group_of[i] = group;
            }
        }
        let next = vec![0; groups.len()];
        Self {
            groups,
            group_of,
            next,
            active: vec![false; dirs.len()],
        }
    }
    fn activate(&mut self, group: usize) -> Option<usize> {
        let i = *self.groups[group].get(self.next[group])?;
        self.next[group] += 1;
        self.active[i] = true;
        Some(i)
    }
}

fn queue_junction_partner(
    heap: &mut std::collections::BinaryHeap<std::cmp::Reverse<JunctionCandidate>>,
    index: &JunctionIndex<'_>,
    owner: usize,
    pieces: &[usize],
    angle: f64,
) {
    if let Some(candidate) = index.best(owner, pieces, angle) {
        #[cfg(test)]
        JUNCTION_WORK.with(|w| {
            let (pairs, candidates) = w.get();
            w.set((pairs, candidates + 1));
        });
        heap.push(std::cmp::Reverse(candidate));
    }
}

fn lazy_junction_pairs(
    dirs: &[Option<(f64, f64)>],
    pieces: &[usize],
    angle: f64,
) -> Vec<(usize, usize)> {
    // Small junctions avoid the index's fixed cost. Unorderable directions
    // retain the original path; they cannot affect finite-data pruning.
    if dirs.len() < 32
        || dirs
            .iter()
            .flatten()
            .any(|(x, y)| !x.is_finite() || !y.is_finite())
    {
        return sorted_junction_pairs(dirs, pieces, angle);
    }
    let mut index = JunctionIndex::new(dirs);
    let mut owners = JunctionOwners::new(dirs);
    let mut heap = std::collections::BinaryHeap::new();
    for group in 0..owners.groups.len() {
        for _ in 0..3 {
            if let Some(i) = owners.activate(group) {
                queue_junction_partner(&mut heap, &index, i, pieces, angle);
            }
        }
    }
    let mut used = vec![false; dirs.len()];
    let mut pairs = Vec::new();
    while let Some(std::cmp::Reverse(candidate)) = heap.pop() {
        if used[candidate.owner] {
            continue;
        }
        if used[candidate.i] || used[candidate.j] {
            queue_junction_partner(&mut heap, &index, candidate.owner, pieces, angle);
            continue;
        }
        // Removing endpoints can only make each owner's minimum worse.
        // Stale minima are lower bounds and are refreshed before selection;
        // a live heap minimum is thus the exact next sorted greedy edge.
        used[candidate.i] = true;
        used[candidate.j] = true;
        index.remove(candidate.i);
        index.remove(candidate.j);
        pairs.push((candidate.i, candidate.j));
        for matched in [candidate.i, candidate.j] {
            if owners.active[matched] {
                owners.active[matched] = false;
                let group = owners.group_of[matched];
                while let Some(next) = owners.activate(group) {
                    if used[next] {
                        owners.active[next] = false;
                        continue;
                    }
                    queue_junction_partner(&mut heap, &index, next, pieces, angle);
                    break;
                }
            }
        }
    }
    pairs
}

fn junction_pairs(
    dirs: &[Option<(f64, f64)>],
    pieces: &[usize],
    angle: f64,
) -> Vec<(usize, usize)> {
    #[cfg(test)]
    if BASELINE_JUNCTION.with(std::cell::Cell::get) {
        return sorted_junction_pairs(dirs, pieces, angle);
    }
    lazy_junction_pairs(dirs, pieces, angle)
}

/// Append `src` (reversed when `flip`) to `out`, dropping a vertex that
/// exactly repeats `out`'s last one (the shared node between two joined
/// pieces).
fn append_run(out: &mut Vec<geo::Coord<f64>>, src: &[geo::Coord<f64>], flip: bool) {
    let mut push = |c: geo::Coord<f64>| {
        if out.last() != Some(&c) {
            out.push(c);
        }
    };
    if flip {
        for &c in src.iter().rev() {
            push(c);
        }
    } else {
        for &c in src {
            push(c);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use geo::{Coord, MultiLineString};

    fn ls(coords: &[(f64, f64)]) -> Geometry<f64> {
        Geometry::LineString(LineString::from(coords.to_vec()))
    }

    fn input<'a>(index: usize, geom: &'a Geometry<f64>) -> CoalesceInput<'a> {
        CoalesceInput {
            index,
            geom,
            sort_key: None,
            group: 0,
        }
    }

    /// Small GSD so gates/thinning never interfere unless a test wants them.
    const TINY_GSD: f64 = 1e-6;

    fn cfg() -> AssignConfig {
        super::super::convert::ConvertOptions::pre_964().assign
    }

    fn params(snap: f64, junction: f64, budget: Option<(usize, f64)>) -> CoalesceParams {
        CoalesceParams {
            snap_gsd_factor: snap,
            junction_angle_deg: junction,
            budget,
        }
    }

    fn run<'a>(lines: &[CoalesceInput<'a>], gsd_m: f64) -> Vec<CoalescedLine<'static>> {
        coalesce_level_lines(
            lines,
            gsd_m,
            Crs::Epsg3857,
            &cfg(),
            // One GSD of snap, strict degree-2 (junction tests are explicit).
            &params(1.0, 0.0, None),
        )
    }

    fn coords_of(g: &Geometry<f64>) -> Vec<(f64, f64)> {
        match g {
            Geometry::LineString(ls) => ls.0.iter().map(|c| (c.x, c.y)).collect(),
            other => panic!("expected LineString, got {other:?}"),
        }
    }

    // --- chaining ------------------------------------------------------------

    #[test]
    fn two_touching_segments_merge() {
        let a = ls(&[(0.0, 0.0), (100.0, 0.0)]);
        let b = ls(&[(100.0, 0.0), (200.0, 0.0)]);
        let lines = [input(0, &a), input(1, &b)];
        let out = run(&lines, TINY_GSD);
        assert_eq!(out.len(), 1, "touching segments must merge: {out:?}");
        assert_eq!(out[0].count, 2);
        assert_eq!(
            coords_of(&out[0].geom),
            vec![(0.0, 0.0), (100.0, 0.0), (200.0, 0.0)],
            "shared node vertex deduplicated"
        );
    }

    /// A run of repeated vertices dedupes away in the merge; the merged
    /// coords must not keep the pre-dedupe length as spare capacity.
    #[test]
    fn a_merged_run_does_not_keep_deduped_vertices_as_capacity() {
        let c = |x: f64| Coord { x, y: 0.0 };
        let mut a = vec![c(0.0); 10_000];
        a.push(c(100.0));
        let runs = [a, vec![c(100.0), c(200.0)]];
        let members = [[0usize], [1]];
        let walks = join_walks(
            2,
            |pi| &runs[pi][..],
            |_| 0,
            |g, p| (g, p.x as i64, p.y as i64),
            180.0,
        );
        let walk: Vec<&[u32]> = walks.iter().collect();
        assert_eq!(walk.len(), 1);
        let (_, coords) = assemble_walk(walk[0], |pi| &members[pi][..], |pi| &runs[pi][..]);
        assert_eq!(coords.len(), 3);
        assert!(coords.capacity() <= 3 + 2, "capacity {}", coords.capacity());
    }

    #[test]
    fn three_collinear_segments_merge_into_one() {
        let a = ls(&[(0.0, 0.0), (100.0, 0.0)]);
        let b = ls(&[(100.0, 0.0), (200.0, 0.0)]);
        let c = ls(&[(200.0, 0.0), (300.0, 0.0)]);
        let lines = [input(0, &a), input(1, &b), input(2, &c)];
        let out = run(&lines, TINY_GSD);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].count, 3);
        assert_eq!(coords_of(&out[0].geom).len(), 4);
    }

    #[test]
    fn reversed_orientation_still_merges() {
        // b runs INTO the shared node: (200,0) -> (100,0). The walk must
        // reverse it so the merged line is continuous.
        let a = ls(&[(0.0, 0.0), (100.0, 0.0)]);
        let b = ls(&[(200.0, 0.0), (100.0, 0.0)]);
        let lines = [input(0, &a), input(1, &b)];
        let out = run(&lines, TINY_GSD);
        assert_eq!(out.len(), 1);
        let c = coords_of(&out[0].geom);
        assert_eq!(c.len(), 3, "no duplicate shared vertex: {c:?}");
        assert!(
            c == vec![(0.0, 0.0), (100.0, 0.0), (200.0, 0.0)]
                || c == vec![(200.0, 0.0), (100.0, 0.0), (0.0, 0.0)]
        );
    }

    #[test]
    fn t_junction_degree_three_does_not_merge_through() {
        // Three segments meeting at (100, 0): degree-3 node, no chaining.
        let a = ls(&[(0.0, 0.0), (100.0, 0.0)]);
        let b = ls(&[(100.0, 0.0), (200.0, 0.0)]);
        let c = ls(&[(100.0, 0.0), (100.0, 100.0)]);
        let lines = [input(0, &a), input(1, &b), input(2, &c)];
        let out = run(&lines, TINY_GSD);
        assert_eq!(out.len(), 3, "junction must terminate chains: {out:?}");
        assert!(out.iter().all(|l| l.count == 1));
    }

    /// The index's best partner is the leaf's own direction, wherever that
    /// leaf sits in the angular order: here the straight continuation of
    /// east is west, the last of four directions by angle.
    #[test]
    fn junction_index_finds_the_straight_continuation_partner() {
        let dirs = [
            Some((1.0, 0.0)),
            Some((0.0, 1.0)),
            Some((-1.0, 0.0)),
            Some((0.0, -1.0)),
        ];
        let best = JunctionIndex::new(&dirs)
            .best(0, &[0, 1, 2, 3], 30.0)
            .expect("west continues east");
        assert_eq!((best.i, best.j, best.owner), (0, 2, 0));
        assert_eq!(best.deviation, 0.0);
    }

    /// Equality agrees with the ordering the heap pops candidates in.
    #[test]
    fn junction_candidates_equal_exactly_when_they_order_equal() {
        let at = |deviation, owner| JunctionCandidate {
            deviation,
            i: 1,
            j: 2,
            owner,
        };
        assert_eq!(at(5.0, 1), at(5.0, 1));
        assert_ne!(at(5.0, 1), at(5.0, 2));
        assert_ne!(at(5.0, 1), at(6.0, 1));
    }

    // --- junction continuation (stroke building) ------------------------------

    /// T-junction with the junction knob on: the collinear pair chains
    /// straight through; the perpendicular branch stays separate.
    #[test]
    fn junction_continuation_merges_straight_pair_at_t() {
        let a = ls(&[(0.0, 0.0), (100.0, 0.0)]);
        let b = ls(&[(100.0, 0.0), (200.0, 0.0)]);
        let c = ls(&[(100.0, 0.0), (100.0, 100.0)]);
        let lines = [input(0, &a), input(1, &b), input(2, &c)];
        let out = coalesce_level_lines(
            &lines,
            TINY_GSD,
            Crs::Epsg3857,
            &cfg(),
            &params(1.0, 30.0, None),
        );
        assert_eq!(
            out.len(),
            2,
            "straight pair merges, branch survives: {out:?}"
        );
        let merged = out.iter().find(|l| l.count == 2).expect("merged pair");
        assert_eq!(coords_of(&merged.geom).len(), 3);
        assert_eq!(out.iter().find(|l| l.count == 1).map(|l| l.rep), Some(2));
    }

    /// Four-way crossing: BOTH through-streets continue (two pairs merge).
    /// The crossing is asymmetric so the two merged chains land in
    /// different thinning cells (equal bbox centers would thin to one).
    #[test]
    fn junction_continuation_pairs_both_streets_at_crossing() {
        let e = ls(&[(0.0, 0.0), (100.0, 0.0)]);
        let w = ls(&[(100.0, 0.0), (300.0, 0.0)]);
        let n = ls(&[(100.0, 0.0), (100.0, 100.0)]);
        let s = ls(&[(100.0, -300.0), (100.0, 0.0)]);
        let lines = [input(0, &e), input(1, &w), input(2, &n), input(3, &s)];
        let out = coalesce_level_lines(
            &lines,
            TINY_GSD,
            Crs::Epsg3857,
            &cfg(),
            &params(1.0, 30.0, None),
        );
        assert_eq!(out.len(), 2, "both through-streets continue: {out:?}");
        assert!(out.iter().all(|l| l.count == 2));
    }

    /// A bend sharper than the threshold does not merge through a junction.
    #[test]
    fn junction_continuation_respects_angle_threshold() {
        let a = ls(&[(0.0, 0.0), (100.0, 0.0)]);
        let bent = ls(&[(100.0, 0.0), (170.0, 70.0)]); // 45° off straight
        let branch = ls(&[(100.0, 0.0), (100.0, 100.0)]); // 90° off
        let lines = [input(0, &a), input(1, &bent), input(2, &branch)];
        // 30° threshold: nothing continues (45° and 90° both exceed it).
        let strict = coalesce_level_lines(
            &lines,
            TINY_GSD,
            Crs::Epsg3857,
            &cfg(),
            &params(1.0, 30.0, None),
        );
        assert_eq!(strict.len(), 3, "45° bend exceeds 30°: {strict:?}");
        // 60° threshold: the 45° pair merges; the 90° branch still doesn't.
        let loose = coalesce_level_lines(
            &lines,
            TINY_GSD,
            Crs::Epsg3857,
            &cfg(),
            &params(1.0, 60.0, None),
        );
        assert_eq!(loose.len(), 2, "45° bend within 60°: {loose:?}");
        assert_eq!(loose.iter().map(|l| l.count).max(), Some(2));
    }

    /// Junction continuation still never crosses class groups.
    #[test]
    fn junction_continuation_respects_groups() {
        let a = ls(&[(0.0, 0.0), (100.0, 0.0)]);
        let b = ls(&[(100.0, 0.0), (200.0, 0.0)]); // straight, WRONG class
        let c = ls(&[(100.0, 0.0), (100.0, 100.0)]); // same class, 90° off
        let mut ia = input(0, &a);
        let mut ib = input(1, &b);
        let mut ic = input(2, &c);
        ia.group = 1;
        ib.group = 2;
        ic.group = 1;
        let out = coalesce_level_lines(
            &[ia, ib, ic],
            TINY_GSD,
            Crs::Epsg3857,
            &cfg(),
            &params(1.0, 30.0, None),
        );
        // Within group 1 the node is degree 2 (a + c) — but they meet at
        // 90°... degree-2 joins are unconditional, so a + c chain; b stays.
        assert_eq!(out.len(), 2, "no cross-group merge: {out:?}");
        let merged = out.iter().find(|l| l.count == 2).expect("a+c chain");
        assert!(merged.rep == 0 || merged.rep == 2);
    }

    #[test]
    fn snap_tolerance_joins_near_endpoints() {
        // gsd = 1 m, snap 1.0 => endpoints quantized to 1 m cells. Endpoints
        // 0.3 m apart in the same cell join; endpoints 2 m apart do not.
        let a = ls(&[(0.0, 0.0), (100.2, 0.2)]);
        let b = ls(&[(100.4, 0.4), (200.0, 0.0)]); // same 1 m cell as a's end
        let c = ls(&[(202.0, 0.0), (300.0, 0.0)]); // 2 m gap: separate cell
        let lines = [input(0, &a), input(1, &b), input(2, &c)];
        let out = run(&lines, 1.0);
        assert_eq!(out.len(), 2, "near endpoints join, far do not: {out:?}");
        let merged = out.iter().find(|l| l.count == 2).expect("merged chain");
        // Snapped (non-identical) join keeps both endpoint vertices.
        assert_eq!(coords_of(&merged.geom).len(), 4);
    }

    #[test]
    fn exact_matching_when_snap_zero() {
        let a = ls(&[(0.0, 0.0), (100.0, 0.0)]);
        let b = ls(&[(100.0, 0.0), (200.0, 0.0)]); // exact match
        let c = ls(&[(200.0000001, 0.0), (300.0, 0.0)]); // near, not exact
        let lines = [input(0, &a), input(1, &b), input(2, &c)];
        let out = coalesce_level_lines(&lines, 1.0, Crs::Epsg3857, &cfg(), &params(0.0, 0.0, None));
        assert_eq!(out.len(), 2);
        assert_eq!(out.iter().map(|l| l.count).max(), Some(2));
    }

    #[test]
    fn class_mismatch_does_not_merge() {
        let a = ls(&[(0.0, 0.0), (100.0, 0.0)]);
        let b = ls(&[(100.0, 0.0), (200.0, 0.0)]);
        let mut ia = input(0, &a);
        let mut ib = input(1, &b);
        ia.group = 1;
        ib.group = 2;
        let out = run(&[ia, ib], TINY_GSD);
        assert_eq!(out.len(), 2, "different classes never chain");
    }

    #[test]
    fn junction_degree_counted_within_group_only() {
        // A minor road (group 9) also touches the shared node; within the
        // motorway group the node is still degree 2, so the motorway chains
        // straight through the cross-class junction.
        let a = ls(&[(0.0, 0.0), (100.0, 0.0)]);
        let b = ls(&[(100.0, 0.0), (200.0, 0.0)]);
        let minor = ls(&[(100.0, 0.0), (100.0, 50.0)]);
        let mut ia = input(0, &a);
        let mut ib = input(1, &b);
        let mut im = input(2, &minor);
        ia.group = 1;
        ib.group = 1;
        im.group = 9;
        let out = run(&[ia, ib, im], TINY_GSD);
        assert_eq!(out.len(), 2);
        assert_eq!(out.iter().map(|l| l.count).max(), Some(2));
    }

    #[test]
    fn priority_attribute_inheritance() {
        // The member holding a sort key out-ranks the keyless one (Q1 null
        // loses); the merged feature must take ITS index as rep.
        let a = ls(&[(0.0, 0.0), (100.0, 0.0)]);
        let b = ls(&[(100.0, 0.0), (150.0, 0.0)]); // shorter, but has key
        let ia = input(7, &a);
        let mut ib = input(3, &b);
        ib.sort_key = Some(5.0);
        let out = run(&[ia, ib], TINY_GSD);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].rep, 3, "sort-key holder donates attributes");
        assert_eq!(out[0].count, 2);
    }

    #[test]
    fn cycle_merges_into_closed_chain() {
        // Four segments forming a square ring, all degree-2 nodes.
        let a = ls(&[(0.0, 0.0), (100.0, 0.0)]);
        let b = ls(&[(100.0, 0.0), (100.0, 100.0)]);
        let c = ls(&[(100.0, 100.0), (0.0, 100.0)]);
        let d = ls(&[(0.0, 100.0), (0.0, 0.0)]);
        let lines = [input(0, &a), input(1, &b), input(2, &c), input(3, &d)];
        let out = run(&lines, TINY_GSD);
        assert_eq!(out.len(), 1, "ring merges into one chain: {out:?}");
        assert_eq!(out[0].count, 4);
        let coords = coords_of(&out[0].geom);
        assert_eq!(coords.first(), coords.last(), "cycle closes");
    }

    #[test]
    fn self_loop_is_not_merged_with_itself() {
        // A closed ring segment (start == end) has both ends at one node:
        // degree 2 from the SAME segment — never joined.
        let ring = ls(&[(0.0, 0.0), (100.0, 0.0), (100.0, 100.0), (0.0, 0.0)]);
        let lines = [input(0, &ring)];
        let out = run(&lines, TINY_GSD);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].count, 1);
        assert_eq!(*out[0].geom, ring);
    }

    #[test]
    fn multilinestring_passes_through_as_singleton() {
        let mls = Geometry::MultiLineString(MultiLineString::new(vec![
            LineString::from(vec![(0.0, 0.0), (100.0, 0.0)]),
            LineString::from(vec![(300.0, 0.0), (400.0, 0.0)]),
        ]));
        let b = ls(&[(100.0, 0.0), (200.0, 0.0)]); // touches mls part 1's end
        let lines = [input(0, &mls), input(1, &b)];
        let out = run(&lines, TINY_GSD);
        assert_eq!(out.len(), 2, "true multi-part lines never chain");
        assert!(out.iter().all(|l| l.count == 1));
    }

    fn mls(parts: &[&[(f64, f64)]]) -> Geometry<f64> {
        Geometry::MultiLineString(MultiLineString::new(
            parts.iter().map(|p| LineString::from(p.to_vec())).collect(),
        ))
    }

    #[test]
    fn one_part_multilinestring_joins_as_its_line_does() {
        let a = mls(&[&[(0.0, 0.0), (100.0, 0.0)]]);
        let b = ls(&[(200.0, 0.0), (100.0, 0.0)]);
        // Empty parts hold nothing, so this is one line too.
        let c = mls(&[&[], &[(200.0, 0.0), (300.0, 0.0)], &[]]);
        let out = run(&[input(0, &a), input(1, &b), input(2, &c)], TINY_GSD);
        assert_eq!(out.len(), 1, "{out:?}");
        assert_eq!(out[0].count, 3);
        assert_eq!(
            coords_of(&out[0].geom),
            [(0.0, 0.0), (100.0, 0.0), (200.0, 0.0), (300.0, 0.0)]
        );
    }

    /// A join would drop the stray vertex, yet rank the line by a bbox that
    /// holds it.
    #[test]
    fn a_line_beside_a_one_vertex_part_passes_through() {
        let a = mls(&[&[(0.0, 0.0), (1.0, 0.0)], &[(100.0, 100.0)]]);
        let b = ls(&[(1.0, 0.0), (3.0, 0.0)]);
        let out = run(&[input(0, &a), input(1, &b)], TINY_GSD);
        assert_eq!(out.len(), 2, "{out:?}");
        assert_eq!((&*out[0].geom, &*out[1].geom), (&a, &b));
    }

    /// Two lines from 0.0 to -0.0 join by bits and dedupe by value.
    #[test]
    fn a_join_that_dedupes_to_one_vertex_does_not_panic() {
        let a = mls(&[&[(0.0, 0.0), (-0.0, 0.0)]]);
        let b = mls(&[&[(-0.0, 0.0), (-0.0, -0.0)]]);
        let lines = [input(0, &a), input(1, &b)];
        let chains = build_chains(&lines, 1.0, 0.0);
        assert_eq!(coords_of(&chains[0].geom), [(0.0, 0.0)]);
    }

    #[test]
    fn unjoined_or_partless_multilinestrings_keep_their_geometry() {
        for g in [
            mls(&[&[(0.0, 0.0), (100.0, 0.0)]]),
            mls(&[&[], &[(0.0, 0.0), (100.0, 0.0)]]),
            mls(&[&[(0.0, 0.0)], &[(100.0, 0.0)]]),
            mls(&[&[], &[(100.0, 0.0)]]),
            mls(&[&[]]),
            mls(&[]),
        ] {
            let touching = ls(&[(500.0, 0.0), (600.0, 0.0)]);
            let mut cfg = cfg();
            cfg.line_visibility = 0.0;
            let lines = [input(0, &g), input(1, &touching)];
            let out = coalesce_level_lines(
                &lines,
                TINY_GSD,
                Crs::Epsg3857,
                &cfg,
                &CoalesceParams::default(),
            );
            assert_eq!(out.len(), 2, "{out:?}");
            assert_eq!(*out[0].geom, g);
        }
    }

    proptest::proptest! {
        /// Lines wrapped in a one-part `MultiLineString`, all or some of
        /// them, chain as the plain lines do.
        #[test]
        fn wrapped_lines_chain_as_plain_ones(
            // A small jittered grid: shared, snappable and free ends.
            lines in proptest::collection::vec(
                proptest::collection::vec((0..5u8, 0..5u8, 0..3u8), 0..5),
                0..40,
            ),
            // 0: plain, 1: one part, 2: beside empty parts.
            wrap in proptest::collection::vec(0..3u8, 40),
            groups in 1..3u32,
            snap in proptest::sample::select(vec![0.0, 1.0, 3.0]),
            angle in proptest::sample::select(vec![0.0, 30.0, 60.0, 180.0]),
            gsd in proptest::sample::select(vec![1e-6, 1.0, 10.0]),
            visibility in proptest::sample::select(vec![0.0, 2.0]),
            budget in proptest::option::of((1..10usize, 0.5..2.0f64)),
        ) {
            let plain: Vec<LineString<f64>> = lines
                .iter()
                .map(|l| {
                    l.iter()
                        .map(|&(x, y, j)| {
                            (f64::from(x) * 10.0 + f64::from(j) * 0.4, f64::from(y) * 10.0)
                        })
                        .collect()
                })
                .collect();
            let chains = |wrap: &dyn Fn(usize) -> u8| {
                let geoms: Vec<Geometry<f64>> = plain
                    .iter()
                    .enumerate()
                    .map(|(i, l)| match wrap(i) {
                        0 => Geometry::LineString(l.clone()),
                        1 => MultiLineString::new(vec![l.clone()]).into(),
                        _ => MultiLineString::new(vec![
                            LineString::new(vec![]),
                            l.clone(),
                            LineString::new(vec![]),
                        ])
                        .into(),
                    })
                    .collect();
                let inputs: Vec<_> = geoms
                    .iter()
                    .enumerate()
                    .map(|(i, geom)| CoalesceInput {
                        index: i,
                        geom,
                        sort_key: (i % 3 > 0).then_some((i % 4) as f64),
                        group: i as u32 % groups,
                    })
                    .collect();
                let mut cfg = cfg();
                cfg.line_visibility = visibility;
                let params = params(snap, angle, budget);
                coalesce_level_lines(&inputs, gsd, Crs::Epsg3857, &cfg, &params)
                    .into_iter()
                    .map(|c| {
                        use geo::CoordsIter;
                        (c.rep, c.count, c.geom.coords_iter().collect::<Vec<_>>())
                    })
                    .collect::<Vec<_>>()
            };
            let want = chains(&|_| 0);
            proptest::prop_assert_eq!(&chains(&|_| 1), &want);
            proptest::prop_assert_eq!(&chains(&|i| wrap[i]), &want);
        }
    }

    // --- gate + thinning on chains (THE payoff ordering) ----------------------

    #[test]
    fn sub_visibility_fragments_survive_as_one_chain() {
        // gsd = 10 m, line_visibility = 2 => gate = 20 m. Five collinear 8 m
        // segments each fail the gate alone (8 < 20) but their 40 m chain
        // passes. An isolated 8 m segment far away is dropped.
        let segs: Vec<Geometry<f64>> = (0..5)
            .map(|i| ls(&[(i as f64 * 8.0, 0.0), ((i + 1) as f64 * 8.0, 0.0)]))
            .collect();
        let lone = ls(&[(10_000.0, 0.0), (10_008.0, 0.0)]);
        let mut lines: Vec<CoalesceInput> =
            segs.iter().enumerate().map(|(i, g)| input(i, g)).collect();
        lines.push(input(5, &lone));
        let out = run(&lines, 10.0);
        assert_eq!(out.len(), 1, "chain survives, lone fragment drops: {out:?}");
        assert_eq!(out[0].count, 5);
        let coords = coords_of(&out[0].geom);
        assert_eq!(coords.first(), Some(&(0.0, 0.0)));
        assert_eq!(coords.last(), Some(&(40.0, 0.0)));
    }

    #[test]
    fn thinning_keeps_one_chain_per_cell() {
        // gsd = 1000 m, line_thinning = 1 => 1000 m cells. Two disjoint
        // parallel chains whose centers share a cell: one winner.
        let a = ls(&[(0.0, 0.0), (900.0, 0.0)]);
        let b = ls(&[(0.0, 10.0), (900.0, 10.0)]);
        let lines = [input(0, &a), input(1, &b)];
        // Both pass the 2000 m gate? diag = 900 < 2000 -> both would drop.
        // Use a lenient gate for this test.
        let cfg = AssignConfig {
            line_visibility: 0.5, // gate 500 m < 900 m diag
            ..super::super::convert::ConvertOptions::pre_964().assign
        };
        let out =
            coalesce_level_lines(&lines, 1000.0, Crs::Epsg3857, &cfg, &params(1.0, 0.0, None));
        assert_eq!(out.len(), 1, "one chain per thinning cell: {out:?}");
    }

    #[test]
    fn longer_chain_wins_thinning_cell() {
        // Same cell, no sort keys: the longer (bigger diagonal) chain wins.
        let long = ls(&[(0.0, 0.0), (900.0, 0.0)]);
        let short = ls(&[(0.0, 10.0), (400.0, 10.0)]);
        let lines = [input(0, &long), input(1, &short)];
        let cfg = AssignConfig {
            line_visibility: 0.1,
            ..super::super::convert::ConvertOptions::pre_964().assign
        };
        let out =
            coalesce_level_lines(&lines, 1000.0, Crs::Epsg3857, &cfg, &params(1.0, 0.0, None));
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].rep, 0, "longer chain out-ranks in its cell");
    }

    // --- determinism / misc ----------------------------------------------------

    #[test]
    fn output_is_input_order_independent() {
        let a = ls(&[(0.0, 0.0), (100.0, 0.0)]);
        let b = ls(&[(100.0, 0.0), (200.0, 0.0)]);
        let c = ls(&[(500.0, 0.0), (600.0, 0.0)]);
        let l1 = [input(0, &a), input(1, &b), input(2, &c)];
        let l2 = [input(2, &c), input(1, &b), input(0, &a)];
        let mut o1 = run(&l1, TINY_GSD);
        let mut o2 = run(&l2, TINY_GSD);
        o1.sort_by_key(|l| l.rep);
        o2.sort_by_key(|l| l.rep);
        assert_eq!(o1, o2, "results independent of input order");
    }

    #[test]
    fn chain_budget_caps_survivors_by_priority() {
        // Three disjoint chains in separate thinning cells; a budget of 2
        // keeps the two highest-priority (longest) ones.
        let long = ls(&[(0.0, 0.0), (5000.0, 0.0)]);
        let mid = ls(&[(0.0, 20_000.0), (3000.0, 20_000.0)]);
        let short = ls(&[(0.0, 40_000.0), (1000.0, 40_000.0)]);
        let lines = [input(0, &long), input(1, &mid), input(2, &short)];
        let cfg = AssignConfig {
            line_visibility: 0.1,
            ..AssignConfig::default()
        };
        let all =
            coalesce_level_lines(&lines, 1000.0, Crs::Epsg3857, &cfg, &params(1.0, 0.0, None));
        assert_eq!(all.len(), 3, "no budget keeps all: {all:?}");
        let cut = coalesce_level_lines(
            &lines,
            1000.0,
            Crs::Epsg3857,
            &cfg,
            &params(1.0, 0.0, Some((2, 1.0))),
        );
        assert_eq!(cut.len(), 2, "budget of 2 binds: {cut:?}");
        let reps: Vec<usize> = cut.iter().map(|c| c.rep).collect();
        assert_eq!(reps, vec![0, 1], "lowest-priority (shortest) chain drops");
    }

    #[test]
    fn empty_input_is_noop() {
        assert!(run(&[], 10.0).is_empty());
    }

    // --- #449 memory accounting --------------------------------------------

    #[test]
    fn collected_line_bytes_counts_slot_plus_coordinates() {
        let slot = 56;
        let two = ls(&[(0.0, 0.0), (1.0, 0.0)]);
        assert_eq!(collected_line_bytes(&two), slot + 2 * 16);
        let five = ls(&[(0.0, 0.0), (1.0, 0.0), (2.0, 0.0), (3.0, 0.0), (4.0, 0.0)]);
        assert_eq!(collected_line_bytes(&five), slot + 5 * 16);
        // MultiLineStrings are collected too (they pass through as
        // singletons), and every part's coordinates are retained.
        let mls = Geometry::MultiLineString(MultiLineString::new(vec![
            LineString::from(vec![(0.0, 0.0), (1.0, 0.0)]),
            LineString::from(vec![(3.0, 0.0), (4.0, 0.0), (5.0, 0.0)]),
        ]));
        assert_eq!(collected_line_bytes(&mls), slot + 5 * 16);
    }

    /// The byte model is pinned to fixed constants (so the coalescing verdict
    /// cannot drift across `geo` versions), but it must still cover the real
    /// layout: if `Geometry<f64>` or `Coord<f64>` ever grows past the model,
    /// revisit `COALESCE_MODEL_*_BYTES` deliberately — changing them changes
    /// which inputs get coalesced.
    #[test]
    fn geometry_slot_model_covers_the_real_slot() {
        assert!(
            std::mem::size_of::<Geometry<f64>>() as u64 <= COALESCE_MODEL_SLOT_BYTES,
            "Geometry<f64> is {} B, over the fixed {COALESCE_MODEL_SLOT_BYTES} B model",
            std::mem::size_of::<Geometry<f64>>()
        );
        assert_eq!(
            std::mem::size_of::<geo::Coord<f64>>() as u64,
            COALESCE_MODEL_COORD_BYTES
        );
        // 512 B/line is the byte limb's per-line budget: 56 + 16 × 28.5 —
        // the "~28 vertices/line" threshold the docs quote.
        let per_line = |v: u64| COALESCE_MODEL_SLOT_BYTES + v * COALESCE_MODEL_COORD_BYTES;
        assert!(per_line(28) < COALESCE_NOMINAL_BYTES_PER_LINE);
        assert!(per_line(29) > COALESCE_NOMINAL_BYTES_PER_LINE);
    }

    /// The model must be monotone in coordinate count — the property the
    /// streaming ceiling relies on to stop collecting at the same line on
    /// every run.
    #[test]
    fn collected_line_bytes_is_monotone_in_vertices() {
        let mut prev = 0;
        for n in 2..12 {
            let coords: Vec<(f64, f64)> = (0..n).map(|i| (i as f64, 0.0)).collect();
            let bytes = collected_line_bytes(&ls(&coords));
            assert!(bytes > prev, "{n} vertices: {bytes} !> {prev}");
            prev = bytes;
        }
    }

    #[test]
    fn degenerate_single_point_line_is_gated_out() {
        let dot = Geometry::LineString(LineString::new(vec![Coord { x: 1.0, y: 1.0 }]));
        let lines = [input(0, &dot)];
        let out = run(&lines, 10.0);
        assert!(out.is_empty(), "zero-diagonal chain fails the gate");
    }
}

/// Golden differential for the chain builder (#570 / #579 review).
///
/// #570 rewrote the chain builder's internals (borrowed coordinate runs, a
/// sorted incidence list instead of a node `HashMap`, position-indexed
/// priorities) with the claim that output is unchanged. This pins that claim:
/// 1500 seeded hostile cases (shared endpoints of degree 2 to 4+, duplicate
/// and reversed-duplicate lines, zero-length and one-vertex lines, closed
/// self-touching rings, repeated vertices, `MultiLineStrings`, antimeridian
/// coordinates, NaN/inf/-0.0, mixed groups and sort keys, shuffled indices,
/// every junction/snap/budget/gate setting) digest to the value the
/// pre-#570 builder produced. The same generator was also run for 40,000
/// cases (up to 20,000 lines each) against the pre-#570 code directly, with
/// identical results. A change to this digest is an output change.
#[cfg(test)]
mod golden_digest {
    use super::*;
    use geo::{Coord, MultiLineString};

    struct Lcg(u64);
    impl Lcg {
        fn next(&mut self) -> u64 {
            self.0 = self
                .0
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            self.0 >> 33
        }
        fn below(&mut self, n: u64) -> u64 {
            self.next() % n
        }
        fn f(&mut self) -> f64 {
            (self.next() as f64) / ((1u64 << 31) as f64)
        }
    }

    fn pt(r: &mut Lcg, grid: u64, scale: f64, mode: u64) -> Coord<f64> {
        let base = Coord {
            x: (r.below(grid) as f64) * scale,
            y: (r.below(grid) as f64) * scale,
        };
        match mode {
            // antimeridian: x near +180 or -180
            1 => Coord {
                x: if r.below(2) == 0 {
                    179.9 + base.x * 1e-3
                } else {
                    -179.9 - base.x * 1e-3
                },
                y: base.y * 1e-3,
            },
            // jittered: exercises the snap phase
            2 => Coord {
                x: base.x + (r.f() - 0.5) * scale * 0.3,
                y: base.y + (r.f() - 0.5) * scale * 0.3,
            },
            // non-finite sprinkled in
            3 if r.below(30) == 0 => Coord {
                x: [f64::NAN, f64::INFINITY, -0.0][r.below(3) as usize],
                y: base.y,
            },
            _ => base,
        }
    }

    fn gen_geoms(r: &mut Lcg, n: usize, scale: f64, mode: u64) -> Vec<Geometry<f64>> {
        let grid = 2 + r.below(12);
        let mut out: Vec<Geometry<f64>> = Vec::with_capacity(n);
        for _ in 0..n {
            let k = r.below(20);
            let g = match k {
                0 => {
                    let p = pt(r, grid, scale, mode);
                    Geometry::LineString(LineString::new(vec![p, p]))
                }
                1 if !out.is_empty() => out[r.below(out.len() as u64) as usize].clone(),
                2 if !out.is_empty() => match &out[r.below(out.len() as u64) as usize] {
                    Geometry::LineString(ls) => {
                        let mut c = ls.0.clone();
                        c.reverse();
                        Geometry::LineString(LineString::new(c))
                    }
                    g => g.clone(),
                },
                3 => {
                    let a = pt(r, grid, scale, mode);
                    let b = pt(r, grid, scale, mode);
                    let c = pt(r, grid, scale, mode);
                    Geometry::LineString(LineString::new(vec![a, b, c, a]))
                }
                4 => Geometry::MultiLineString(MultiLineString::new(vec![LineString::new(vec![
                    pt(r, grid, scale, mode),
                    pt(r, grid, scale, mode),
                ])])),
                5 => Geometry::LineString(LineString::new(vec![pt(r, grid, scale, mode)])),
                6 => {
                    let a = pt(r, grid, scale, mode);
                    let b = pt(r, grid, scale, mode);
                    let c = pt(r, grid, scale, mode);
                    Geometry::LineString(LineString::new(vec![a, a, b, b, c, c]))
                }
                7 => Geometry::LineString(LineString::new(vec![])),
                _ => {
                    let nv = 2 + r.below(4) as usize;
                    let mut v = vec![pt(r, grid, scale, mode)];
                    for _ in 1..nv - 1 {
                        v.push(Coord {
                            x: v[0].x + r.f() * scale,
                            y: v[0].y + r.f() * scale,
                        });
                    }
                    v.push(pt(r, grid, scale, mode));
                    Geometry::LineString(LineString::new(v))
                }
            };
            out.push(g);
        }
        out
    }

    /// One seeded case: returns the coalesced output and how many chains
    /// merged two or more lines.
    fn run_case(seed: u64) -> (Vec<CoalescedLine<'static>>, usize) {
        let mut r = Lcg(seed ^ 0x9E37_79B9_7F4A_7C15);
        let big = seed.is_multiple_of(97);
        let n = 1 + r.below(if big { 2000 } else { 150 }) as usize;
        let mode = r.below(4);
        let scale = [1.0, 10.0, 1000.0, 0.001][r.below(4) as usize];
        let geoms = gen_geoms(&mut r, n, scale, mode);
        let ngroups = 1 + r.below(3) as u32;
        let mut idx: Vec<usize> = (0..n).map(|i| i * 3 + 7).collect();
        if r.below(2) == 0 {
            for i in (1..n).rev() {
                let j = r.below(i as u64 + 1) as usize;
                idx.swap(i, j);
            }
        }
        let sks: Vec<Option<f64>> = (0..n)
            .map(|_| match r.below(4) {
                0 => None,
                1 => Some(1.0),
                _ => Some(r.below(5) as f64),
            })
            .collect();
        let groups: Vec<u32> = (0..n).map(|_| r.below(ngroups as u64) as u32).collect();
        let lines: Vec<CoalesceInput<'_>> = (0..n)
            .map(|i| CoalesceInput {
                index: idx[i],
                geom: &geoms[i],
                sort_key: sks[i],
                group: groups[i],
            })
            .collect();
        let snap = [0.0, 0.5, 1.0, 3.0][r.below(4) as usize];
        let junction = [0.0, 0.0, 20.0, 45.0, 90.0, 180.0][r.below(6) as usize];
        let budget = if r.below(3) == 0 {
            Some((1 + r.below(20) as usize, 0.5 + r.f()))
        } else {
            None
        };
        let gsd = [0.0, 1e-6, 0.5, 5.0, 100.0, 5000.0][r.below(6) as usize];
        let crs = if mode == 1 || r.below(2) == 0 {
            Crs::Epsg4326
        } else {
            Crs::Epsg3857
        };
        let mut cfg = super::super::convert::ConvertOptions::pre_964().assign;
        if r.below(3) == 0 {
            cfg.line_visibility = 0.0;
        }
        if r.below(3) == 0 {
            cfg.line_thinning = 0.0;
        }
        let params = CoalesceParams {
            snap_gsd_factor: snap,
            junction_angle_deg: junction,
            budget,
        };
        let out = coalesce_level_lines(&lines, gsd, crs, &cfg, &params);
        let merged = out.iter().filter(|c| c.count > 1).count();
        (out, merged)
    }

    /// FNV-1a over every rep, count and coordinate bit pattern.
    fn digest(out: &[CoalescedLine]) -> u64 {
        use geo::coords_iter::CoordsIter;
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        let mut eat = |v: u64| {
            for b in v.to_le_bytes() {
                h ^= u64::from(b);
                h = h.wrapping_mul(0x0100_0000_01b3);
            }
        };
        eat(out.len() as u64);
        for c in out {
            eat(c.rep as u64);
            eat(c.count as u64);
            eat(c.geom.coords_count() as u64);
            for p in c.geom.coords_iter() {
                eat(p.x.to_bits());
                eat(p.y.to_bits());
            }
        }
        h
    }

    #[test]
    fn hostile_cases_match_the_pre_570_chain_builder() {
        let mut h: u64 = 0;
        let mut merged = 0;
        for seed in 0..1500 {
            let (out, m) = run_case(seed);
            merged += m;
            h = h.rotate_left(7) ^ digest(&out);
        }
        // #850 re-pinned both: the chain budget's cells are laid in Web
        // Mercator and shared out in Z-order with a running total, and a
        // tile it would empty keeps one chain, so it keeps other chains.
        // One-part `MultiLineString`s joining re-pinned both again: to what the
        // same cases give with those lines unwrapped.
        assert_eq!(merged, 10288, "the generator must keep exercising joins");
        assert_eq!(
            h, 0x8368_f608_1275_8151,
            "chain builder output changed against the pre-#570 golden digest"
        );
    }
}

#[cfg(test)]
mod phase1_cost_tests {
    use super::*;

    fn junction(d: usize) -> Vec<Geometry<f64>> {
        (0..d)
            .map(|i| {
                let theta = std::f64::consts::TAU * i as f64 / d as f64;
                Geometry::LineString(LineString::from(vec![(0., 0.), (theta.cos(), theta.sin())]))
            })
            .collect()
    }

    fn measure_junction(d: usize) -> u64 {
        let geoms = junction(d);
        let lines: Vec<_> = geoms
            .iter()
            .enumerate()
            .map(|(index, geom)| CoalesceInput {
                index,
                geom,
                sort_key: None,
                group: 0,
            })
            .collect();
        JUNCTION_WORK.with(|w| w.set((0, 0)));
        let chains = build_chains(&lines, 0., 30.);
        let (pairs, candidates) = JUNCTION_WORK.with(std::cell::Cell::get);
        eprintln!(
            "JUNCTION degree={d} pairs={pairs} candidates={candidates} chains={}",
            chains.len()
        );
        pairs
    }

    #[test]
    fn phase1_junction_candidate_growth_bound() {
        for d in [100usize, 1_000, 10_000] {
            let work = measure_junction(d);
            let bound = 8 * d as u64 * u64::from(d.ilog2() + 1);
            assert!(work <= bound, "#608 d={d}: {work} pairs exceed {bound}");
        }
    }
}
#[cfg(test)]
mod lazy_pairing_tests {
    use super::*;
    use geo::CoordsIter;

    #[test]
    fn indexed_pairs_match_sorted_pairs_including_rounded_ties() {
        let mut state = 9u64;
        for n in [32, 33, 64, 127] {
            for seed in 0..100 {
                let dirs: Vec<_> = (0..n)
                    .map(|i| {
                        state ^= state << 13;
                        state ^= state >> 7;
                        state ^= state << 17;
                        let angle = if seed % 4 == 0 {
                            (i % 4) as f64 * std::f64::consts::FRAC_PI_2
                        } else if seed % 4 == 1 {
                            (i % 2) as f64 * std::f64::consts::PI + (state % 5) as f64 * 1e-10
                        } else {
                            (state >> 11) as f64 / (1u64 << 53) as f64 * std::f64::consts::TAU
                        };
                        if i % 19 == 0 {
                            None
                        } else {
                            Some((angle.cos(), angle.sin()))
                        }
                    })
                    .collect();
                let pieces: Vec<_> = (0..n)
                    .map(|i| if seed % 3 == 0 { i / 2 } else { i })
                    .collect();
                for angle in [1e-9, 10., 30., 90., 180.] {
                    assert_eq!(
                        lazy_junction_pairs(&dirs, &pieces, angle),
                        sorted_junction_pairs(&dirs, &pieces, angle),
                        "n={n} seed={seed} angle={angle}"
                    );
                }
            }
        }
        for direction in [(0., 0.), (-0., 1.), (f64::NAN, 1.), (f64::INFINITY, 0.)] {
            let dirs = vec![Some(direction); 64];
            let pieces: Vec<_> = (0..64).collect();
            for angle in [30., 90., 180.] {
                assert_eq!(
                    lazy_junction_pairs(&dirs, &pieces, angle),
                    sorted_junction_pairs(&dirs, &pieces, angle)
                );
            }
        }
    }

    /// The reference pairing measures each unordered pair of incidences once.
    #[test]
    fn sorted_junction_pairs_measures_each_pair_once() {
        let dirs = [
            Some((1., 0.)),
            Some((0., 1.)),
            Some((-1., 0.)),
            Some((0., -1.)),
        ];
        JUNCTION_WORK.with(|w| w.set((0, 0)));
        let pairs = sorted_junction_pairs(&dirs, &[0, 1, 2, 3], 30.);
        assert_eq!(pairs, vec![(0, 2), (1, 3)]);
        assert_eq!(JUNCTION_WORK.with(std::cell::Cell::get), (6, 2));
    }

    #[test]
    fn duplicate_directions_use_linear_heap_work() {
        for n in [100usize, 1000, 10000] {
            let dirs: Vec<_> = (0..n)
                .map(|i| Some((if i < n / 2 { 1. } else { -1. }, 0.)))
                .collect();
            let pieces: Vec<_> = (0..n).collect();
            JUNCTION_WORK.with(|w| w.set((0, 0)));
            let actual = lazy_junction_pairs(&dirs, &pieces, 30.);
            let (pairs, candidates) = JUNCTION_WORK.with(std::cell::Cell::get);
            assert!(
                pairs <= 4 * n as u64 && candidates <= 4 * n as u64,
                "duplicate n={n}: {pairs} / {candidates}"
            );
            assert_eq!(
                actual,
                (0..n / 2).map(|i| (i, i + n / 2)).collect::<Vec<_>>()
            );
        }
    }

    type ChainBits = (Vec<usize>, Vec<(u64, u64)>);

    fn bits(chains: &[RawChain]) -> Vec<ChainBits> {
        chains
            .iter()
            .map(|c| {
                (
                    c.members.to_vec(),
                    c.geom
                        .coords_iter()
                        .map(|p| (p.x.to_bits(), p.y.to_bits()))
                        .collect(),
                )
            })
            .collect()
    }

    fn check_chains(geoms: &[Geometry<f64>], groups: bool) {
        let inputs: Vec<_> = geoms
            .iter()
            .enumerate()
            .map(|(i, g)| CoalesceInput {
                index: i,
                geom: g,
                sort_key: None,
                group: if groups { (i % 3) as u32 } else { 0 },
            })
            .collect();
        for snap in [0., 0.2, 10.] {
            for angle in [0., 30.] {
                let actual = build_chains(&inputs, snap, angle);
                BASELINE_JUNCTION.with(|v| v.set(true));
                let expected = build_chains(&inputs, snap, angle);
                BASELINE_JUNCTION.with(|v| v.set(false));
                assert_eq!(
                    bits(&actual),
                    bits(&expected),
                    "groups={groups} snap={snap} angle={angle}"
                );
            }
        }
    }

    #[test]
    fn indexed_chains_match_baseline_on_network_fixtures() {
        let mut star = Vec::new();
        for i in 0..1000 {
            let a = i as f64 / 1000. * std::f64::consts::TAU;
            star.push(Geometry::LineString(LineString::from(vec![
                (0., 0.),
                (a.cos(), a.sin()),
            ])));
        }
        check_chains(&star, false);
        check_chains(&star, true);
        let mut grid = Vec::new();
        for x in 0..16 {
            for y in 0..16 {
                if x < 15 {
                    grid.push(Geometry::LineString(LineString::from(vec![
                        (x as f64, y as f64),
                        ((x + 1) as f64, y as f64),
                    ])));
                }
                if y < 15 {
                    grid.push(Geometry::LineString(LineString::from(vec![
                        (x as f64, y as f64),
                        (x as f64, (y + 1) as f64),
                    ])));
                }
            }
        }
        check_chains(&grid, false);
        check_chains(&grid, true);
        let mut ties = Vec::new();
        for i in 0..128 {
            let p = match i % 4 {
                0 => (1., 0.),
                1 => (-1., -0.),
                2 => (0., 1.),
                _ => (-0., -1.),
            };
            ties.push(Geometry::LineString(LineString::from(vec![(0., 0.), p])));
        }
        ties.push(Geometry::LineString(LineString::from(vec![
            (0., 0.),
            (0., 0.),
        ])));
        ties.push(Geometry::LineString(LineString::from(vec![
            (0., 0.),
            (1., 0.),
            (0., 0.),
        ])));
        check_chains(&ties, false);
        check_chains(&ties, true);
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../tests/fixtures/realdata/road-detections.parquet");
        let builder = tylertoo_io::open_parquet(std::fs::File::open(path).unwrap()).unwrap();
        let schema = builder.schema().clone();
        let idx = schema.index_of("geometry").unwrap();
        let mut roads = Vec::new();
        for batch in builder.build().unwrap() {
            let batch = batch.unwrap();
            let array =
                geoarrow::array::from_arrow_array(batch.column(idx).as_ref(), schema.field(idx))
                    .unwrap();
            crate::batch_processor::extract_geometries_from_array(
                array.as_ref(),
                &mut roads,
                &crate::diagnostics::Diagnostics::default(),
            )
            .unwrap();
        }
        check_chains(&roads, false);
        check_chains(&roads, true);
    }
}

/// #851: the chain stage's per-level transient, pinned in bytes. Each level
/// of a ladder runs this stage at once, over the whole line scratch, so its
/// peak multiplies by the levels built together. dhat's heap stats are
/// process-global, so the bound is asserted only under nextest's
/// process-per-test mode (as in `export/encode_cost_tests.rs`).
#[cfg(all(test, feature = "dhat-heap"))]
mod chain_stage_cost_tests {
    use super::*;

    /// One level's chain-stage live peak over the fixture's exact pieces at
    /// `gsd_m`, and the level's chain count; `None` outside nextest.
    fn level_chain_stage_peak(gsd_m: f64) -> Option<(usize, usize, usize)> {
        if std::env::var_os("NEXTEST_EXECUTION_MODE").as_deref()
            != Some(std::ffi::OsStr::new("process-per-test"))
        {
            eprintln!("skipped: the dhat peak is only valid with one test per process (nextest)");
            return None;
        }
        // Every other joint is a 1 cm gap: the exact join merges segment
        // pairs, the level's snap pass merges the pairs into strands.
        let geoms: Vec<Geometry<f64>> = (0..STRANDS)
            .flat_map(|s| {
                let y = s as f64 * 100.0;
                (0..SEGMENTS).map(move |k| {
                    let x0 = k as f64 * 10.0 + if k % 2 == 1 { 0.01 } else { 0.0 };
                    let x1 = (k + 1) as f64 * 10.0;
                    Geometry::LineString(LineString::from(vec![
                        (x0, y),
                        ((x0 + x1) / 2.0, y + 1.0),
                        (x1, y),
                    ]))
                })
            })
            .collect();
        let lines: Vec<CoalesceInput<'_>> = geoms
            .iter()
            .enumerate()
            .map(|(index, geom)| CoalesceInput {
                index,
                geom,
                sort_key: None,
                group: 0,
            })
            .collect();
        let params = CoalesceParams {
            snap_gsd_factor: 1.0,
            junction_angle_deg: 0.0,
            ..CoalesceParams::default()
        };
        let exact = ExactChains::new(lines, 0.0, SortDirection::Desc);
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(2)
            .build()
            .unwrap();
        let (peak, chains) = pool.install(|| {
            let profiler = dhat::Profiler::builder().testing().build();
            let base = dhat::HeapStats::get().curr_bytes;
            let chains = coalesce_level_lines_with(
                &exact,
                gsd_m,
                Crs::Epsg3857,
                &AssignConfig::default(),
                &params,
            )
            .len();
            let peak = dhat::HeapStats::get().max_bytes - base;
            drop(profiler);
            (peak, chains)
        });
        // Per strand, segments 0 and 9 stay single and 1-8 pair up: 6.
        let pieces = exact.pieces.len();
        assert_eq!(pieces, STRANDS * 6);
        eprintln!(
            "level chain stage peak at gsd {gsd_m}: {peak} B, {} B per exact piece; {chains} chains",
            peak / pieces
        );
        Some((peak, pieces, chains))
    }

    #[test]
    fn level_chain_stage_peak_live_bytes_is_bounded() {
        let Some((peak, pieces, chains)) = level_chain_stage_peak(1.0) else {
            return;
        };
        assert_eq!(chains, STRANDS, "the snap pass joins each strand");
        assert!(
            peak <= pieces * PEAK_BYTES_PER_PIECE,
            "level chain stage peak {peak} B over {} B per exact piece",
            PEAK_BYTES_PER_PIECE
        );
    }

    /// A level whose snap tolerance closes no gap keeps every exact piece as
    /// its own chain, so the level's chain list is as long as the join's.
    #[test]
    fn unsnapped_level_chain_stage_peak_live_bytes_is_bounded() {
        let Some((peak, pieces, chains)) = level_chain_stage_peak(1e-6) else {
            return;
        };
        assert_eq!(chains, pieces, "no gap closes at this tolerance");
        assert!(
            peak <= pieces * UNSNAPPED_PEAK_BYTES_PER_PIECE,
            "level chain stage peak {peak} B over {} B per exact piece",
            UNSNAPPED_PEAK_BYTES_PER_PIECE
        );
    }

    const STRANDS: usize = 20_000;
    const SEGMENTS: usize = 10;

    /// Bytes per exact piece one level's chain stage may hold at once when
    /// every piece stays its own chain. Measured 217 B with the chains
    /// consumed as assembled and thinning ranking in place (249 B before).
    const UNSNAPPED_PEAK_BYTES_PER_PIECE: usize = 230;

    /// Bytes per exact-join piece one level's chain stage may hold at once.
    /// Measured 109 B with flat walks and 24 B incidents (163 B before them,
    /// 237 B before #851).
    const PEAK_BYTES_PER_PIECE: usize = 115;
}
