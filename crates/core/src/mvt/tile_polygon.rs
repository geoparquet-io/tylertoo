//! The one owner of "a polygon that leaves the encoder is valid in tile
//! integer space" (#748).
//!
//! Every polygonal MVT feature is encoded by [`super::encode_tile_polygons`],
//! and that function hands its parts to [`finalize_polygons`] first, whatever
//! produced them: a plain encode, the merge valve's cached unions (#758), a
//! placeholder square or a `--verbatim` polygon. The part unions in front of it
//! ([`super::resolve_part_overlaps`], #383) are a fast path for multipolygons
//! whose parts overlap; whatever reaches this module is checked here
//! regardless.
//!
//! [`finalize_polygons`] checks the feature as one OGC MultiPolygon with
//! exact integer tests ([`check_polygons`]), the same rules GEOS's
//! `IsValidOp` (and so `shapely.is_valid`) applies to the decoded tile. The
//! usual outcome is "valid", and the parts go out untouched: a valid polygon
//! pays one check and nothing else. A feature that fails is repaired
//! by an `i_overlay` union on the tile's own integer grid
//! ([`repair_polygons`]). The overlay receives the original rings: splitting
//! pinches first can discard recoverable fill in crossings and zero-area rings.
//!
//! The result is checked again, and one that still fails is counted
//! (through the run diagnostics) and logged, never passed over in silence.
//!
//! DIVERGENCE FROM TIPPECANOE: tippecanoe runs every polygon of every tile
//! through wagyu (`clean_or_clip_poly` in `clip.cpp`: a `clip_type_union` with
//! `fill_type_positive` over the snapped rings) unconditionally. We union
//! with the same fill rule (`FillRule::Positive`: outer rings count +1, holes
//! -1, a point is filled when its count is above zero), but only for
//! features the exact check rejects, so a valid polygon keeps its vertices
//! exactly as quantized instead of being re-traced. The engine is `i_overlay`'s
//! integer overlay rather than wagyu.
//!
//! DIVERGENCE FROM TIPPECANOE: a zero-shoelace ring has no net winding to
//! normalize for positive fill. Resolve its nonzero fill first, then apply
//! its exterior/hole role to the resolved contours. This preserves both
//! crossing lobes regardless of direction or starting vertex, rather than
//! choosing one arbitrarily as a raw positive-fill union would.

use super::{edge_box, ring_area2, ring_box, segments_cross_or_overlap, segments_meet, TileRing};
use crate::box_pairs::{any_meeting_pair, first_swept_pair, par_meeting_pairs, PAR_BOXES};
use crate::ioverlay_clip::SERIAL_SOLVER;
use i_overlay::core::fill_rule::FillRule;
use i_overlay::core::overlay::{ContourDirection, IntOverlayOptions, Overlay, ShapeType};
use i_overlay::core::overlay_rule::OverlayRule;
use i_overlay::core::solver::{Solver, Strategy};
use i_overlay::i_float::int::point::IntPoint;
use i_overlay::i_shape::int::shape::IntShapes;
use std::collections::HashMap;

use crate::diagnostics::Diagnostic;
use crate::diagnostics::PolygonRepairKind as Defect;

/// Make a feature's polygons valid in tile integer space: the single gate
/// every polygonal MVT geometry passes (see the module docs).
///
/// `parts` are the feature's polygons, each an exterior followed by its
/// holes, every ring closed (first == last). Orientation does not matter:
/// [`super::encode_tile_ring`] orients each ring by its role. Returns the
/// parts unchanged when they already form a valid OGC MultiPolygon, else the
/// repaired parts (possibly empty: a feature whose rings all collapsed has
/// no area at this zoom).
pub(crate) fn finalize_polygons(
    parts: Vec<Vec<TileRing>>,
    diagnostics: &crate::diagnostics::Diagnostics,
) -> Vec<Vec<TileRing>> {
    match finalize(parts) {
        Finalized::Valid(parts) => parts,
        Finalized::Repaired(repair) => {
            repair.record(diagnostics);
            repair.parts
        }
    }
}

/// What [`finalize_polygons`] decided for a feature, so a caller that meets
/// the same parts again (the merge valve's next pass, #758) can replay the
/// verdict instead of checking and repairing them again.
pub(crate) enum Finalized {
    /// Already valid: the parts go out as they came.
    Valid(Vec<Vec<TileRing>>),
    Repaired(Repair),
}

/// A feature [`finalize`] repaired: its new parts, and what it reports.
pub(crate) struct Repair {
    pub(crate) parts: Vec<Vec<TileRing>>,
    defect: Defect,
    /// The repaired parts still fail the check.
    still_invalid: bool,
}

impl Repair {
    /// The diagnostics [`finalize_polygons`] records for this feature.
    pub(crate) fn record(&self, diagnostics: &crate::diagnostics::Diagnostics) {
        diagnostics.record(Diagnostic::PolygonRepaired {
            count: 1,
            kind: self.defect,
        });
        if self.still_invalid {
            diagnostics.record(Diagnostic::InvalidAfterEncode { count: 1 });
        }
    }
}

/// [`finalize_polygons`] without recording anything: the verdict, and the
/// repair when there was one.
pub(crate) fn finalize(parts: Vec<Vec<TileRing>>) -> Finalized {
    crate::tile_trace::stage(crate::tile_trace::Stage::Finalize, || finalize_parts(parts))
}

/// [`finalize`]'s work, timed there as the valve's finalize stage.
fn finalize_parts(parts: Vec<Vec<TileRing>>) -> Finalized {
    if parts.is_empty() {
        return Finalized::Valid(parts);
    }
    let Err(defect) = check_polygons(&parts) else {
        return Finalized::Valid(parts);
    };
    let (repaired, passed) = repair_and_check(&parts);
    let still_invalid = !passed && polygons_invalid(&repaired);
    crate::tile_trace::note(crate::tile_trace::Count::Repaired);
    Finalized::Repaired(Repair {
        parts: repaired,
        defect,
        still_invalid,
    })
}

/// Rebuild `parts` as a valid MultiPolygon on the same integer grid: a
/// `i_overlay` union of every ring, exteriors counting +1 and holes -1 under
/// `FillRule::Positive` (tippecanoe's `fill_type_positive`), extracted with
/// the engine's OGC option so rings touch only where OGC allows.
///
/// So overlapping parts merge, a hole that snapped outside its exterior
/// (count -1) is dropped instead of becoming fill, a ring that folded over
/// itself keeps the area it encloses, and collapsed rings vanish. Coordinates
/// stay within the input's bounding box, which [`super::TILE_COORD_CLAMP`]
/// keeps well inside the i32 engine's ±2^30 range.
pub(crate) fn repair_polygons<P: AsRef<[TileRing]>>(parts: &[P]) -> Vec<Vec<TileRing>> {
    repair_and_check(parts).0
}

/// [`repair_polygons`], and whether the result already passed
/// [`check_polygons`] inside it.
fn repair_and_check<P: AsRef<[TileRing]>>(parts: &[P]) -> (Vec<Vec<TileRing>>, bool) {
    // i_overlay snaps intersections within one engine unit to endpoints.
    // A half-unit grid preserves small lobes (Madagascar ADM4, #779) until
    // extraction. Rounding those nodes can introduce fresh grid defects;
    // resolve those through the same kernel on the final grid when needed.
    let snapped = overlay_polygons(parts, 2);
    if polygons_invalid(&snapped) {
        (overlay_polygons(&snapped, 1), false)
    } else {
        (snapped, true)
    }
}

/// Input edges from which an overlay is worth a pool: `i_overlay` splits in
/// parallel above 32,000 segments and sorts in parallel above 65,536.
const GIANT_EDGES: usize = 1 << 16;

/// Threads for one giant overlay: its serial part makes more add little.
const GIANT_THREADS: usize = 16;

/// Threads the giant overlays of this process have between them. They are
/// beside the workers, whose callers sleep meanwhile: with [`GiantPool::claim`]'s
/// limit, a run has at most twice its workers busy.
#[expect(
    clippy::disallowed_types,
    reason = "#922: a process-wide thread bound; no diagnostic globals"
)]
static GIANT_BUSY: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// A share of [`GIANT_BUSY`], returned on drop.
struct GiantThreads(usize);

impl Drop for GiantThreads {
    fn drop(&mut self) {
        GIANT_BUSY.fetch_sub(self.0, std::sync::atomic::Ordering::Relaxed);
    }
}

/// A pool for one giant overlay.
struct GiantPool {
    pool: rayon::ThreadPool,
    _threads: GiantThreads,
}

impl GiantPool {
    /// Up to [`GIANT_THREADS`], unless other giants already have as many
    /// threads as the shared pool: then every core has work, and serial is as
    /// good.
    fn claim() -> Option<Self> {
        let workers = rayon::current_num_threads();
        let threads = GiantThreads(workers.min(GIANT_THREADS));
        // On refusal the drop takes the count back.
        let busy = GIANT_BUSY.fetch_add(threads.0, std::sync::atomic::Ordering::Relaxed);
        if threads.0 == 1 || busy + threads.0 > workers {
            return None;
        }
        let pool = rayon::ThreadPoolBuilder::new().num_threads(threads.0);
        Some(Self {
            pool: pool.build().ok()?,
            _threads: threads,
        })
    }

    /// Run `work` on the pool, entered from a plain thread: the caller, a
    /// worker of the shared pool, then blocks without stealing. `None` where
    /// there is no thread to spare.
    fn run<T: Send>(&self, work: impl FnOnce() -> T + Send) -> Option<T> {
        std::thread::scope(|s| {
            let thread = std::thread::Builder::new();
            let entered = thread.spawn_scoped(s, || self.pool.install(work));
            let joined = entered.ok()?.join();
            Some(joined.unwrap_or_else(|panic| std::panic::resume_unwind(panic)))
        })
    }
}

/// The overlay's `Positive` union. A `giant` one uses `i_overlay`'s parallel
/// solver, which finds the same intersections in the same columns and sorts
/// to the same order, so the shapes are the same.
fn union_shapes(mut overlay: Overlay<i32>, giant: bool) -> IntShapes<i32> {
    if let Some(pool) = giant.then(GiantPool::claim).flatten() {
        #[cfg(test)]
        tests::GIANT_POOLS.with(|n| n.set(n.get() + 1));
        let serial = std::mem::replace(&mut overlay.solver, Solver::AUTO);
        let union = || overlay.overlay(OverlayRule::Subject, FillRule::Positive);
        if let Some(shapes) = pool.run(union) {
            return shapes;
        }
        overlay.solver = serial;
    }
    overlay.overlay(OverlayRule::Subject, FillRule::Positive)
}

fn overlay_polygons<P: AsRef<[TileRing]>>(parts: &[P], scale: i32) -> Vec<Vec<TileRing>> {
    overlay_polygons_from(parts, scale, FRAG_EDGES, GIANT_EDGES)
}

/// Input edges from which `i_overlay` splits by fragments, as it does by
/// itself above 32,000 segments. Every strategy finds the same intersections;
/// this one is the fastest from about here (#922).
const FRAG_EDGES: usize = 1 << 11;

/// [`overlay_polygons`], by fragments from `frag_edges` input edges and in
/// parallel from `giant_edges`.
fn overlay_polygons_from<P: AsRef<[TileRing]>>(
    parts: &[P],
    scale: i32,
    frag_edges: usize,
    giant_edges: usize,
) -> Vec<Vec<TileRing>> {
    let edges: usize = parts.iter().flat_map(|p| p.as_ref()).map(|r| r.len()).sum();
    let mut solver = SERIAL_SOLVER;
    if edges >= frag_edges {
        solver.strategy = Strategy::Frag;
    }
    let mut overlay: Overlay<i32> = Overlay::new_custom(edges, IntOverlayOptions::ogc(), solver);
    let mut contour: Vec<IntPoint<i32>> = Vec::new();
    for rings in parts.iter().map(AsRef::as_ref) {
        for (i, ring) in rings.iter().enumerate() {
            if ring.len() < 4 {
                continue;
            }
            // Exterior counts +1 (positive shoelace area), a hole -1.
            let want_positive = i == 0;
            let open = &ring[..ring.len() - 1];
            contour.clear();
            let area = ring_area2(ring);
            if (area > 0) == want_positive {
                contour.extend(
                    open.iter()
                        .map(|&(x, y)| IntPoint::new(x * scale, y * scale)),
                );
            } else {
                contour.extend(
                    open.iter()
                        .rev()
                        .map(|&(x, y)| IntPoint::new(x * scale, y * scale)),
                );
            }
            if area == 0 {
                // There is no orientation to normalize. Resolve all enclosed
                // fill before assigning the ring's role in the feature union.
                let mut options = IntOverlayOptions::ogc();
                options.output_direction = if want_positive {
                    ContourDirection::CounterClockwise
                } else {
                    ContourDirection::Clockwise
                };
                let shapes = Overlay::from_subj_custom(&contour, options, SERIAL_SOLVER)
                    .overlay(OverlayRule::Subject, FillRule::NonZero);
                overlay.add_source(&shapes, ShapeType::Subject);
            } else {
                overlay.add_contour(&contour, ShapeType::Subject);
            }
        }
    }
    let close = |c: Vec<IntPoint<i32>>| -> Option<TileRing> {
        let mut r: TileRing = c
            .into_iter()
            .map(|p| {
                let unit = |v: i32| super::snap_tile_coord(f64::from(v) / f64::from(scale));
                (unit(p.x), unit(p.y))
            })
            .collect();
        if r.len() < 3 {
            return None;
        }
        r.push(r[0]);
        Some(r)
    };
    let mut shells: Vec<Vec<TileRing>> = Vec::new();
    let mut holes: Vec<TileRing> = Vec::new();
    for shape in union_shapes(overlay, edges >= giant_edges) {
        let mut contours = shape.into_iter();
        if let Some(shell) = contours.next().and_then(close) {
            shells.push(vec![shell]);
            holes.extend(contours.filter_map(close));
        }
    }
    bind_holes(&mut shells, holes);
    shells
}

/// Attach each hole to the smallest exterior that contains it.
///
/// `i_overlay`'s OGC extraction traces every ring right but can attach a
/// hole to the wrong exterior (9.1:
/// `repair_binds_each_hole_to_the_exterior_that_contains_it`), so the
/// repair does the grouping itself. The overlay's rings do not cross, so
/// one point of a hole settles which exteriors contain it; a hole no
/// exterior contains has no fill around it and is dropped.
fn bind_holes(shells: &mut [Vec<TileRing>], holes: Vec<TileRing>) {
    if holes.is_empty() {
        return;
    }
    // Smallest shell first, the first of equal ones.
    let mut order: Vec<(i64, usize)> = shells
        .iter()
        .enumerate()
        .map(|(i, s)| (ring_area2(&s[0]).abs(), i))
        .collect();
    order.sort_unstable();
    let targets = first_containers(
        &holes.iter().collect::<Vec<_>>(),
        order.iter().map(|&(_, i)| &shells[i][0]),
    );
    for (hole, target) in holes.into_iter().zip(targets) {
        if let Some(k) = target {
            shells[order[k].1].push(hole);
        }
    }
}

/// For each of `rings`, the position of the first of `containers` it lies
/// inside. None of the rings may cross a container.
fn first_containers<'a>(
    rings: &[&TileRing],
    containers: impl Iterator<Item = &'a TileRing>,
) -> Vec<Option<usize>> {
    let boxes: Vec<_> = rings.iter().map(|r| ring_box(r)).collect();
    // Rings by min x, so a container considers only those starting in its x
    // range.
    let mut by_x: Vec<usize> = (0..rings.len()).collect();
    by_x.sort_unstable_by_key(|&k| boxes[k].0);
    let xs: Vec<i32> = by_x.iter().map(|&k| boxes[k].0).collect();
    let mut found: Vec<Option<usize>> = vec![None; rings.len()];
    for (i, container) in containers.enumerate() {
        let container_box = ring_box(container);
        let (lo, hi) = (
            xs.partition_point(|&x| x < container_box.0),
            xs.partition_point(|&x| x <= container_box.2),
        );
        let candidates: Vec<usize> = by_x[lo..hi]
            .iter()
            .copied()
            .filter(|&k| {
                #[cfg(test)]
                BIND_TESTS.with(|c| c.set(c.get() + 1));
                found[k].is_none() && box_within(boxes[k], container_box)
            })
            .collect();
        // Share one edge scan across the candidates. The exact locator also
        // retries boundary vertices when necessary.
        let near: Vec<&TileRing> = candidates.iter().map(|&k| rings[k]).collect();
        for (k, location) in candidates.into_iter().zip(locate_rings(&near, container)) {
            if location == Loc::Inside {
                found[k] = Some(i);
            }
        }
    }
    found
}

#[cfg(test)]
thread_local! {
    /// [`check_polygons`] calls on this thread.
    pub(super) static CHECKS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// Ring edges [`locate2`] and [`locate_points`] compared with a point on
    /// this thread, and one per edge walked.
    static LOCATE_STEPS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// Ring/container pairs [`first_containers`] considered on this thread.
    static BIND_TESTS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// One edge of the feature, with the ring it belongs to.
#[derive(Clone, Copy)]
struct Edge {
    a: (i32, i32),
    b: (i32, i32),
    /// Index into the flat ring list of [`check_polygons`].
    ring: u32,
    /// Position of the edge in its ring.
    pos: u32,
}

/// Where a point lies relative to a ring.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Loc {
    Inside,
    Outside,
    Boundary,
}

/// Is `parts` a valid OGC MultiPolygon in tile integer coordinates, as GEOS
/// judges the decoded tile? Exact integer arithmetic throughout; the first
/// defect found is returned.
///
/// One plane sweep over every edge of every ring finds self-touching rings,
/// rings or parts that cross or share an edge stretch, and the points where
/// rings of one polygon touch (a cycle of those touches disconnects the
/// interior). Once nothing crosses, one point per ring settles the nesting
/// rules: every hole inside its exterior, no hole in another hole, no part
/// inside another part's fill.
pub(crate) fn check_polygons<P: AsRef<[TileRing]>>(parts: &[P]) -> Result<(), Defect> {
    check(parts, Mode::First)
}

/// Does [`check_polygons`] find a defect? The same answer without naming
/// which defect, so the x-order sweep that names it is skipped (#908).
pub(crate) fn polygons_invalid<P: AsRef<[TileRing]>>(parts: &[P]) -> bool {
    check(parts, Mode::Any).is_err()
}

/// Does `[a, b]` fail [`check_polygons`], given that each part alone passes
/// it? Only what lies between the parts can fail then: their rings cross,
/// share an edge stretch or cross at a shared point, or one lies in the
/// other's fill. Only the edges inside the other part's box are swept (#908).
pub(crate) fn parts_cross(a: &[TileRing], b: &[TileRing]) -> bool {
    if let ([a], [b]) = (a, b) {
        if let Some(cross) = small_rings_cross(a, b) {
            return cross;
        }
    }
    check(&[a, b], Mode::Between).is_err()
}

/// [`parts_cross`] of two parts of one ring each, or `None` when it takes
/// the whole check to tell: a ring reaches the other's box with too many
/// edges, or the two only touch, or one's box holds the other's.
/// PERF (#870): most neighbours in a coverage share an edge, which one
/// look at a few edges finds.
fn small_rings_cross(a: &TileRing, b: &TileRing) -> Option<bool> {
    let (box_a, box_b) = (ring_box(a), ring_box(b));
    let near = |ring: &TileRing, other| {
        let mut edges = [((0, 0), (0, 0)); PAIRWISE_EDGES];
        let mut n = 0;
        for w in ring.windows(2) {
            if boxes_meet(edge_box(w[0], w[1]), other) {
                *edges.get_mut(n)? = (w[0], w[1]);
                n += 1;
            }
        }
        Some((edges, n))
    };
    let ((near_a, na), (near_b, nb)) = (near(a, box_b)?, near(b, box_a)?);
    let mut touch = false;
    for &s in &near_a[..na] {
        for &t in &near_b[..nb] {
            if boxes_meet(edge_box(s.0, s.1), edge_box(t.0, t.1)) {
                if segments_cross_or_overlap(s, t) {
                    return Some(true);
                }
                touch |= touch_point(s, t).is_some();
            }
        }
    }
    (!touch && !box_within(box_a, box_b) && !box_within(box_b, box_a)).then_some(false)
}

/// What [`check`] looks for.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    /// Every defect; the one the x-order sweep finds first is returned.
    First,
    /// Every defect; any one is returned.
    Any,
    /// Two parts, each valid alone: only defects between them.
    Between,
}

/// Edges from which [`check`] sweeps on rayon's workers.
const PAR_CHECK_EDGES: usize = 16 * PAR_BOXES;

/// [`check_polygons`] in the given [`Mode`].
#[expect(
    clippy::disallowed_types,
    reason = "#779: one sweep's early stop; no diagnostic globals"
)]
fn check<P: AsRef<[TileRing]>>(parts: &[P], mode: Mode) -> Result<(), Defect> {
    #[cfg(test)]
    CHECKS.with(|c| c.set(c.get() + 1));
    // The usual feature, one polygon without holes: only the ring's own
    // rules apply, and the sweep runs on the ring itself, without the
    // ring/part bookkeeping the general case needs.
    if let [only] = parts {
        if let [ring] = only.as_ref() {
            return check_lone_ring(ring);
        }
    }
    // Flat ring list, and the part of each ring.
    let mut ring_part: Vec<u32> = Vec::new();
    let mut rings: Vec<&TileRing> = Vec::new();
    for (p, poly) in parts.iter().map(AsRef::as_ref).enumerate() {
        if poly.is_empty() {
            return Err(Defect::CollapsedRing);
        }
        for ring in poly {
            if ring.len() < 4 || ring.first() != ring.last() || ring_area2(ring) == 0 {
                return Err(Defect::CollapsedRing);
            }
            ring_part.push(p as u32);
            rings.push(ring);
        }
    }
    let between = mode == Mode::Between;
    if !between && rings.iter().any(|ring| folds_back(ring)) {
        return Err(Defect::RingSelfTouch);
    }

    // Between two parts, an edge outside the other part's exterior box
    // meets none of its edges.
    let part_boxes: Vec<_> = parts.iter().map(|p| ring_box(&p.as_ref()[0])).collect();
    let near = |part: u32, e: (i32, i32, i32, i32)| {
        !between || boxes_meet(e, part_boxes[1 - part as usize])
    };
    let mut edges: Vec<Edge> = Vec::with_capacity(rings.iter().map(|r| r.len() - 1).sum());
    for (k, ring) in rings.iter().enumerate() {
        edges.extend(
            ring.windows(2)
                .enumerate()
                .map(|(pos, w)| Edge {
                    a: w[0],
                    b: w[1],
                    ring: k as u32,
                    pos: pos as u32,
                })
                .filter(|e| near(ring_part[k], edge_box(e.a, e.b))),
        );
    }
    let boxes: Vec<_> = edges.iter().map(|e| edge_box(e.a, e.b)).collect();
    // The defect two edges make, else the point where two different rings
    // touch, with the edge of each it was found on (lower ring first).
    let visit = |i: usize, j: usize| -> Result<Option<Touch>, Defect> {
        let (ei, ej) = (edges[i], edges[j]);
        if between && ring_part[ei.ring as usize] == ring_part[ej.ring as usize] {
            // Each part alone is valid.
        } else if ei.ring == ej.ring {
            let n = rings[ei.ring as usize].len() as u32 - 1;
            let adjacent = (ei.pos + 1) % n == ej.pos || (ej.pos + 1) % n == ei.pos;
            if !adjacent && segments_meet((ei.a, ei.b), (ej.a, ej.b)) {
                return Err(Defect::RingSelfTouch);
            }
        } else if segments_cross_or_overlap((ei.a, ei.b), (ej.a, ej.b)) {
            return Err(crossing_defect(&ring_part, ei.ring, ej.ring));
        } else if let Some(p) = touch_point((ei.a, ei.b), (ej.a, ej.b)) {
            let (lo, hi) = if ei.ring < ej.ring {
                (ei, ej)
            } else {
                (ej, ei)
            };
            return Ok(Some(Touch { p, lo, hi }));
        }
        Ok(None)
    };
    // The strips find whether a defect exists; the touches below do not
    // depend on the order they were found in. Which defect is reported does,
    // so a feature with one is swept again in `any_box_pair`'s order.
    let mut touches: Vec<Touch> = Vec::new();
    let mut defect = None;
    if boxes.len() < PAR_CHECK_EDGES {
        any_meeting_pair(&boxes, |i, j| {
            match visit(i, j) {
                Ok(touch) => touches.extend(touch),
                Err(d) => defect = Some(d),
            }
            defect.is_some()
        });
    } else {
        let found = std::sync::OnceLock::new();
        touches = par_meeting_pairs(&boxes, |i, j| {
            if found.get().is_some() {
                return None;
            }
            visit(i, j).unwrap_or_else(|d| {
                let _ = found.set(d);
                None
            })
        });
        defect = found.into_inner();
    }
    if defect.is_some() && mode == Mode::First {
        defect = first_swept_pair(&boxes, |i, j| visit(i, j).err());
    }
    if let Some(d) = defect {
        return Err(d);
    }
    // Each (ring, ring, point) once. Two rings that meet only at points can
    // still overlap: at a shared vertex one may pass from outside the other
    // to inside it (#748, Madagascar feature 7844 at 4/10/8: two parts that
    // share two vertices and overlap between them).
    touches.sort_unstable_by_key(|t| (t.lo.ring, t.hi.ring, t.p));
    touches.dedup_by_key(|t| (t.lo.ring, t.hi.ring, t.p));
    for t in &touches {
        let a = directions_at(rings[t.lo.ring as usize], t.lo, t.p);
        let b = directions_at(rings[t.hi.ring as usize], t.hi, t.p);
        if separates(a, b) {
            return Err(crossing_defect(&ring_part, t.lo.ring, t.hi.ring));
        }
    }
    let same_part: Vec<(u32, u32, (i32, i32))> = touches
        .iter()
        .filter(|t| ring_part[t.lo.ring as usize] == ring_part[t.hi.ring as usize])
        .map(|t| (t.lo.ring, t.hi.ring, t.p))
        .collect();
    if interior_disconnected(same_part, rings.len()) {
        return Err(Defect::DisconnectedInterior);
    }
    if !between {
        holes_nested(parts)?;
    }
    shells_nested(parts)
}

/// Two rings that touch at `p`, and the edge of each the touch was found on.
#[derive(Clone, Copy)]
struct Touch {
    p: (i32, i32),
    lo: Edge,
    hi: Edge,
}

fn crossing_defect(ring_part: &[u32], r: u32, s: u32) -> Defect {
    if ring_part[r as usize] == ring_part[s as usize] {
        Defect::RingsCross
    } else {
        Defect::PartsOverlap
    }
}

/// The two directions a simple closed ring leaves `p` in, `p` being on
/// `edge`: towards its neighbours when `p` is a vertex, towards the edge's
/// ends when `p` is inside the edge.
fn directions_at(ring: &TileRing, edge: Edge, p: (i32, i32)) -> [(i64, i64); 2] {
    let n = ring.len() - 1;
    let (u, v) = if p == edge.a {
        let k = edge.pos as usize;
        (ring[(k + n - 1) % n], ring[k + 1])
    } else if p == edge.b {
        let k = (edge.pos as usize + 1) % n;
        (ring[(k + n - 1) % n], ring[k + 1])
    } else {
        (edge.a, edge.b)
    };
    let d = |q: (i32, i32)| {
        (
            i64::from(q.0) - i64::from(p.0),
            i64::from(q.1) - i64::from(p.1),
        )
    };
    [d(u), d(v)]
}

/// Do the directions `a` (one ring through a point) separate the directions
/// `b` (another ring through it)? Then the second ring passes from one side
/// of the first to the other there: the rings cross at the point. None of
/// the four directions coincide (that would be a shared edge stretch, found
/// earlier).
fn separates(a: [(i64, i64); 2], b: [(i64, i64); 2]) -> bool {
    // Angular order, exact: the upper half-plane (and the positive x axis)
    // first, then by cross product.
    let half = |v: (i64, i64)| v.1 < 0 || (v.1 == 0 && v.0 < 0);
    let mut all = [(a[0], 0u8), (a[1], 0), (b[0], 1), (b[1], 1)];
    all.sort_unstable_by(|&(u, _), &(v, _)| {
        half(u)
            .cmp(&half(v))
            .then_with(|| (v.0 * u.1).cmp(&(u.0 * v.1)))
    });
    // Alternating A, B, A, B around the point.
    all[0].1 == all[2].1
}

/// Most edges of a ring [`check_lone_ring`] compares pair by pair: under
/// this, a sweep's sort and allocations cost more than the pairs it skips.
const PAIRWISE_EDGES: usize = 24;

/// [`check_polygons`] for a feature that is one ring: it has area, does not
/// fold back, and no two of its non-adjacent edges meet.
fn check_lone_ring(ring: &TileRing) -> Result<(), Defect> {
    if ring.len() < 4 || ring.first() != ring.last() || ring_area2(ring) == 0 {
        return Err(Defect::CollapsedRing);
    }
    if folds_back(ring) {
        return Err(Defect::RingSelfTouch);
    }
    let n = ring.len() - 1;
    let meet = |i: usize, j: usize| {
        let adjacent = (i + 1) % n == j || (j + 1) % n == i;
        !adjacent && segments_meet((ring[i], ring[i + 1]), (ring[j], ring[j + 1]))
    };
    let touches = if n <= PAIRWISE_EDGES {
        let mut boxes = [(0, 0, 0, 0); PAIRWISE_EDGES];
        for (b, w) in boxes.iter_mut().zip(ring.windows(2)) {
            *b = edge_box(w[0], w[1]);
        }
        (0..n).any(|i| (i + 2..n).any(|j| boxes_meet(boxes[i], boxes[j]) && meet(i, j)))
    } else {
        let boxes: Vec<_> = ring.windows(2).map(|w| edge_box(w[0], w[1])).collect();
        any_meeting_pair(&boxes, meet)
    };
    if touches {
        Err(Defect::RingSelfTouch)
    } else {
        Ok(())
    }
}

/// Does a closed ring run straight back along the edge it arrived on at
/// some vertex (a 180° fold, including at `ring[0]`)? The plane sweep cannot
/// see this: adjacent edges are allowed to share their common vertex.
fn folds_back(ring: &TileRing) -> bool {
    let mut p = ring[ring.len() - 2];
    ring.windows(2).any(|w| {
        let (v, q) = (w[0], w[1]);
        let (dx0, dy0) = (
            i64::from(v.0) - i64::from(p.0),
            i64::from(v.1) - i64::from(p.1),
        );
        let (dx1, dy1) = (
            i64::from(q.0) - i64::from(v.0),
            i64::from(q.1) - i64::from(v.1),
        );
        p = v;
        // A zero-length edge (a repeated vertex) is a self-touch too.
        (dx0 == 0 && dy0 == 0) || (dx0 * dy1 - dy0 * dx1 == 0 && dx0 * dx1 + dy0 * dy1 < 0)
    })
}

/// Is `p` on the closed segment `a`–`b`? Exact.
fn on_segment(p: (i32, i32), a: (i32, i32), b: (i32, i32)) -> bool {
    let bx = edge_box(a, b);
    p.0 >= bx.0
        && p.0 <= bx.2
        && p.1 >= bx.1
        && p.1 <= bx.3
        && (i64::from(b.0) - i64::from(a.0)) * (i64::from(p.1) - i64::from(a.1))
            == (i64::from(b.1) - i64::from(a.1)) * (i64::from(p.0) - i64::from(a.0))
}

/// The point two segments share, when they meet at an endpoint of one of
/// them (a touch). `None` when they are disjoint or cross properly (a proper
/// crossing has no endpoint on the other segment).
fn touch_point(s: ((i32, i32), (i32, i32)), t: ((i32, i32), (i32, i32))) -> Option<(i32, i32)> {
    [(s.0, t), (s.1, t), (t.0, s), (t.1, s)]
        .into_iter()
        .find(|&(p, (a, b))| on_segment(p, a, b))
        .map(|(p, _)| p)
}

/// Do the touches between rings of one polygon form a cycle? In the graph
/// with a node per ring and per touch point, linked when the ring passes
/// through the point, a cycle encloses part of the polygon's interior
/// between rings: a hole touching the exterior twice, or a chain of holes
/// from the exterior back to it. A tree of touches leaves it connected.
fn interior_disconnected(mut touches: Vec<(u32, u32, (i32, i32))>, ring_count: usize) -> bool {
    if touches.is_empty() {
        return false;
    }
    // Each (ring, point) incidence once.
    let mut incidences: Vec<(u32, (i32, i32))> = touches
        .drain(..)
        .flat_map(|(r, s, p)| [(r, p), (s, p)])
        .collect();
    incidences.sort_unstable();
    incidences.dedup();
    let mut point_node: HashMap<(i32, i32), usize> = HashMap::new();
    let mut root: Vec<usize> = (0..ring_count).collect();
    fn find(root: &mut [usize], mut i: usize) -> usize {
        while root[i] != i {
            root[i] = root[root[i]];
            i = root[i];
        }
        i
    }
    for (ring, p) in incidences {
        let node = *point_node.entry(p).or_insert_with(|| {
            root.push(root.len());
            root.len() - 1
        });
        let (a, b) = (find(&mut root, ring as usize), find(&mut root, node));
        if a == b {
            return true;
        }
        root[a] = b;
    }
    false
}

/// Each part's own nesting, for rings already known not to cross: its
/// holes inside its exterior, no hole inside another hole.
fn holes_nested<P: AsRef<[TileRing]>>(parts: &[P]) -> Result<(), Defect> {
    for poly in parts.iter().map(AsRef::as_ref) {
        let (shell, holes) = (&poly[0], &poly[1..]);
        let holes: Vec<&TileRing> = holes.iter().collect();
        if locate_rings(&holes, shell)
            .into_iter()
            .any(|l| l != Loc::Inside)
        {
            return Err(Defect::HoleOutsideShell);
        }
        if holes.len() > 1 {
            let boxes: Vec<_> = holes.iter().map(|h| ring_box(h)).collect();
            let nested = any_meeting_pair(&boxes, |i, j| {
                (box_within(boxes[i], boxes[j]) && locate_ring(holes[i], holes[j]) == Loc::Inside)
                    || (box_within(boxes[j], boxes[i])
                        && locate_ring(holes[j], holes[i]) == Loc::Inside)
            });
            if nested {
                return Err(Defect::NestedHoles);
            }
        }
    }
    Ok(())
}

/// No part inside another part's fill (an island in a lake is fine), for
/// rings already known not to cross.
fn shells_nested<P: AsRef<[TileRing]>>(parts: &[P]) -> Result<(), Defect> {
    if parts.len() < 2 {
        return Ok(());
    }
    let parts: Vec<&[TileRing]> = parts.iter().map(AsRef::as_ref).collect();
    let boxes: Vec<_> = parts.iter().map(|p| ring_box(&p[0])).collect();
    // Pairs of nested boxes, grouped by outer part, so each part's rings are
    // walked once for all the parts in its box: a merged part can hold
    // thousands of islands in thousands of lakes (NZ tile 11/2018/1250).
    // A deep stack holds pairs without bound, so they are tested whenever
    // there are as many as vertices: less memory than the edges take, and a
    // walk of every ring is about a step a pair.
    let most: usize = parts.iter().flat_map(|p| p.iter()).map(Vec::len).sum();
    let mut pairs: Vec<(u32, u32)> = Vec::new();
    let nested = any_meeting_pair(&boxes, |i, j| {
        for (inner, outer) in [(i, j), (j, i)] {
            if box_within(boxes[inner], boxes[outer]) {
                pairs.push((outer as u32, inner as u32));
            }
        }
        pairs.len() >= most && any_nested(&parts, &mut pairs)
    }) || any_nested(&parts, &mut pairs);
    if nested {
        return Err(Defect::NestedShells);
    }
    Ok(())
}

/// Does the outer part's fill hold the inner part, for any of these (outer,
/// inner) `pairs`? They are taken out.
fn any_nested(parts: &[&[TileRing]], pairs: &mut Vec<(u32, u32)>) -> bool {
    pairs.sort_unstable();
    let nested = pairs.chunk_by(|a, b| a.0 == b.0).any(|group| {
        let outer = parts[group[0].0 as usize];
        let inner: Vec<&TileRing> = group.iter().map(|&(_, i)| &parts[i as usize][0]).collect();
        let inside: Vec<&TileRing> = inner
            .iter()
            .zip(locate_rings(&inner, &outer[0]))
            .filter_map(|(&ring, at)| (at == Loc::Inside).then_some(ring))
            .collect();
        !inside.is_empty() && first_containers(&inside, outer[1..].iter()).contains(&None)
    });
    pairs.clear();
    nested
}

fn box_within(inner: (i32, i32, i32, i32), outer: (i32, i32, i32, i32)) -> bool {
    inner.0 >= outer.0 && inner.1 >= outer.1 && inner.2 <= outer.2 && inner.3 <= outer.3
}

/// Do two closed boxes share a point?
fn boxes_meet(a: (i32, i32, i32, i32), b: (i32, i32, i32, i32)) -> bool {
    a.0 <= b.2 && b.0 <= a.2 && a.1 <= b.3 && b.1 <= a.3
}

/// Where `ring` lies relative to `other`, for two rings that do not cross:
/// the location of its first vertex that is not on `other`, else of its
/// first [`candidate_point`] on an edge. `Boundary` only when the rings
/// overlap.
fn locate_ring(ring: &TileRing, other: &TileRing) -> Loc {
    (0..2 * (ring.len() - 1))
        .map(|k| locate2(candidate_point(ring, k), other))
        .find(|&l| l != Loc::Boundary)
        .unwrap_or(Loc::Boundary)
}

/// The `k`-th point [`locate_ring`] tries on a closed ring, in doubled
/// coordinates: its vertices in order, then a point on each edge between its
/// start and the next grid point on it. Another ring can have a vertex on any
/// grid point of the edge, its midpoint too (#922), but never between two.
fn candidate_point(ring: &TileRing, k: usize) -> (i64, i64) {
    let n = ring.len() - 1;
    if k < n {
        (2 * i64::from(ring[k].0), 2 * i64::from(ring[k].1))
    } else {
        let (a, b) = (ring[k - n], ring[k - n + 1]);
        let (dx, dy) = (
            i64::from(b.0) - i64::from(a.0),
            i64::from(b.1) - i64::from(a.1),
        );
        let (mut steps, mut rest) = (dx.abs(), dy.abs());
        while rest != 0 {
            (steps, rest) = (rest, steps % rest);
        }
        let steps = steps.max(1);
        (
            2 * i64::from(a.0) + dx / steps,
            2 * i64::from(a.1) + dy / steps,
        )
    }
}

/// [`locate_ring`] for many rings against one `other`, in one pass over
/// `other`'s edges per round rather than one per ring: a polygon with
/// thousands of holes checks them against its exterior in about the time of
/// one. Each ring is tried at its first vertex; the rare ring whose
/// candidate lies on `other` is retried at its next candidate point
/// (vertices, then points on its edges), as [`locate_ring`] does.
fn locate_rings(rings: &[&TileRing], other: &TileRing) -> Vec<Loc> {
    let mut out = vec![Loc::Boundary; rings.len()];
    // Per ring, the index of its next candidate point: 0..n are vertices,
    // n..2n points on its edges.
    let mut next = vec![0usize; rings.len()];
    let mut todo: Vec<usize> = (0..rings.len()).collect();
    while !todo.is_empty() {
        let points: Vec<(i64, i64)> = todo
            .iter()
            .map(|&k| candidate_point(rings[k], next[k]))
            .collect();
        let found = locate_points(&points, other);
        let mut still = Vec::new();
        for (slot, &k) in todo.iter().enumerate() {
            if found[slot] != Loc::Boundary {
                out[k] = found[slot];
                continue;
            }
            next[k] += 1;
            if next[k] < 2 * (rings[k].len() - 1) {
                still.push(k);
            }
        }
        todo = still;
    }
    out
}

/// Locate a point given in doubled coordinates (so edge midpoints are
/// exact) against a closed ring. Exact crossing-number test.
fn locate2(p: (i64, i64), ring: &TileRing) -> Loc {
    let mut inside = false;
    // Compare edge y coordinates on their original grid. These bounds also
    // handle negative half-grid queries without doubling every endpoint.
    #[cfg(test)]
    LOCATE_STEPS.with(|c| c.set(c.get() + ring.len()));
    let floor_y = p.1.div_euclid(2);
    let ceil_y = floor_y + (p.1 & 1);
    for w in ring.windows(2) {
        let (ay, by) = (i64::from(w[0].1), i64::from(w[1].1));
        if (ay < ceil_y && by < ceil_y) || (ay > floor_y && by > floor_y) {
            continue;
        }
        match edge_step(p, w[0], w[1]) {
            Step::Boundary => return Loc::Boundary,
            Step::Toggle => inside = !inside,
            Step::Pass => {}
        }
    }
    if inside {
        Loc::Inside
    } else {
        Loc::Outside
    }
}

/// [`locate2`] for many points at once: the points are sorted by y, and
/// each edge of `ring` visits only the points within its y range, so the
/// cost is one pass over the ring plus the (few) point-edge pairs that
/// share a y band, not points × edges.
fn locate_points(points: &[(i64, i64)], ring: &TileRing) -> Vec<Loc> {
    if points.len() < 4 {
        return points.iter().map(|&p| locate2(p, ring)).collect();
    }
    let mut order: Vec<u32> = (0..points.len() as u32).collect();
    order.sort_unstable_by_key(|&i| points[i as usize].1);
    let ys: Vec<i64> = order.iter().map(|&i| points[i as usize].1).collect();
    let mut inside = vec![false; points.len()];
    let mut boundary = vec![false; points.len()];
    for w in ring.windows(2) {
        let (ya, yb) = (2 * i64::from(w[0].1), 2 * i64::from(w[1].1));
        let lo = ys.partition_point(|&y| y < ya.min(yb));
        let hi = ys.partition_point(|&y| y <= ya.max(yb));
        #[cfg(test)]
        LOCATE_STEPS.with(|c| c.set(c.get() + 1 + hi - lo));
        for &i in &order[lo..hi] {
            let i = i as usize;
            match edge_step(points[i], w[0], w[1]) {
                Step::Boundary => boundary[i] = true,
                Step::Toggle => inside[i] = !inside[i],
                Step::Pass => {}
            }
        }
    }
    (0..points.len())
        .map(|i| match (boundary[i], inside[i]) {
            (true, _) => Loc::Boundary,
            (false, true) => Loc::Inside,
            (false, false) => Loc::Outside,
        })
        .collect()
}

/// What one ring edge `a`–`b` does to a crossing-number test at the doubled
/// point `p`. The caller has established that `p` lies in the edge's closed
/// y interval, either by scalar filtering or a sorted query slice.
enum Step {
    Boundary,
    Toggle,
    Pass,
}

#[inline]
fn edge_step(p: (i64, i64), a: (i32, i32), b: (i32, i32)) -> Step {
    let (px, py) = p;
    let (ax, ay) = (2 * i64::from(a.0), 2 * i64::from(a.1));
    let (bx, by) = (2 * i64::from(b.0), 2 * i64::from(b.1));
    if px >= ax.min(bx) && px <= ax.max(bx) && (bx - ax) * (py - ay) == (by - ay) * (px - ax) {
        return Step::Boundary;
    }
    // Half-open in y so a ray through a vertex counts once; the edge's x at
    // y = py is compared without dividing.
    if (ay > py) != (by > py) {
        let num = (py - ay) * (bx - ax);
        let den = by - ay;
        let lhs = (px - ax) * den;
        if (den > 0 && lhs < num) || (den < 0 && lhs > num) {
            return Step::Toggle;
        }
    }
    Step::Pass
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::box_pairs::{any_box_pair, swept_pairs};
    use geo::{Area, BooleanOps, LineString, MultiPolygon, Polygon};

    #[test]
    fn point_location_matches_geo_at_integer_and_half_grid_queries() {
        use geo::{Contains, Intersects};

        for points in [
            &[(0, -4), (4, -4), (4, 4), (0, 4)][..],
            &[(-4, -3), (3, -3), (3, 3), (0, 0), (-4, 3)][..],
        ] {
            let r = ring(points);
            let shape = as_geo(&[vec![r.clone()]]);
            let queries: Vec<_> = (-12..=12)
                .flat_map(|x| (-12..=12).map(move |y| (x, y)))
                .collect();
            let expected: Vec<_> = queries
                .iter()
                .map(|&(x, y)| {
                    let p = geo::Point::new(x as f64 / 2.0, y as f64 / 2.0);
                    if shape.contains(&p) {
                        Loc::Inside
                    } else if shape.intersects(&p) {
                        Loc::Boundary
                    } else {
                        Loc::Outside
                    }
                })
                .collect();
            assert_eq!(locate_points(&queries, &r), expected);
            for (&p, location) in queries.iter().zip(expected) {
                assert_eq!(locate2(p, &r), location, "point {p:?}");
            }
        }
    }

    fn as_geo(parts: &[Vec<TileRing>]) -> MultiPolygon {
        let line = |r: &TileRing| {
            LineString::from(
                r.iter()
                    .map(|&(x, y)| (f64::from(x), f64::from(y)))
                    .collect::<Vec<_>>(),
            )
        };
        MultiPolygon(
            parts
                .iter()
                .map(|p| Polygon::new(line(&p[0]), p[1..].iter().map(line).collect()))
                .collect(),
        )
    }

    #[test]
    fn zero_area_repair_is_invariant_to_ring_direction_and_start() {
        for (x, y) in [(100, 100), (-110, -110), (4196, 4196)] {
            for height in [1, 10] {
                let crossing = [(x, y), (x + 10, y + height), (x, y + height), (x + 10, y)];
                // The crossing is halfway up the ring. Snap the two known
                // lobes independently; a sub-grid lobe can collapse.
                let center = (x + 5, y + (height + 1) / 2);
                let lobes: Vec<_> = [
                    ring(&[(x, y), (x + 10, y), center]),
                    ring(&[(x, y + height), center, (x + 10, y + height)]),
                ]
                .into_iter()
                .filter(|r| ring_area2(r) != 0)
                .map(|r| vec![r])
                .collect();
                let shell = vec![vec![square(x - 5, y - 5, x + 15, y + height + 5)]];
                for is_hole in [false, true] {
                    let expected = if is_hole {
                        as_geo(&shell).difference(&as_geo(&lobes))
                    } else {
                        as_geo(&lobes)
                    };
                    for shift in 0..crossing.len() {
                        let mut points = crossing.to_vec();
                        points.rotate_left(shift);
                        for reverse_crossing in [false, true] {
                            for reverse_shell in [false, true] {
                                let mut rings = if is_hole { shell[0].clone() } else { vec![] };
                                if reverse_shell {
                                    rings.iter_mut().for_each(|r| r.reverse());
                                }
                                let mut r = ring(&points);
                                if reverse_crossing {
                                    r.reverse();
                                }
                                rings.push(r);
                                let out = finalize_polygons(
                                    vec![rings],
                                    &crate::diagnostics::Diagnostics::default(),
                                );
                                assert_eq!(check_polygons(&out), Ok(()));
                                assert_eq!(as_geo(&out).xor(&expected).unsigned_area(), 0.0,
                                    "wrong fill: origin={x},{y} height={height} hole={is_hole} shift={shift} reversed={reverse_crossing},{reverse_shell}: {out:?}");
                            }
                        }
                    }
                }
            }
        }
    }

    fn ring(pts: &[(i32, i32)]) -> TileRing {
        let mut r = pts.to_vec();
        r.push(pts[0]);
        r
    }

    fn square(x0: i32, y0: i32, x1: i32, y1: i32) -> TileRing {
        ring(&[(x0, y0), (x1, y0), (x1, y1), (x0, y1)])
    }

    /// `cols` columns of `rows` small squares each, every one its own part.
    fn square_grid(cols: i32, rows: i32) -> Vec<Vec<TileRing>> {
        (0..cols)
            .flat_map(|c| (0..rows).map(move |r| vec![square(4 * c, 4 * r, 4 * c + 2, 4 * r + 2)]))
            .collect()
    }

    fn one_worker<R: Send>(work: impl FnOnce() -> R + Send) -> R {
        let pool = rayon::ThreadPoolBuilder::new().num_threads(1);
        pool.build().unwrap().install(work)
    }

    /// Box pairs compared in `work`, on one worker so that its count is whole.
    fn compared_in(work: impl FnOnce() + Send) -> u64 {
        one_worker(|| compared_in_place(work))
    }

    fn compared_in_place(work: impl FnOnce()) -> u64 {
        crate::box_pairs::SWEEP_CANDIDATES.with(|c| c.set(0));
        work();
        crate::box_pairs::SWEEP_CANDIDATES.with(|c| c.get())
    }

    /// #772: a merged feature spans the tile, so an x-only sweep paired each
    /// edge with every edge in its column (168 candidates per meeting pair on
    /// Moldova factor 0). The check's work must follow the pairs that meet.
    #[test]
    fn check_work_follows_meeting_pairs_not_shared_columns() {
        let parts = square_grid(20, 1000);
        // Scattered, neighbours in the list are not neighbours on the tile.
        let scattered: Vec<_> = (0..parts.len())
            .map(|k| parts[k * 7919 % parts.len()].clone())
            .collect();
        let edges: u64 = 4 * 20 * 1000;
        for parts in [parts, scattered] {
            let compared = compared_in(|| assert_eq!(check_polygons(&parts), Ok(())));
            assert!(
                compared < 16 * edges,
                "{compared} box comparisons for {edges} edges"
            );
        }
    }

    /// #908: `parts_interact` asks only whether a defect exists, which the
    /// strips settle. Re-sweeping in x order to name the first defect paired
    /// every edge with its column again.
    #[test]
    fn defect_test_follows_meeting_pairs_not_shared_columns() {
        let mut parts = square_grid(20, 1000);
        parts.push(vec![square(1, 1, 3, 3)]);
        let edges: u64 = 4 * (20 * 1000 + 1);
        let compared = compared_in(|| assert!(polygons_invalid(&parts)));
        assert!(
            compared < 16 * edges,
            "{compared} box comparisons for {edges} edges"
        );
        assert!(check_polygons(&parts).is_err());
    }

    /// The same grid with every ring starting on a vertical
    /// edge. Zero-width boxes still share their x, so the strips must still
    /// be chosen when the sampled boxes are all vertical.
    #[test]
    fn check_work_follows_meeting_pairs_when_rings_start_vertical() {
        let parts: Vec<Vec<TileRing>> = (0..20)
            .flat_map(|c| {
                (0..1000).map(move |r| {
                    let (x0, y0, x1, y1) = (4 * c, 4 * r, 4 * c + 2, 4 * r + 2);
                    vec![ring(&[(x1, y0), (x1, y1), (x0, y1), (x0, y0)])]
                })
            })
            .collect();
        let edges: u64 = 4 * 20 * 1000;
        let compared = compared_in(|| assert_eq!(check_polygons(&parts), Ok(())));
        assert!(
            compared < 16 * edges,
            "{compared} box comparisons for {edges} edges"
        );
    }

    /// What is counted while a feature of `parts` is made valid: the rings,
    /// edges and pairs of parts looked at, and the boxes compared.
    fn work_of(parts: &[Vec<TileRing>]) -> (usize, u64) {
        let run = || {
            drop(finalize(super::super::resolve_part_overlaps(
                parts.to_vec(),
            )))
        };
        let (_, counts) = crate::valve_counter::measure(run);
        one_worker(|| {
            let counters = [&LOCATE_STEPS, &BIND_TESTS, &CHECKS];
            counters
                .iter()
                .for_each(|counter| counter.with(|c| c.set(0)));
            let compared = compared_in_place(run);
            let looked_at = counters.map(|counter| counter.with(std::cell::Cell::get));
            (
                counts.parts_interact + looked_at.iter().sum::<usize>(),
                compared,
            )
        })
    }

    /// Of `n` rings or, where there is one, corners.
    fn costly_shape(shape: u8, n: i32, (wide, high): (i32, i32)) -> Vec<Vec<TileRing>> {
        match shape {
            // One huge ring: a coast, up and down by turns.
            0 => {
                let mut coast = vec![(0, -9 * high), (n * wide, -9 * high)];
                coast.extend((0..n).rev().map(|i| (i * wide, high * (i * 7 % 5))));
                vec![vec![ring(&coast)]]
            }
            // Shells, each around all before it.
            1 => (0..n)
                .map(|i| vec![square(-i * wide, -i * high, i * wide + 9, i * high + 9)])
                .collect(),
            // The same shape again and again, moved a little.
            2 => (0..n)
                .map(|i| i * 7919 % 97)
                .map(|i| vec![square(i * wide, i, i * wide + 200 * high, i + 200)])
                .collect(),
            // A strip that crosses itself at every turn.
            3 => {
                let there = (0..n).map(|i| (i * wide, high * (i % 2) * 4));
                let back = (0..n).rev().map(|i| (i * wide, high * ((i + 1) % 2) * 4));
                vec![vec![ring(&there.chain(back).collect::<Vec<_>>())]]
            }
            // Beads on a line, which the ring is at twice between any two.
            _ => {
                let bead = |i: i32, side: i32| (i * wide, side * high * (i % 2));
                let there = (0..n).map(|i| bead(i, 1));
                let back = (0..n).rev().map(|i| bead(i, -1));
                vec![vec![ring(&there.chain(back).collect::<Vec<_>>())]]
            }
        }
    }

    /// Twice the rings or corners take about twice the work, whatever their
    /// proportions (#685, #908). Only the boxes of rings that all meet are
    /// compared pair by pair.
    #[test]
    fn work_doubles_with_the_input() {
        use proptest::prelude::*;
        let config = ProptestConfig {
            source_file: Some(file!()),
            ..ProptestConfig::with_cases(20)
        };
        let ran = proptest::test_runner::TestRunner::new(config).run(
            &(0u8..5, 200i32..1_000, (1i32..6, 1i32..50)),
            |(shape, n, proportions)| {
                let [half, whole] = [n, 2 * n].map(|n| costly_shape(shape, n, proportions));
                let rings: u64 = whole.iter().map(|part| part.len() as u64).sum();
                let ((looked, compared), (looks, compares)) = (work_of(&half), work_of(&whole));
                // Two workers may look at a pair both, before either joins it.
                prop_assert!(looks <= 3 * looked, "{looked} to {looks} steps");
                let pairs = if rings > 1 { rings * rings / 2 } else { 0 };
                prop_assert!(
                    2 * compares <= 5 * compared + 2 * pairs,
                    "{compared} to {compares} boxes"
                );
                Ok(())
            },
        );
        ran.unwrap_or_else(|e| panic!("{e}"));
    }

    fn assert_no_worse_than_the_x_sweep(parts: &[Vec<TileRing>]) {
        let boxes: Vec<_> = parts
            .iter()
            .flat_map(|p| p[0].windows(2).map(|w| edge_box(w[0], w[1])))
            .collect();
        let x_sweep = compared_in(|| _ = any_box_pair(&boxes, |_, _| false));
        let sweep = compared_in(|| _ = swept_pairs(&boxes, |_, _| false));
        // The tree compares a run of boxes at once, so it may compare more.
        let search = compared_in(|| _ = any_meeting_pair(&boxes, |_, _| false));
        assert!(
            sweep <= 2 * x_sweep && search <= 4 * x_sweep,
            "{sweep} and {search} comparisons, the x sweep makes {x_sweep}"
        );
    }

    /// Edges spanning many strips meet each other in every strip they share.
    /// Long, mutually overlapping edges must cost no more than an x-only sweep.
    #[test]
    fn long_edges_spanning_every_strip_are_not_compared_per_strip() {
        let parts: Vec<Vec<TileRing>> = (0..1024)
            .map(|k| {
                vec![ring(&[
                    (3 * k, 0),
                    (3 * k + 1, 0),
                    (3 * k + 4097, 4096),
                    (3 * k + 4096, 4096),
                ])]
            })
            .collect();
        assert_no_worse_than_the_x_sweep(&parts);
    }

    /// A few long edges among many short ones keep the average low, and must
    /// still not be compared in every strip they cross.
    #[test]
    fn long_edges_among_short_ones_are_not_compared_per_strip() {
        let mut parts: Vec<Vec<TileRing>> = (0..64)
            .map(|k| {
                vec![ring(&[
                    (3 * k, 0),
                    (3 * k + 1, 0),
                    (3 * k + 1025, 4096),
                    (3 * k + 1024, 4096),
                ])]
            })
            .collect();
        parts.extend((0..960).map(|k| vec![square(2048 + 2 * k, 100, 2049 + 2 * k, 101)]));
        assert_no_worse_than_the_x_sweep(&parts);
    }

    #[test]
    fn the_pair_search_visits_the_sweeps_pairs() {
        let mut seed = 0x772_u64;
        let mut next = move |m: i32| {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (seed >> 33) as i32 % m
        };
        for n in [10, 600, 5000] {
            let boxes: Vec<_> = (0..n)
                .map(|_| {
                    let (x, y) = (next(9000) - 4500, next(9000) - 4500);
                    // Mostly short edges, some spanning many strips.
                    let (w, h) = if next(20) == 0 {
                        (next(3000), next(9000))
                    } else {
                        (next(8), next(8))
                    };
                    (x, y, x + w, y + h)
                })
                .collect();
            let (mut all, mut found) = (Vec::new(), Vec::new());
            any_box_pair(&boxes, |i, j| {
                all.push((i.min(j), i.max(j)));
                false
            });
            any_meeting_pair(&boxes, |i, j| {
                found.push((i.min(j), i.max(j)));
                false
            });
            all.sort_unstable();
            found.sort_unstable();
            assert!(n < 600 || all.len() > n as usize, "{} pairs", all.len());
            assert_eq!(found, all, "n={n}");
        }
    }

    /// With several defects, the check still reports the first one the
    /// x-ordered sweep meets, whatever order the search finds them in.
    #[test]
    fn a_large_feature_reports_the_first_defect_in_sweep_order() {
        // Overlapping parts far left, a self-touching ring far right.
        let mut parts = square_grid(20, 1000);
        parts.push(vec![square(-10, 3000, -5, 3005)]);
        parts.push(vec![square(-8, 3002, -3, 3007)]);
        parts.push(vec![ring(&[
            (200, 10),
            (210, 10),
            (205, 15),
            (210, 20),
            (200, 20),
            (205, 15),
        ])]);
        assert_eq!(check_polygons(&parts), Err(Defect::PartsOverlap));
        let mut parts = square_grid(20, 1000);
        parts.push(vec![ring(&[
            (-20, 10),
            (-10, 10),
            (-15, 15),
            (-10, 20),
            (-20, 20),
            (-15, 15),
        ])]);
        parts.push(vec![square(200, 3000, 205, 3005)]);
        parts.push(vec![square(202, 3002, 207, 3007)]);
        assert_eq!(check_polygons(&parts), Err(Defect::RingSelfTouch));
    }

    #[test]
    fn a_plain_square_is_valid_and_untouched() {
        let parts = vec![vec![square(0, 0, 10, 10)]];
        assert_eq!(check_polygons(&parts), Ok(()));
        assert_eq!(
            finalize_polygons(parts.clone(), &crate::diagnostics::Diagnostics::default()),
            parts
        );
    }

    #[test]
    fn a_square_with_a_hole_is_valid() {
        let parts = vec![vec![square(0, 0, 10, 10), square(2, 2, 8, 8)]];
        assert_eq!(check_polygons(&parts), Ok(()));
    }

    #[test]
    fn a_hole_touching_the_exterior_once_is_valid() {
        // The hole's corner sits on the exterior's left edge.
        let hole = ring(&[(0, 5), (5, 2), (5, 8)]);
        let parts = vec![vec![square(0, 0, 10, 10), hole]];
        assert_eq!(check_polygons(&parts), Ok(()));
    }

    #[test]
    fn a_hole_touching_the_exterior_twice_disconnects_the_interior() {
        // A diamond hole whose left and right corners touch the exterior.
        let hole = ring(&[(0, 5), (5, 2), (10, 5), (5, 8)]);
        let parts = vec![vec![square(0, 0, 10, 10), hole]];
        assert_eq!(check_polygons(&parts), Err(Defect::DisconnectedInterior));
    }

    #[test]
    fn a_chain_of_holes_across_the_polygon_disconnects_it() {
        let h1 = ring(&[(0, 5), (5, 3), (5, 7)]);
        let h2 = ring(&[(5, 3), (10, 5), (5, 7)]);
        let parts = vec![vec![square(0, 0, 10, 10), h1, h2]];
        // h1 and h2 share an edge: that is an overlap before it is a cycle.
        assert_eq!(check_polygons(&parts), Err(Defect::RingsCross));
        let h2 = ring(&[(5, 5), (10, 5), (8, 7)]);
        let h1 = ring(&[(0, 5), (5, 5), (3, 7)]);
        let parts = vec![vec![square(0, 0, 10, 10), h1, h2]];
        assert_eq!(check_polygons(&parts), Err(Defect::DisconnectedInterior));
    }

    #[test]
    fn a_hole_outside_its_exterior_is_caught() {
        let parts = vec![vec![square(0, 0, 10, 10), square(20, 20, 30, 30)]];
        assert_eq!(check_polygons(&parts), Err(Defect::HoleOutsideShell));
    }

    #[test]
    fn nested_holes_are_caught() {
        let parts = vec![vec![
            square(0, 0, 20, 20),
            square(2, 2, 18, 18),
            square(5, 5, 10, 10),
        ]];
        assert_eq!(check_polygons(&parts), Err(Defect::NestedHoles));
    }

    #[test]
    fn a_ring_touching_itself_is_caught() {
        // A figure-eight pinched at (5, 5).
        let r = ring(&[(0, 0), (5, 5), (10, 0), (10, 10), (5, 5), (0, 10)]);
        assert_eq!(
            check_polygons(&[vec![r]]),
            Err(Defect::RingSelfTouch),
            "a pinch"
        );
        // Vertex (5, 0) of the notch lies on the bottom edge.
        let r = ring(&[(0, 0), (10, 0), (10, 10), (5, 0), (0, 10)]);
        assert_eq!(check_polygons(&[vec![r]]), Err(Defect::RingSelfTouch));
    }

    #[test]
    fn a_fold_is_caught() {
        let r = ring(&[(0, 0), (10, 0), (10, 10), (10, 5), (10, 12), (0, 10)]);
        assert_eq!(check_polygons(&[vec![r]]), Err(Defect::RingSelfTouch));
    }

    #[test]
    fn collapsed_rings_are_caught() {
        let flat = ring(&[(0, 0), (5, 0), (10, 0)]);
        assert_eq!(check_polygons(&[vec![flat]]), Err(Defect::CollapsedRing));
    }

    #[test]
    fn overlapping_and_edge_sharing_parts_are_caught() {
        let a = vec![square(0, 0, 10, 10)];
        let b = vec![square(5, 5, 15, 15)];
        assert_eq!(check_polygons(&[a.clone(), b]), Err(Defect::PartsOverlap));
        let c = vec![square(10, 0, 20, 10)];
        assert_eq!(
            check_polygons(&[a.clone(), c]),
            Err(Defect::PartsOverlap),
            "a shared edge"
        );
        let d = vec![square(10, 10, 20, 20)];
        assert_eq!(check_polygons(&[a, d]), Ok(()), "corner touch");
    }

    #[test]
    fn nested_shells_are_caught_but_an_island_in_a_lake_is_not() {
        let outer = vec![square(0, 0, 20, 20)];
        let inner = vec![square(5, 5, 10, 10)];
        assert_eq!(
            check_polygons(&[outer, inner.clone()]),
            Err(Defect::NestedShells)
        );
        let lake = vec![square(0, 0, 20, 20), square(2, 2, 18, 18)];
        assert_eq!(check_polygons(&[lake, inner]), Ok(()));
    }

    /// NZ tile 11/2018/1250 merges into one part with thousands of holes and
    /// an island in many of them: each island must not walk the whole shell
    /// and every hole.
    /// #922, Moldova: the lake's shore meets every vertex of the island and
    /// the middle of every edge.
    #[test]
    fn an_island_its_lake_touches_all_around_is_valid() {
        let island = ring(&[(993, 1693), (995, 1691), (995, 1693)]);
        let lake = ring(&[
            (993, 1692),
            (993, 1694),
            (994, 1693),
            (994, 1694),
            (995, 1693),
            (996, 1693),
            (996, 1692),
            (995, 1692),
            (996, 1691),
            (994, 1691),
            (994, 1692),
        ]);
        let land = ring(&[(980, 1680), (1010, 1680), (1010, 1710), (980, 1710)]);
        assert_eq!(first_containers(&[&island], [&lake].into_iter()), [Some(0)]);
        assert_eq!(check_polygons(&[vec![land, lake], vec![island]]), Ok(()));
    }

    #[test]
    fn nesting_work_follows_the_edges_not_islands_times_edges() {
        const N: i32 = 40;
        // A shell with a sawtooth top edge, so its ring is long too.
        let mut shell = vec![(0, 0), (10 * N, 0)];
        shell.extend((0..10 * N).rev().map(|x| (x, 10 * N + 1 + x % 2)));
        let mut rings = vec![ring(&shell)];
        let mut parts = Vec::new();
        for (c, r) in (0..N).flat_map(|c| (0..N).map(move |r| (c, r))) {
            let (x, y) = (10 * c, 10 * r);
            rings.push(square(x + 1, y + 1, x + 9, y + 9));
            parts.push(vec![square(x + 3, y + 3, x + 6, y + 6)]);
        }
        parts.push(rings);
        let edges: usize = parts.iter().flatten().map(|r| r.len() - 1).sum();
        LOCATE_STEPS.with(|c| c.set(0));
        assert_eq!(shells_nested(&parts), Ok(()));
        let steps = LOCATE_STEPS.with(|c| c.get());
        assert!(steps < 16 * edges, "{steps} steps for {edges} edges");
    }

    /// A deep stack of shells pairs every part with all it holds: the check
    /// stops long before it has seen them all.
    #[test]
    fn a_deep_stack_of_shells_is_found_before_all_its_pairs() {
        const N: i32 = 400;
        let parts: Vec<_> = (0..N)
            .map(|i| vec![square(i, i, 2 * N - i, 2 * N - i)])
            .collect();
        let vertices: usize = parts.iter().flatten().map(Vec::len).sum();
        let compared = &crate::box_pairs::SWEEP_CANDIDATES;
        compared.with(|c| c.set(0));
        assert_eq!(shells_nested(&parts), Err(Defect::NestedShells));
        let pairs = compared.with(std::cell::Cell::get);
        assert!(
            pairs <= vertices as u64,
            "{pairs} pairs, {vertices} vertices"
        );
    }

    /// Frames, each in the hole of the one before, are valid however many
    /// pairs they make; one without its hole nests all the frames in it,
    /// wherever in the stack it is.
    #[test]
    fn a_deep_stack_of_frames_nests_only_in_a_filled_one() {
        const N: usize = 60;
        let frames: Vec<_> = (0..N as i32)
            .map(|k| (2 * k, 4 * N as i32 - 2 * k))
            .map(|(a, b)| vec![square(a, a, b, b), square(a + 1, a + 1, b - 1, b - 1)])
            .collect();
        let vertices: usize = frames.iter().flatten().map(Vec::len).sum();
        let pairs = N * (N - 1) / 2;
        assert!(pairs > 2 * vertices, "several batches");
        LOCATE_STEPS.with(|c| c.set(0));
        assert_eq!(shells_nested(&frames), Ok(()));
        let steps = LOCATE_STEPS.with(std::cell::Cell::get);
        assert!(steps < 6 * pairs, "{steps} steps for {pairs} pairs");
        for k in 0..N {
            let mut parts = frames.clone();
            parts[k].truncate(1);
            assert_eq!(shells_nested(&parts).is_err(), k + 1 < N, "frame {k}");
        }
    }

    /// [`shells_nested`] pair by pair, each island against its outer part's
    /// shell and every hole: what the grouped test must answer.
    fn shells_nested_by_pair(parts: &[Vec<TileRing>]) -> bool {
        parts.iter().enumerate().any(|(i, inner)| {
            parts.iter().enumerate().any(|(j, outer)| {
                i != j
                    && locate_ring(&inner[0], &outer[0]) == Loc::Inside
                    && !outer[1..]
                        .iter()
                        .any(|h| locate_ring(&inner[0], h) == Loc::Inside)
            })
        })
    }

    /// The ring of quadtree cell `path` (quadrants from the root down), each
    /// side moved in by `inset`: a square, or its corner-cut or diamond form.
    fn cell_ring(path: &[u8], inset: i32, shape: u8, start: usize) -> TileRing {
        let (mut x, mut y, mut w) = (-512, -512, 1024);
        for q in path {
            w /= 2;
            x += w * i32::from(q & 1);
            y += w * i32::from(q >> 1);
        }
        let (x0, y0, x1, y1) = (x + inset, y + inset, x + w - inset, y + w - inset);
        let mut pts = match shape {
            0 => vec![(x0 + 1, y0), (x1, y0), (x1, y1), (x0, y1), (x0, y0 + 1)],
            1 => vec![
                ((x0 + x1) / 2, y0),
                (x1, (y0 + y1) / 2),
                ((x0 + x1) / 2, y1),
                (x0, (y0 + y1) / 2),
            ],
            _ => vec![(x0, y0), (x1, y0), (x1, y1), (x0, y1)],
        };
        let n = pts.len();
        pts.rotate_left(start % n);
        ring(&pts)
    }

    #[test]
    fn grouped_nesting_answers_as_the_pairwise_test() {
        use proptest::prelude::*;

        // A part is a quadtree cell with a hole in some of its quadrants. A
        // deeper cell lies in the hole of its quadrant, or in the fill when
        // there is none. The odd diamond touches or crosses; a crossing is
        // the sweep's to report.
        let part = (0u8..16, (0u8..16, 0u8..16), 0usize..5);
        let cells = prop::collection::btree_map(prop::collection::vec(0u8..4, 0..5), part, 2..24)
            .prop_map(|cells| {
                let parts = cells
                    .into_iter()
                    .map(|(path, (lakes, (shell, lake), start))| {
                        let d = 2 * path.len() as i32;
                        let mut rings = vec![cell_ring(&path, d, shell, start)];
                        for q in (0u8..4).filter(|q| lakes >> q & 1 == 1) {
                            let path: Vec<u8> = path.iter().copied().chain([q]).collect();
                            rings.push(cell_ring(&path, d + 1, lake, start));
                        }
                        rings
                    });
                parts.collect::<Vec<_>>()
            });
        let seen = std::cell::RefCell::new([0usize; 3]);
        let mut runner = proptest::test_runner::TestRunner::deterministic();
        runner
            .run(&cells, |parts| {
                let found = check_polygons(&parts);
                let k = match found {
                    Ok(()) => 0,
                    Err(Defect::NestedShells) => 1,
                    Err(_) => 2,
                };
                seen.borrow_mut()[k] += 1;
                if k < 2 {
                    prop_assert_eq!(k == 1, shells_nested_by_pair(&parts));
                }
                Ok(())
            })
            .unwrap();
        let [valid, nested, _] = seen.into_inner();
        assert!(valid > 20 && nested > 20, "valid {valid} nested {nested}");
    }

    /// A feature large enough to be swept in parallel gets the serial
    /// sweep's verdict: the first defect in x order, or none.
    #[test]
    fn a_large_feature_is_checked_as_in_series() {
        use proptest::prelude::*;
        let cells = 60;
        let seen = std::cell::RefCell::new(std::collections::HashSet::new());
        assert!((cells * cells * 4) as usize >= PAR_CHECK_EDGES);
        let boxed = (0..960, 0..960, 1..30, 1..30, any::<bool>());
        let extra = proptest::collection::vec(boxed, 0..3);
        let mut runner = proptest::test_runner::TestRunner::deterministic();
        runner
            .run(&(extra, 8..=16), |(extra, side)| {
                let mut parts = square_grid(0, 0);
                for k in 0..cells * cells {
                    // Corner touches where `side` fills the cell.
                    let (x, y) = (k % cells * 32 + k / cells % 2 * 16, k / cells * 16);
                    parts.push(vec![square(x, y, x + side, y + side)]);
                }
                for (x, y, w, h, bow) in extra {
                    parts.push(vec![if bow {
                        ring(&[(x, y), (x + w, y + h), (x + w, y), (x, y + 2 * h)])
                    } else {
                        square(x, y, x + w, y + h)
                    }]);
                }
                let alone = parts
                    .iter()
                    .map(|p| check_polygons(&[p]))
                    .find(|c| c.is_err());
                let pairs = (0..parts.len()).any(|i| {
                    (i.max((cells * cells) as usize)..parts.len())
                        .any(|j| i != j && parts_cross(&parts[i], &parts[j]))
                });
                let verdict = check_polygons(&parts);
                prop_assert_eq!(verdict.is_err(), alone.is_some() || pairs);
                prop_assert_eq!(verdict, one_worker(|| check_polygons(&parts)));
                seen.borrow_mut()
                    .extend(verdict.err().map(|d| format!("{d:?}")));
                Ok(())
            })
            .unwrap();
        for defect in [Defect::RingSelfTouch, Defect::PartsOverlap] {
            assert!(seen.borrow().contains(&format!("{defect:?}")));
        }
    }

    /// A few vertices on a small grid, so that edges cross, overlap, touch
    /// and miss each other, on either side of [`PAIRWISE_EDGES`].
    fn small_ring() -> impl proptest::strategy::Strategy<Value = TileRing> {
        use proptest::prelude::*;
        // Around a centre by angle, which leaves most rings simple.
        let star = (3usize..30, (0i32..24, 0i32..24)).prop_flat_map(|(n, (cx, cy))| {
            prop::collection::vec(2i32..12, n).prop_map(move |radii| {
                let at = |(k, &r): (usize, &i32)| {
                    let a = std::f64::consts::TAU * k as f64 / n as f64;
                    let along = |c: i32, d: f64| c + (f64::from(r) * d).round() as i32;
                    (along(cx, a.cos()), along(cy, a.sin()))
                };
                let mut points: Vec<_> = radii.iter().enumerate().map(at).collect();
                points.dedup();
                ring(&points)
            })
        });
        let any = prop::collection::vec((0i32..24, 0i32..24), 3..30).prop_map(|p| ring(&p));
        let box_ = ((0i32..20, 0i32..20), (1i32..9, 1i32..9))
            .prop_map(|((x, y), (w, h))| square(x, y, x + w, y + h));
        prop_oneof![3 => star, 2 => any, 2 => box_]
    }

    #[test]
    fn a_small_ring_checks_as_every_pair_of_its_edges_says() {
        let seen = std::cell::RefCell::new([0usize; 2]);
        let mut runner = proptest::test_runner::TestRunner::deterministic();
        runner
            .run(&small_ring(), |r| {
                let n = r.len() - 1;
                let edge = |i: usize| (r[i], r[i + 1]);
                let apart = |i: usize, j: usize| i != j && (i + 1) % n != j && (j + 1) % n != i;
                let meet =
                    (0..n).any(|i| (0..n).any(|j| apart(i, j) && segments_meet(edge(i), edge(j))));
                let bad = r.len() < 4 || ring_area2(&r) == 0 || folds_back(&r) || meet;
                seen.borrow_mut()[usize::from(bad)] += 1;
                proptest::prop_assert_eq!(check_lone_ring(&r).is_err(), bad);
                Ok(())
            })
            .unwrap();
        let [good, bad] = seen.into_inner();
        assert!(good > 40 && bad > 40, "good {good} bad {bad}");
    }

    #[test]
    fn small_parts_cross_as_the_whole_check_says() {
        let seen = std::cell::RefCell::new([0usize; 3]);
        let mut runner = proptest::test_runner::TestRunner::deterministic();
        runner
            .run(&(small_ring(), small_ring()), |(a, b)| {
                proptest::prop_assume!(check_lone_ring(&a).is_ok() && check_lone_ring(&b).is_ok());
                let whole = check_polygons(&[vec![a.clone()], vec![b.clone()]]).is_err();
                let small = small_rings_cross(&a, &b);
                seen.borrow_mut()[small.map_or(2, usize::from)] += 1;
                proptest::prop_assert_eq!(small.unwrap_or(whole), whole);
                proptest::prop_assert_eq!(parts_cross(&[a], &[b]), whole);
                Ok(())
            })
            .unwrap();
        let [no, yes, unsure] = seen.into_inner();
        assert!(no > 20 && yes > 20 && unsure > 5, "{no} {yes} {unsure}");
    }

    /// Two parcels: beside each other along an edge, corner to corner, one
    /// in the other, and a unit apart.
    #[test]
    fn parcels_cross_when_they_share_an_edge() {
        let a = [square(0, 0, 4, 4)];
        for (b, cross) in [
            (square(4, 1, 8, 3), true),
            (square(4, 4, 8, 8), false),
            (square(1, 1, 3, 3), true),
            (square(5, 0, 8, 4), false),
        ] {
            let b = [b];
            assert_eq!(parts_cross(&a, &b), cross, "{b:?}");
        }
    }

    #[test]
    fn a_part_in_a_lake_but_crossing_the_shore_is_an_overlap() {
        // The part's first vertex is in the lake; its far corner is on land.
        // A one-vertex test would call this an island (#748).
        let lake = vec![square(0, 0, 20, 20), square(2, 2, 18, 18)];
        let part = vec![square(5, 5, 19, 10)];
        assert_eq!(check_polygons(&[lake, part]), Err(Defect::PartsOverlap));
    }

    /// Rings as decoded from a tile (open), to closed tile rings.
    fn decoded(rings: &[&[(i32, i32)]]) -> Vec<TileRing> {
        rings.iter().map(|r| ring(r)).collect()
    }

    /// Madagascar adm4 feature 7844 at z4 4/10/8 (#748): two parts that share
    /// the vertices (669, 3653) and (677, 3659) and overlap between them. No
    /// edge crosses another and neither part's first vertex is inside the
    /// other.
    fn madagascar_7844() -> Vec<Vec<TileRing>> {
        vec![
            decoded(&[&[(679, 3655), (677, 3659), (669, 3653), (677, 3648)]]),
            decoded(&[&[(668, 3656), (669, 3653), (673, 3654), (677, 3659)]]),
        ]
    }

    #[test]
    fn parts_crossing_at_shared_vertices_are_caught_madagascar_7844() {
        assert_eq!(
            check_polygons(&madagascar_7844()),
            Err(Defect::PartsOverlap)
        );
        let fixed = finalize_polygons(
            madagascar_7844(),
            &crate::diagnostics::Diagnostics::default(),
        );
        assert_eq!(check_polygons(&fixed), Ok(()));
        assert_eq!(fixed.len(), 1, "the overlapping parts merge");
    }

    #[test]
    fn a_part_inside_another_touching_its_boundary_is_nested_moldova_5749() {
        // ftw-moldova z6 6/37/22 feature 5749: the small part sits inside the
        // big one and touches it at (492, 1421), a vertex of both.
        let parts = vec![
            decoded(&[&[(492, 1421), (488, 1420), (489, 1420), (490, 1420)]]),
            decoded(&[&[
                (488, 1413),
                (494, 1414),
                (492, 1421),
                (490, 1427),
                (485, 1425),
            ]]),
        ];
        assert_eq!(check_polygons(&parts), Err(Defect::NestedShells));
        assert_eq!(
            check_polygons(&finalize_polygons(
                parts,
                &crate::diagnostics::Diagnostics::default()
            )),
            Ok(())
        );
    }

    #[test]
    fn holes_touching_the_exterior_twice_are_caught_madagascar_15595() {
        // Madagascar adm4 z4 4/10/8 feature 15595: both holes touch the
        // exterior at two vertices each.
        let poly = decoded(&[
            &[
                (-125, 3998),
                (-125, 3994),
                (-122, 3994),
                (-122, 3991),
                (-118, 3991),
                (-124, 3983),
                (-113, 3982),
                (-115, 3995),
                (-117, 3992),
                (-117, 4002),
                (-121, 3997),
                (-121, 3998),
            ],
            &[(-118, 3991), (-118, 3993), (-117, 3992)],
            &[(-121, 3997), (-120, 3995), (-121, 3995)],
        ]);
        assert_eq!(
            check_polygons(std::slice::from_ref(&poly)),
            Err(Defect::DisconnectedInterior)
        );
        assert_eq!(
            check_polygons(&finalize_polygons(
                vec![poly],
                &crate::diagnostics::Diagnostics::default()
            )),
            Ok(())
        );
    }

    #[test]
    fn a_hole_snapped_outside_is_caught_madagascar_10108() {
        // Madagascar adm4 --verbatim z1 1/1/1 feature 10108.
        let poly = decoded(&[
            &[
                (1045, 385),
                (1043, 386),
                (1042, 386),
                (1043, 385),
                (1043, 384),
                (1044, 384),
                (1044, 383),
                (1045, 383),
            ],
            &[(1043, 385), (1042, 384), (1042, 385)],
        ]);
        assert_eq!(
            check_polygons(std::slice::from_ref(&poly)),
            Err(Defect::HoleOutsideShell)
        );
        let fixed = finalize_polygons(vec![poly], &crate::diagnostics::Diagnostics::default());
        assert_eq!(check_polygons(&fixed), Ok(()));
        assert!(fixed.iter().all(|p| p.len() == 1), "the stray hole is gone");
    }

    #[test]
    fn rings_touching_at_a_vertex_without_crossing_are_fine() {
        // Two triangles meeting tip to tip, and a hole touching its
        // exterior at a vertex from inside.
        let a = vec![ring(&[(0, 0), (10, 0), (5, 5)])];
        let b = vec![ring(&[(5, 5), (10, 10), (0, 10)])];
        assert_eq!(check_polygons(&[a, b]), Ok(()));
        let shell = ring(&[(0, 0), (10, 0), (10, 10), (0, 10)]);
        let hole = ring(&[(10, 5), (5, 3), (5, 7)]);
        assert_eq!(check_polygons(&[vec![shell, hole]]), Ok(()));
    }

    /// A feature (six parts, 509 vertices) whose union `i_overlay` 9.1's OGC
    /// extraction returned with a hole attached to the wrong exterior: every ring right, the
    /// grouping wrong ("Hole lies outside shell"). The repair binds holes
    /// itself.
    #[test]
    fn repair_binds_each_hole_to_the_exterior_that_contains_it() {
        let parts: Vec<Vec<TileRing>> =
            serde_json::from_str(include_str!("hole_binding_748.json")).expect("fixture");
        assert!(check_polygons(&parts).is_err());
        let fixed = repair_polygons(&parts);
        assert_eq!(check_polygons(&fixed), Ok(()));
        let area = |ps: &[Vec<TileRing>]| -> i64 {
            ps.iter()
                .flat_map(|p| p.iter().enumerate())
                .map(|(i, r)| if i == 0 { 1 } else { -1 } * ring_area2(r).abs())
                .sum()
        };
        assert!(area(&fixed) > 0);
    }

    /// #772 (P1 tail): binding scanned every hole for every shell. An
    /// overlay of a merged feature has thousands of each.
    #[test]
    fn hole_binding_considers_only_holes_near_each_shell() {
        let mut shells = Vec::new();
        let mut holes = Vec::new();
        for c in 0..50 {
            for r in 0..40 {
                let (x, y) = (10 * c, 10 * r);
                shells.push(vec![square(x, y, x + 8, y + 8)]);
                holes.push(square(x + 2, y + 2, x + 4, y + 4));
            }
        }
        let expected: Vec<Vec<TileRing>> = shells
            .iter()
            .zip(&holes)
            .map(|(s, h)| vec![s[0].clone(), h.clone()])
            .collect();
        BIND_TESTS.with(|c| c.set(0));
        bind_holes(&mut shells, holes);
        let considered = BIND_TESTS.with(|c| c.get());
        assert_eq!(shells, expected);
        assert!(
            considered < 2000 * 2000 / 10,
            "{considered} pairs considered"
        );
    }

    /// Smallest containing shell, the first of equal ones, holes in input
    /// order: as the shell-by-shell scan bound them, on random nested rings.
    #[test]
    fn hole_binding_matches_the_shell_by_shell_scan() {
        fn reference(shells: &mut [Vec<TileRing>], holes: Vec<TileRing>) {
            let areas: Vec<i64> = shells.iter().map(|s| ring_area2(&s[0]).abs()).collect();
            let mut targets: Vec<Option<usize>> = vec![None; holes.len()];
            for (i, shell) in shells.iter().enumerate() {
                for (k, h) in holes.iter().enumerate() {
                    if targets[k].is_none_or(|old| areas[i] < areas[old])
                        && box_within(ring_box(h), ring_box(&shell[0]))
                        && locate_ring(h, &shell[0]) == Loc::Inside
                    {
                        targets[k] = Some(i);
                    }
                }
            }
            for (hole, target) in holes.into_iter().zip(targets) {
                if let Some(i) = target {
                    shells[i].push(hole);
                }
            }
        }
        let mut seed = 0x77_2b_u64;
        let mut next = move |m: i32| {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (seed >> 33) as i32 % m
        };
        for _ in 0..200 {
            let shells: Vec<Vec<TileRing>> = (0..=next(30))
                .map(|_| {
                    let (x, y, w) = (next(200), next(200), 4 + next(120));
                    vec![square(x, y, x + w, y + next(2) + w)]
                })
                .collect();
            let holes: Vec<TileRing> = (0..next(60))
                .map(|_| {
                    let (x, y, w) = (next(300), next(300), 1 + next(10));
                    square(x, y, x + w, y + w)
                })
                .collect();
            let (mut a, mut b) = (shells.clone(), shells);
            bind_holes(&mut a, holes.clone());
            reference(&mut b, holes);
            assert_eq!(a, b);
        }
    }

    #[test]
    fn hole_binding_keeps_order_and_chooses_first_smallest_shell() {
        let big = ring(&[(0, 0), (40, 0), (40, 40), (0, 40)]);
        let small = ring(&[(5, 5), (20, 5), (20, 20), (5, 20)]);
        let distant = ring(&[(50, 50), (60, 50), (60, 60), (50, 60)]);
        let big_only = ring(&[(2, 2), (3, 2), (3, 3), (2, 3)]);
        let small_only = ring(&[(8, 8), (9, 8), (9, 9), (8, 9)]);
        let touching = ring(&[(0, 10), (2, 11), (2, 9)]);
        // Every vertex is on the shell: an edge midpoint settles nesting.
        let diamond = ring(&[(0, 20), (20, 0), (40, 20), (20, 40)]);
        let far = ring(&[(55, 55), (56, 55), (56, 56), (55, 56)]);
        let outside = ring(&[(70, 70), (71, 70), (71, 71), (70, 71)]);
        let mut shells = vec![
            vec![big.clone()],
            vec![small.clone()],
            vec![small.clone()],
            vec![distant.clone()],
        ];
        bind_holes(
            &mut shells,
            vec![
                big_only.clone(),
                small_only.clone(),
                touching.clone(),
                diamond.clone(),
                far.clone(),
                outside,
                big.clone(),
            ],
        );
        assert_eq!(
            shells,
            vec![
                vec![big, big_only, touching, diamond],
                vec![small.clone(), small_only],
                vec![small],
                vec![distant, far],
            ],
        );
    }

    /// Snapped rings of the two Madagascar ADM4 features from #779.
    #[test]
    fn madagascar_small_crossings_keep_fill() {
        for points in [
            &[(2043, 1132), (2045, 1131), (2044, 1130), (2044, 1132)][..],
            &[
                (2275, 667),
                (2276, 666),
                (2274, 665),
                (2275, 665),
                (2275, 666),
            ][..],
        ] {
            let fixed = finalize_polygons(
                vec![vec![ring(points)]],
                &crate::diagnostics::Diagnostics::default(),
            );
            assert_eq!(check_polygons(&fixed), Ok(()));
            assert!(filled_area2(&fixed) > 0, "lost {points:?}");
        }
    }

    #[test]
    fn thin_snapped_bowtie_keeps_recoverable_fill() {
        let parts = vec![vec![ring(&[
            (100, 100),
            (110, 101),
            (100, 101),
            (110, 100),
        ])]];
        let fixed = finalize_polygons(parts, &crate::diagnostics::Diagnostics::default());
        assert_eq!(check_polygons(&fixed), Ok(()));
        assert_eq!(filled_area2(&fixed), 10);
    }

    fn filled_area2(parts: &[Vec<TileRing>]) -> i64 {
        parts
            .iter()
            .flat_map(|p| p.iter().enumerate())
            .map(|(i, r)| {
                if i == 0 {
                    ring_area2(r).abs()
                } else {
                    -ring_area2(r).abs()
                }
            })
            .sum()
    }

    #[test]
    fn crossing_hole_keeps_positive_fill() {
        let fixed = finalize_polygons(
            vec![vec![square(0, 0, 10, 10), square(5, 5, 15, 15)]],
            &crate::diagnostics::Diagnostics::default(),
        );
        assert_eq!(check_polygons(&fixed), Ok(()));
        assert_eq!(filled_area2(&fixed), 150);
    }

    #[test]
    fn repair_preserves_fill_against_independent_unary_union() {
        use geo::orient::{Direction, Orient};

        let mut seed = 0x779_u64;
        let mut next = move || {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (seed >> 33) as i32
        };
        let (mut repaired, mut kept) = (0, 0);
        for case in 0..3000 {
            let origin = [-512, 0, 4096][case % 3];
            // Each part has known, orientation-independent fill. Overlaps
            // between parts still require the integer repair. Rectilinear
            // edges keep intersections on-grid, so no rounding tolerance
            // can hide a missing component or an incorrectly bound hole.
            let parts: Vec<Vec<TileRing>> = (0..=next() % 4)
                .map(|_| {
                    let (x, y) = (origin + 4 * (next() % 20), origin + 4 * (next() % 20));
                    let (w, h) = (12 + 4 * (next() % 10), 12 + 4 * (next() % 10));
                    let mut rings = vec![square(x, y, x + w, y + h)];
                    if next() % 2 == 0 {
                        rings.push(square(x + 4, y + 4, x + w - 4, y + h - 4));
                    }
                    for r in &mut rings {
                        if next() % 2 == 0 {
                            r.reverse();
                        }
                    }
                    rings
                })
                .collect();
            let source = as_geo(&parts).orient(Direction::Default);
            let expected = geo::algorithm::unary_union(&source.0);
            let out = finalize_polygons(parts.clone(), &crate::diagnostics::Diagnostics::default());
            assert_eq!(
                check_polygons(&out),
                Ok(()),
                "case {case}: {parts:?} -> {out:?}"
            );
            assert_eq!(
                filled_area2(&out) as f64 / 2.0,
                expected.unsigned_area(),
                "area, case {case}: {parts:?} -> {out:?}"
            );
            assert_eq!(
                as_geo(&out).xor(&expected).unsigned_area(),
                0.0,
                "region, case {case}: {parts:?} -> {out:?}"
            );
            if out == parts {
                kept += 1;
            } else {
                repaired += 1;
            }
        }
        assert!(
            repaired > 1000 && kept > 50,
            "repaired={repaired} kept={kept}"
        );
    }

    /// Arbitrary self-crossing rings retain the broader validity stress
    /// coverage; fill is checked independently above, never by re-running
    /// the repair as its own oracle.
    #[test]
    fn repair_always_passes_the_check_on_random_input() {
        let mut seed = 0x748_u64;
        let mut next = move || {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (seed >> 33) as i32
        };
        let (mut repaired, mut kept) = (0, 0);
        for _ in 0..3000 {
            let parts: Vec<Vec<TileRing>> = (0..=next() % 3)
                .map(|_| {
                    (0..=next() % 3)
                        .map(|_| {
                            let n = 3 + next() % 6;
                            let pts: Vec<_> = (0..n).map(|_| (next() % 10, next() % 10)).collect();
                            ring(&pts)
                        })
                        .collect()
                })
                .collect();
            let out = finalize_polygons(parts.clone(), &crate::diagnostics::Diagnostics::default());
            assert_eq!(check_polygons(&out), Ok(()), "{parts:?} -> {out:?}");
            if out == parts {
                kept += 1;
            } else {
                repaired += 1;
            }
        }
        assert!(
            repaired > 1000 && kept > 50,
            "repaired={repaired} kept={kept}"
        );
    }

    /// #772: a repaired feature whose overlay already passed the check inside
    /// the repair is not checked a second time; the check is a full sweep
    /// of a merged feature that can span the tile.
    #[test]
    fn a_repair_that_passed_its_check_is_not_checked_again() {
        let parts = vec![vec![square(0, 0, 10, 10)], vec![square(5, 5, 15, 15)]];
        CHECKS.with(|c| c.set(0));
        let fixed = finalize_polygons(parts, &crate::diagnostics::Diagnostics::default());
        assert_eq!(fixed.len(), 1);
        // The input's check, then the overlay's inside the repair.
        assert_eq!(CHECKS.with(|c| c.get()), 2);
    }

    #[test]
    fn repair_unions_overlapping_parts_under_the_positive_rule() {
        let parts = vec![vec![square(0, 0, 10, 10)], vec![square(5, 5, 15, 15)]];
        let fixed = finalize_polygons(parts, &crate::diagnostics::Diagnostics::default());
        assert_eq!(fixed.len(), 1);
        assert_eq!(check_polygons(&fixed), Ok(()));
        let area: i64 = fixed.iter().flatten().map(|r| ring_area2(r)).sum();
        // 100 + 100 - 25, twice, whatever the output orientation.
        assert_eq!(area.abs(), 350);
    }

    #[test]
    fn repair_drops_a_hole_outside_its_exterior() {
        let parts = vec![vec![square(0, 0, 10, 10), square(20, 20, 30, 30)]];
        let fixed = finalize_polygons(parts, &crate::diagnostics::Diagnostics::default());
        assert_eq!(fixed, vec![vec![fixed[0][0].clone()]]);
        assert_eq!(ring_area2(&fixed[0][0]).abs(), 200);
    }

    #[test]
    fn repair_splits_a_pinched_ring_into_valid_parts() {
        let r = ring(&[(0, 0), (5, 5), (10, 0), (10, 10), (5, 5), (0, 10)]);
        let fixed = finalize_polygons(vec![vec![r]], &crate::diagnostics::Diagnostics::default());
        assert_eq!(check_polygons(&fixed), Ok(()));
        assert_eq!(fixed.len(), 2);
    }

    #[test]
    fn repair_keeps_a_hole_touching_twice_valid() {
        let hole = ring(&[(0, 5), (5, 2), (10, 5), (5, 8)]);
        let fixed = finalize_polygons(
            vec![vec![square(0, 0, 10, 10), hole]],
            &crate::diagnostics::Diagnostics::default(),
        );
        assert_eq!(check_polygons(&fixed), Ok(()));
        let area: i64 = fixed.iter().flatten().map(|r| ring_area2(r).abs()).sum();
        assert_eq!(area, 200 - 60, "the square less the diamond, in two halves");
    }

    thread_local! {
        /// Giant overlays this thread gave a pool.
        pub(super) static GIANT_POOLS: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    }

    /// Held by the tests that count on [`GIANT_BUSY`].
    static GIANTS: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// Parcels on a jittered lattice share edges; `tear` moves some of
    /// their corners, so neighbours cross, overlap or gape.
    fn torn_parcels(
        next: &mut impl FnMut(i32) -> i32,
        n: i32,
        cell: i32,
        tear: i32,
    ) -> Vec<Vec<TileRing>> {
        let corner: Vec<(i32, i32)> = (0..(n + 1) * (n + 1))
            .map(|i| {
                let (x, y) = (i % (n + 1) * cell, i / (n + 1) * cell);
                (x + next(cell / 2), y + next(cell / 2))
            })
            .collect();
        let mut parts: Vec<Vec<TileRing>> = Vec::new();
        for i in 0..n * n {
            let at = |dx, dy| corner[((i / n + dy) * (n + 1) + i % n + dx) as usize];
            let mut pts = [at(0, 0), at(1, 0), at(1, 1), at(0, 1)];
            if next(100) < tear {
                pts[next(4) as usize].0 += next(2 * cell) - cell;
            }
            if next(5) > 1 {
                parts.push(vec![ring(&pts)]);
            }
        }
        // Fans of thin triangles: many edges end at one vertex.
        for _ in 0..next(40) {
            let hub = corner[next(n * n) as usize];
            for _ in 0..next(60) {
                let far = |r: i32| (hub.0 + r - 100, hub.1 - 60);
                let r = next(200);
                parts.push(vec![ring(&[hub, far(r), far(r + 1 + next(6))])]);
            }
        }
        parts
    }

    /// The split strategy changes no ring and no order.
    #[test]
    fn a_fragmented_union_is_the_listed_one() {
        let mut seed = 0x922_u64;
        let mut next = move |n: i32| {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (seed >> 33) as i32 % n
        };
        for case in 0..15 {
            let (n, cell) = (2 + next(12), 4 + next(60));
            let tear = [0, 3, 40][case % 3];
            let parts = torn_parcels(&mut next, n, cell, tear);
            for scale in [2, 1] {
                let auto = overlay_polygons_from(&parts, scale, usize::MAX, usize::MAX);
                let frag = overlay_polygons_from(&parts, scale, 0, usize::MAX);
                assert!(auto == frag, "case {case}, scale {scale}");
            }
        }
    }

    /// #922: a giant union's parallel solver returns the serial one's rings,
    /// in the same order. The outlines are over the 65,536 edges that
    /// `i_overlay` sorts in parallel (it splits in parallel from 32,000).
    /// A lone worker, and one that finds every thread claimed, stay serial.
    #[test]
    fn a_giant_union_is_the_serial_one() {
        let _giants = GIANTS.lock().unwrap_or_else(|e| e.into_inner());
        let on = |workers: usize, parts: &[Vec<TileRing>], scale, held: bool| {
            let pool = rayon::ThreadPoolBuilder::new().num_threads(workers);
            pool.build().unwrap().install(|| {
                let _held = held.then(|| GiantPool::claim().expect("no other giant runs"));
                GIANT_POOLS.with(|n| n.set(0));
                let union = overlay_polygons_from(parts, scale, usize::MAX, 0);
                (union, GIANT_POOLS.with(std::cell::Cell::get))
            })
        };
        let mut seed = 0x922_u64;
        let mut next = move |n: i32| {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (seed >> 33) as i32 % n
        };
        for (cell, tear) in [(8, 3), (20, 40)] {
            let n = 290 + next(60);
            let parts = torn_parcels(&mut next, n, cell, tear);
            for scale in [2, 1] {
                let serial = overlay_polygons_from(&parts, scale, usize::MAX, usize::MAX);
                let drawn: usize = serial.iter().flatten().map(Vec::len).sum();
                assert!(scale == 1 || drawn > 1 << 16, "only {drawn} vertices");
                let mut runs = vec![(4, false, 1)];
                if (cell, scale) == (8, 1) {
                    runs.extend([(4, true, 0), (1, false, 0)]);
                }
                for (workers, held, pools) in runs {
                    let (union, used) = on(workers, &parts, scale, held);
                    assert_eq!(used, pools, "{workers} workers, claimed: {held}");
                    assert!(union == serial, "cell {cell}, scale {scale}");
                }
            }
        }
    }

    /// #922: what a giant union writes does not depend on the threads it gets,
    /// so not on what else runs: grids that overlap, borders with T-junctions,
    /// and piles of equal features, which merge to few edges.
    #[test]
    fn a_giant_union_writes_the_same_bytes_on_any_threads() {
        let _giants = GIANTS.lock().unwrap_or_else(|e| e.into_inner());
        let on = |workers: usize, parts: &[Vec<TileRing>]| {
            let pool = rayon::ThreadPoolBuilder::new().num_threads(workers);
            pool.build().unwrap().install(|| {
                GIANT_POOLS.with(|n| n.set(0));
                let bytes = crate::mvt::encode_finalized(&repair_polygons(parts));
                (bytes, GIANT_POOLS.with(std::cell::Cell::get) > 0)
            })
        };
        for case in 0..6 {
            let mut seed = 0x922_u64 + case;
            let mut next = move |n: i32| {
                seed = seed
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                (seed >> 33) as i32 % n
            };
            let mut parts = Vec::new();
            match case {
                // Grids over each other, their lines often the same.
                0 => {
                    for _ in 0..4 {
                        let (cell, x0, y0) = (4 + next(9), next(9), next(9));
                        for i in 0..80 * 80 {
                            let (x, y) = (x0 + i % 80 * cell, y0 + i / 80 * cell);
                            if next(4) > 0 {
                                parts.push(vec![square(x, y, x + cell, y + cell)]);
                            }
                        }
                    }
                }
                // Bricks: each row's corners lie on the edges of the next.
                1 => {
                    for i in 0..150 * 150 {
                        let (w, h) = (6 + 2 * next(2), 4);
                        let (x, y) = (i % 150 * 8 + i / 150 % 2 * 4, i / 150 * h);
                        if next(6) > 0 {
                            parts.push(vec![square(x, y, x + w, y + h)]);
                        }
                    }
                }
                2 => parts = torn_parcels(&mut next, 190, 6, 40),
                // Crossing slivers and triangles.
                3 => {
                    for _ in 0..24_000 {
                        let (x, y) = (next(2000), next(2000));
                        let mut at = |r| (x + next(r) - r / 2, y + next(r) - r / 2);
                        let tri = [at(60), at(20), at(60)];
                        let r = ring(&tri);
                        if ring_area2(&r) != 0 {
                            parts.push(vec![r]);
                        }
                    }
                }
                // The same few features many times: few, and very few edges.
                k => {
                    let few = torn_parcels(&mut next, if k == 4 { 60 } else { 8 }, 12, 40);
                    while parts.iter().flatten().map(Vec::len).sum::<usize>() < GIANT_EDGES {
                        parts.extend(few.iter().cloned());
                    }
                }
            }
            let edges: usize = parts.iter().flatten().map(Vec::len).sum();
            assert!(edges >= GIANT_EDGES, "case {case}: only {edges} edges");
            let (serial, pooled) = on(1, &parts);
            assert!(!pooled);
            let (bytes, pooled) = on(64, &parts);
            assert!(pooled, "case {case}: no pool");
            assert!(bytes == serial, "case {case}: the bytes differ");
        }
    }

    #[test]
    fn a_panic_in_a_giant_overlay_reaches_the_caller() {
        let _giants = GIANTS.lock().unwrap_or_else(|e| e.into_inner());
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(2)
            .build()
            .unwrap();
        let caught = pool.install(|| {
            let giant = GiantPool::claim().expect("no other giant runs");
            let run = || giant.run(|| panic!("in the overlay"));
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(run))
        });
        let panic = caught.map(|_: Option<()>| ()).unwrap_err();
        assert_eq!(panic.downcast_ref(), Some(&"in the overlay"));
        assert_eq!(GIANT_BUSY.load(std::sync::atomic::Ordering::Relaxed), 0);
    }

    /// `parts` repaired in the tile above and in the one below it, whose units
    /// count from 4096 further: the same polygons.
    fn assert_repair_is_tile_free(parts: &[Vec<TileRing>]) {
        let moved = |parts: &[Vec<TileRing>], d: i32| -> Vec<Vec<TileRing>> {
            let ring = |r: &TileRing| r.iter().map(|&(x, y)| (x + d, y + d)).collect();
            let part = |p: &Vec<TileRing>| p.iter().map(ring).collect();
            parts.iter().map(part).collect()
        };
        let want = repair_polygons(&moved(parts, 4096));
        assert_eq!(moved(&repair_polygons(parts), 4096), want);
    }

    /// The bowtie crosses itself at (-66.5, -66.5).
    #[test]
    fn a_crossing_on_a_half_unit_is_one_vertex_in_both_tiles() {
        let bowtie = vec![(-70, -70), (-63, -63), (-63, -70), (-70, -63), (-70, -70)];
        assert_repair_is_tile_free(&[vec![bowtie]]);
    }

    #[test]
    fn a_repair_is_the_same_in_every_tile() {
        use proptest::prelude::*;
        let parts = proptest::collection::vec(small_ring().prop_map(|r| vec![r]), 1..4);
        let mut runner = proptest::test_runner::TestRunner::deterministic();
        runner
            .run(&parts, |mut parts| {
                // Into the buffer north west of the tile.
                parts
                    .iter_mut()
                    .flatten()
                    .flatten()
                    .for_each(|p| *p = (p.0 - 70, p.1 - 70));
                assert_repair_is_tile_free(&parts);
                Ok(())
            })
            .unwrap();
    }
}
