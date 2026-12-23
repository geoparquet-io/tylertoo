//! Tiny-polygon accumulation for coarse levels (#384).
//!
//! At a coarse level most small polygons fail the visibility gate or lose
//! their thinning cell and vanish. Each one is invisible on its own, but
//! together they are the map: a country of 25 m fields is 90% farmland at
//! z0, and a level that shows none of it is wrong, not merely sparse.
//! tippecanoe answers this with its tiny-polygon reduction — surviving tiny
//! rings contribute area to a running total, and each time the total crosses
//! one placeholder's worth a placeholder square is emitted where the
//! polygon that crossed it sits. Dense regions read as dense, and the
//! placeholder area tracks the dropped area: a polygon contributes at most
//! one placeholder of area, and a patch keeps less than one `T` unemitted.
//!
//! We run the accumulator once per level on the cell-winner levels from
//! before the density budget, over polygons excluded by the visibility gate
//! or thinning. Polygons deferred only by the budget contribute no area.
//! Contributions are bucketed into [`ACCUMULATE_CELL_GSD`]-wide patches —
//! 1/32 of a level's 1024-pixel
//! tile, so a patch holds ~1,000 placeholders' worth of area and a region
//! that is 40% fields yields ~400 squares per patch rather than none (an
//! accumulation scope the size of one placeholder would need 100% coverage
//! to emit anything). The polygon that pushes a patch's total across the threshold
//! becomes that level's **carrier**: it is added to the level and rendered
//! as a threshold-area square at its representative point, carrying its own
//! attributes — exactly as tippecanoe's placeholder does. The threshold is
//! the level's placeholder side squared (one GSD, floored at one tile unit),
//! the same `T` the per-feature `--collapse-square` dither uses, so the two
//! agree on what a
//! placeholder is worth; the difference is that the dither only ever saw
//! polygons that survived assignment, while this sees gate and thinning losers.
//!
//! Deterministic: input order and integer cell keys, no randomness — and
//! computed once on the pass-1 feature table, so every engine reads the
//! same carrier set (the reason the per-feature dither exists is engine
//! independence; this keeps it).
//!
//! Divergences from tippecanoe's `reduce_tiny_poly` (clip.cpp): (a) it only
//! accumulates rings with area ≤ `tiny_polygon_size²` and keeps larger
//! rings as geometry, whereas we clamp each polygon's contribution to one
//! placeholder instead of skipping large ones — they were already dropped
//! by the gate or thinning here, so there is no geometry to keep; (b) it
//! places the placeholder at the ring's first vertex with side
//! `tiny_polygon_size` (default 2 px), whereas ours sits at the polygon's
//! representative point with side one GSD, whatever the simplify factor
//! (#745); (c) tippecanoe rate-thins before tiny-polygon reduction (tile.cpp),
//! so its tiny-square density falls with the rate. We keep every
//! tiny-polygon square whatever the rate: thinning them leaves coarse zooms
//! blank on dense small-polygon data (#875).
//! Features placed by an entry-zoom ladder (#364) are never accumulated:
//! the ladder decides where they first appear.

use rayon::prelude::*;

use super::assign::{gsd_to_coord_units, FeatureKind, FeatureTable};
use super::level::{Crs, MemoryProfile};
use super::simplify::{
    dither_u01, export_zoom, level_tolerance, placeholder_side, CollapseMode, Representation,
};

/// A carrier's row index in the streamed assignment (#928): `u32`, half a
/// `usize`. A longer stream takes the table path ([`carrier_rows_fit`]).
pub type CarrierRow = u32;

/// One level's carrier rows, ascending. They stay resident from the
/// assignment through pass 2 and the plan clone, so they are held as `u32`
/// unless a row is past it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CarrierRows {
    /// Every row fits a [`CarrierRow`].
    Narrow(Vec<CarrierRow>),
    /// Some row does not.
    Wide(Vec<usize>),
}

impl Default for CarrierRows {
    fn default() -> Self {
        Self::Narrow(Vec::new())
    }
}

impl From<Vec<usize>> for CarrierRows {
    fn from(rows: Vec<usize>) -> Self {
        let narrow: Option<Vec<CarrierRow>> = rows.iter().map(|&r| r.try_into().ok()).collect();
        narrow.map_or(Self::Wide(rows), Self::Narrow)
    }
}

impl CarrierRows {
    /// How many carriers the level has.
    pub fn len(&self) -> usize {
        match self {
            Self::Narrow(rows) => rows.len(),
            Self::Wide(rows) => rows.len(),
        }
    }

    /// Whether the level has no carrier.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Whether row `g` is a carrier at this level.
    #[inline]
    pub fn contains(&self, g: usize) -> bool {
        match self {
            Self::Narrow(rows) => {
                CarrierRow::try_from(g).is_ok_and(|g| rows.binary_search(&g).is_ok())
            }
            Self::Wide(rows) => rows.binary_search(&g).is_ok(),
        }
    }

    /// The rows, ascending.
    pub fn iter(&self) -> impl Iterator<Item = usize> + '_ {
        (0..self.len()).map(move |i| match self {
            Self::Narrow(rows) => rows[i] as usize,
            Self::Wide(rows) => rows[i],
        })
    }
}

/// Whether every row index of a `rows`-row stream fits a [`CarrierRow`].
pub fn carrier_rows_fit(rows: usize) -> bool {
    // In u64: `u32::MAX + 1` overflows a 32-bit `usize`.
    rows as u64 <= u64::from(CarrierRow::MAX) + 1
}

/// Accumulation patch width in GSD multiples: 1/32 of a 1024-pixel tile.
pub const ACCUMULATE_CELL_GSD: f64 = 32.0;

/// Per-level parameters the accumulator needs.
///
/// `#[non_exhaustive]` since #407 added [`zoom`](Self::zoom): build one with
/// [`AccumulateLevel::new`].
#[derive(Debug, Clone, Copy, PartialEq)]
#[non_exhaustive]
pub struct AccumulateLevel {
    /// Ground sample distance in meters.
    pub gsd_meters: f64,
    /// The level's recorded Web Mercator zoom, `None` for an explicit `--gsd`
    /// plan. Fixes the zoom the level is exported at, and so the tile unit
    /// its placeholder side is floored at (#407).
    pub zoom: Option<u8>,
    /// Whether this level accumulates at all ([`level_accumulates`]). The
    /// canonical level never does — every feature is already present there.
    pub enabled: bool,
}

impl AccumulateLevel {
    /// A level of `gsd_meters` at the recorded `zoom` (if any), accumulating
    /// when `enabled`.
    pub fn new(gsd_meters: f64, zoom: Option<u8>, enabled: bool) -> Self {
        Self {
            gsd_meters,
            zoom,
            enabled,
        }
    }
}

/// Whether a level's effective disposition is the placeholder square.
///
/// That is, whether the accumulator runs there: a `square` representation band, or
/// the global `--collapse-square` at a plain-geometry level. A `point` band
/// is points only — its polygons thin on the point grid, and their losers
/// must not come back as squares. Shared by every engine so the carrier
/// sets cannot drift.
pub fn level_accumulates(collapse: CollapseMode, repr: Representation) -> bool {
    match repr {
        Representation::Square => true,
        Representation::Geometry => collapse.is_square(),
        Representation::Point => false,
    }
}

/// Run the accumulator.
///
/// Returns, per level, the **sorted** row indices
/// (`AssignFeature::index`) of that level's carriers: polygons that are not
/// members of the level (`min_level > level`) but must be emitted there as a
/// placeholder square.
///
/// `features`, `min_levels` and `areas` are parallel; `min_levels` must be
/// cell-winner levels, before the density budget. `areas` holds each feature's
/// unsigned area in CRS units² (anything for non-polygons).
///
/// The threshold is `side²`, `side` being the level's `placeholder_side`:
/// one GSD, floored at one tile unit at the level's export zoom (#407,
/// #745). On a floored level (a GSD under one unit, as at a large
/// `--gsd-base`) each patch's residual is dithered into one more carrier
/// with probability `residual / T` (see below). The floor makes every
/// carrier square wide enough for the tile encoder to draw. One `log::info`
/// names the zooms where the floor applies.
///
/// DIVERGENCE FROM TIPPECANOE: tippecanoe's placeholder side is a fixed
/// `tiny_polygon_size` in tile units (clip.cpp `reduce_tiny_poly`); ours is
/// a fixed one GSD. Neither depends on the simplification setting.
///
/// # Panics
///
/// When `features` holds more than `u32::MAX + 1` rows and a level
/// accumulates: the accumulator keys rows by `u32` position.
pub fn tiny_polygon_carriers(
    features: &FeatureTable,
    min_levels: &[u8],
    areas: &[f32],
    levels: &[AccumulateLevel],
    crs: Crs,
    profile: MemoryProfile,
) -> Vec<Vec<usize>> {
    debug_assert_eq!(features.len(), min_levels.len());
    debug_assert_eq!(features.len(), areas.len());
    // Each level reads the shared inputs and writes only its own list, so
    // the levels run concurrently (#817). Each level holds its own
    // occupied-patch map; bounded holds one at a time.
    let run = |(li, level): (usize, &AccumulateLevel)| {
        level_carriers(features, min_levels, areas, li, level, crs)
    };
    let per_level: Vec<(Vec<usize>, Option<f64>)> = if profile == MemoryProfile::Bounded {
        levels.iter().enumerate().map(run).collect()
    } else {
        levels.par_iter().enumerate().map(run).collect()
    };
    let floored_zooms: Vec<f64> = per_level.iter().filter_map(|(_, z)| *z).collect();
    log_floored_zooms(&floored_zooms);
    per_level.into_iter().map(|(c, _)| c).collect()
}

/// One level of [`tiny_polygon_carriers`]: its sorted carrier rows, and its
/// export zoom when the placeholder side is floored there.
fn level_carriers(
    features: &FeatureTable,
    min_levels: &[u8],
    areas: &[f32],
    li: usize,
    level: &AccumulateLevel,
    crs: Crs,
) -> (Vec<usize>, Option<f64>) {
    if !level.enabled {
        return (Vec::new(), None);
    }
    #[cfg(test)]
    super::testutil::rendezvous::arrive("accumulate level");
    let mut acc = LevelAccumulator::<usize>::new(level, crs);
    for (pos, (&ml, &area)) in min_levels.iter().zip(areas).enumerate() {
        if features.kind(pos) != FeatureKind::Polygon || usize::from(ml) <= li {
            continue; // not a polygon, or already present at this level
        }
        if features.entry_level(pos).is_some() {
            continue; // #364: the ladder decides where it first appears
        }
        acc.add(features.indices()[pos], features.center(pos), area);
    }
    acc.finish()
}

/// One level's accumulator, fed one gate/thinning loser at a time in
/// ascending row order: the per-row body of [`tiny_polygon_carriers`],
/// shared with the streaming assignment (#928) so both read the same
/// patches, rounding and dither. `R` is the row index it keeps.
pub(super) struct LevelAccumulator<R = CarrierRow> {
    /// `None` when the level does not accumulate (disabled, or a NaN /
    /// non-positive threshold or patch width).
    active: Option<ActiveLevel<R>>,
    floored_zoom: Option<f64>,
}

struct ActiveLevel<R> {
    threshold: f64,
    cell: f64,
    floored: bool,
    /// foldhash: patch order never reaches the output (it is sorted).
    acc: foldhash::HashMap<(i64, i64), Patch<R>>,
    out: Vec<R>,
}

impl<R: Copy + Ord + Default> LevelAccumulator<R> {
    pub(super) fn new(level: &AccumulateLevel, crs: Crs) -> Self {
        if !level.enabled {
            return Self {
                active: None,
                floored_zoom: None,
            };
        }
        let gsd_units = gsd_to_coord_units(level.gsd_meters, crs);
        let side = placeholder_side(level.gsd_meters, level.zoom, crs);
        let floored = side > level_tolerance(level.gsd_meters, crs, 1.0);
        let floored_zoom = floored.then(|| export_zoom(level.gsd_meters, level.zoom));
        let threshold = side * side;
        let cell = ACCUMULATE_CELL_GSD * gsd_units;
        // NaN / zero guards (a NaN compares false everywhere).
        let valid = !(threshold.is_nan() || threshold <= 0.0 || cell.is_nan() || cell <= 0.0);
        Self {
            active: valid.then(|| ActiveLevel {
                threshold,
                cell,
                floored,
                acc: foldhash::HashMap::default(),
                out: Vec::new(),
            }),
            floored_zoom,
        }
    }

    /// Whether [`Self::add`] can do anything.
    pub(super) fn is_active(&self) -> bool {
        self.active.is_some()
    }

    /// Feed one polygon that is not a member of this level (and not on a
    /// ladder), with its row `index`, bbox centre and f32 area. Returns the
    /// patch key when this call opened the patch.
    pub(super) fn add(&mut self, index: R, (cx, cy): (f64, f64), area: f32) -> Option<(i64, i64)> {
        let level = self.active.as_mut()?;
        let area = f64::from(area);
        if area.is_nan() || area <= 0.0 {
            return None;
        }
        let threshold = level.threshold;
        // DIVERGENCE FROM TIPPECANOE: tippecanoe only accumulates rings
        // with area <= pixel² and keeps larger rings as geometry, so its
        // residual never exceeds one placeholder. Here a non-member is
        // gone whatever its size (gate-failed polygons routinely sit in
        // (T, 2T); thinning losers are unbounded), so clamp
        // the contribution instead: a polygon is worth at most one
        // placeholder, and the residual invariant (< T per patch) holds.
        // DIVERGENCE FROM TIPPECANOE: tippecanoe thins tiny polygons by the
        // rate before `reduce_tiny_poly` (tile.cpp:1966-1972, 2156-2163). We
        // keep every tiny-polygon square, because the thinned result leaves
        // coarse zooms blank on dense small-polygon data (#875). Polygons
        // only the budget dropped never contribute area, as there.
        let area = area.min(threshold);
        // The patch key comes from the bbox centre. A polygon whose bbox
        // spans the antimeridian (lng_min near -180, lng_max near 180)
        // therefore lands in a patch near lng 0, far from where it
        // sits. The rest of the pipeline has no wrap handling either
        // (#342); this stays consistent with it until that lands.
        let key = (
            (cx / level.cell).floor() as i64,
            (cy / level.cell).floor() as i64,
        );
        let opened = !level.acc.contains_key(&key);
        let patch = level.acc.entry(key).or_default();
        patch.total += area;
        if patch.total >= threshold {
            level.out.push(index);
            patch.total -= threshold;
        } else {
            patch.last_free = Some((index, cx, cy));
        }
        opened.then_some(key)
    }

    /// The patch width in coordinate units, when the level accumulates.
    pub(super) fn patch_width(&self) -> Option<f64> {
        self.active.as_ref().map(|l| l.cell)
    }

    /// Close one patch no later row can reach (#928 eviction): its residual
    /// dither runs now instead of at [`Self::finish`]. The carrier list is
    /// sorted there, so the order patches close in does not matter.
    pub(super) fn close_patch(&mut self, key: (i64, i64)) {
        let Some(level) = &mut self.active else {
            return;
        };
        if let Some(patch) = level.acc.remove(&key) {
            if level.floored {
                level.dither(&patch);
            }
        }
    }

    /// `(occupied patches, allocated patch-map bytes)`: the working state
    /// the streaming assignment reports (#928).
    pub(super) fn patch_map_bytes(&self) -> (usize, u64) {
        self.active.as_ref().map_or((0, 0), |l| {
            let slot = std::mem::size_of::<((i64, i64), Patch<R>)>() + 1;
            (l.acc.len(), (l.acc.capacity() * slot) as u64)
        })
    }

    /// Allocated bytes of the carrier list so far.
    pub(super) fn carrier_bytes(&self) -> u64 {
        self.active
            .as_ref()
            .map_or(0, |l| (l.out.capacity() * std::mem::size_of::<R>()) as u64)
    }

    /// The level's sorted carrier rows, and its export zoom when the
    /// placeholder side is floored there.
    pub(super) fn finish(self) -> (Vec<R>, Option<f64>) {
        let Some(level) = self.active else {
            return (Vec::new(), self.floored_zoom);
        };
        let ActiveLevel {
            threshold,
            floored,
            acc,
            mut out,
            ..
        } = level;
        // A patch keeps less than one `T` unemitted. At a floored level `T`
        // is up to several times one GSD², so that
        // truncation would thin sparse patches noticeably (at `--gsd-base
        // 8192`, ~12% of the z3 area in the #407 probe). There, dither the
        // residual instead: the patch's last non-carrier contributor also
        // becomes a carrier with probability `residual / T`, decided by the
        // same anchor hash the `--collapse-square` dither uses, so expected
        // placeholder area equals the clamped dropped area. Unfloored levels
        // keep the plain truncation, byte-identical to before #407.
        if floored {
            for patch in acc.values() {
                if let Some(index) = patch.dithered(threshold) {
                    out.push(index);
                }
            }
        }
        // `features` is in input order and `index` is monotone in it, but
        // sort anyway: the lookup is a binary search.
        out.sort_unstable();
        // Doubling slack would sit resident through pass 2.
        out.shrink_to_fit();
        (out, self.floored_zoom)
    }
}

impl<R: Copy> ActiveLevel<R> {
    fn dither(&mut self, patch: &Patch<R>) {
        if let Some(index) = patch.dithered(self.threshold) {
            self.out.push(index);
        }
    }
}

impl<R: Copy> Patch<R> {
    /// The residual dither's carrier, if the patch's last free contributor
    /// becomes one.
    fn dithered(&self, threshold: f64) -> Option<R> {
        let (index, cx, cy) = self.last_free?;
        (dither_u01(cx, cy) < self.total / threshold).then_some(index)
    }
}

/// One `log::info` naming the zooms where the placeholder side is floored.
pub(super) fn log_floored_zooms(floored_zooms: &[f64]) {
    if !floored_zooms.is_empty() {
        let zooms: Vec<String> = floored_zooms.iter().map(|z| format!("z{z}")).collect();
        log::info!(
            "[convert] tiny-polygon accumulator: at {} a one-GSD placeholder is narrower \
             than one tile unit, so its side is raised to one unit (fewer, visible squares)",
            zooms.join(", ")
        );
    }
}

/// One accumulation patch's running state.
#[derive(Default)]
struct Patch<R> {
    /// Clamped dropped area not yet emitted (`< T` between features).
    total: f64,
    /// The latest contributor that did not become a carrier, with its bbox
    /// centre: the residual dither's candidate on a floored level.
    last_free: Option<(R, f64, f64)>,
}

#[cfg(test)]
mod tests {
    use super::super::assign::AssignFeature;
    use super::super::testutil::rendezvous;

    /// Array-of-structs fixture → the column-major table the engine takes
    /// (#543). Tests build small `Vec<AssignFeature>`/array fixtures; the
    /// pipeline fills a [`FeatureTable`] directly from the scan, so this
    /// conversion exists only here.
    fn table(feats: &[AssignFeature]) -> FeatureTable {
        feats.iter().collect()
    }
    use super::*;

    fn square(index: usize, x: f64, y: f64, side: f64) -> AssignFeature {
        AssignFeature {
            index,
            bbox: [x, y, x + side, y + side],
            kind: FeatureKind::Polygon,
            sort_key: None,
            entry_level: None,
        }
    }

    /// Level 0 at 1000 m (EPSG:3857 so units are meters), tolerance 1×gsd
    /// ⇒ threshold 1e6 m²; accumulation patch = 32×gsd = 32 km.
    fn level() -> Vec<AccumulateLevel> {
        vec![
            AccumulateLevel::new(1000.0, None, true),
            AccumulateLevel::new(10.0, None, false),
        ]
    }

    /// #817 A1: the levels are independent, so they run concurrently; a
    /// serial level loop never has four levels in flight at once.
    #[test]
    fn levels_accumulate_concurrently() {
        let feats: Vec<AssignFeature> = (0..10).map(|i| square(i, 10.0, 10.0, 400.0)).collect();
        let min_levels = vec![4u8; 10];
        let areas = vec![160_000.0f32; 10];
        let levels: Vec<AccumulateLevel> = (0..4)
            .map(|l| AccumulateLevel::new(1000.0 / f64::from(1u32 << l), None, true))
            .collect();
        let pool = rendezvous::pool(4);
        let _guard = rendezvous::arm("accumulate level", 4);
        let out = pool.install(|| {
            tiny_polygon_carriers(
                &table(&feats),
                &min_levels,
                &areas,
                &levels,
                Crs::Epsg3857,
                MemoryProfile::Auto,
            )
        });
        assert!(rendezvous::met(), "the 4 levels never ran at once");
        assert_eq!(out.len(), 4);
    }

    /// #817 review: under bounded, one occupied-patch map at a time.
    #[test]
    fn bounded_accumulates_one_level_at_a_time() {
        let feats: Vec<AssignFeature> = (0..10).map(|i| square(i, 10.0, 10.0, 400.0)).collect();
        let min_levels = vec![4u8; 10];
        let areas = vec![160_000.0f32; 10];
        let levels: Vec<AccumulateLevel> = (0..4)
            .map(|l| AccumulateLevel::new(1000.0 / f64::from(1u32 << l), None, true))
            .collect();
        let pool = rendezvous::pool(4);
        let _guard = rendezvous::arm("accumulate level", 2);
        let out = pool.install(|| {
            tiny_polygon_carriers(
                &table(&feats),
                &min_levels,
                &areas,
                &levels,
                Crs::Epsg3857,
                MemoryProfile::Bounded,
            )
        });
        assert!(
            !rendezvous::met(),
            "bounded must not hold two levels' maps at once"
        );
        assert_eq!(out.len(), 4);
    }

    #[test]
    fn one_carrier_per_threshold_of_dropped_area() {
        // Ten 400×400 m fields (160,000 m² each) in one patch, none
        // present at level 0: 1.6e6 m² ⇒ one square (the 7th field crosses
        // 1e6), with 0.6e6 carried over.
        let feats: Vec<AssignFeature> = (0..10)
            .map(|i| square(i, 10.0 + i as f64 * 5.0, 10.0, 400.0))
            .collect();
        let min_levels = vec![1u8; 10];
        let areas = vec![160_000.0f32; 10];
        let out = tiny_polygon_carriers(
            &table(&feats),
            &min_levels,
            &areas,
            &level(),
            Crs::Epsg3857,
            MemoryProfile::Auto,
        );
        assert_eq!(out[0], vec![6]);
        assert!(out[1].is_empty(), "disabled level accumulates nothing");
    }

    #[test]
    fn present_polygons_and_other_kinds_do_not_accumulate() {
        let mut feats: Vec<AssignFeature> = (0..10).map(|i| square(i, 10.0, 10.0, 400.0)).collect();
        feats[3].kind = FeatureKind::Point;
        let mut min_levels = vec![1u8; 10];
        min_levels[0] = 0; // already a member of level 0
        let areas = vec![160_000.0f32; 10];
        let out = tiny_polygon_carriers(
            &table(&feats),
            &min_levels,
            &areas,
            &level(),
            Crs::Epsg3857,
            MemoryProfile::Auto,
        );
        // 8 polygons accumulate (10 minus the member minus the point):
        // 1.28e6 ⇒ one carrier, and it is the 7th accumulated (index 8).
        assert_eq!(out[0], vec![8]);
    }

    #[test]
    fn cells_accumulate_independently() {
        // Two clusters 100 km apart (different patches), each just under
        // one threshold: no carrier from either alone; together they would
        // have made one.
        let mut feats = Vec::new();
        for i in 0..5 {
            feats.push(square(i, 10.0, 10.0, 400.0));
            feats.push(square(5 + i, 100_000.0, 10.0, 400.0));
        }
        let min_levels = vec![1u8; 10];
        let areas = vec![160_000.0f32; 10]; // 5 × 160k = 800k < 1e6 per cell
        let out = tiny_polygon_carriers(
            &table(&feats),
            &min_levels,
            &areas,
            &level(),
            Crs::Epsg3857,
            MemoryProfile::Auto,
        );
        assert!(out[0].is_empty(), "{:?}", out[0]);
        // Bigger fields: 5 × 300k = 1.5e6 per cell ⇒ one carrier per cell.
        let areas = vec![300_000.0f32; 10];
        let out = tiny_polygon_carriers(
            &table(&feats),
            &min_levels,
            &areas,
            &level(),
            Crs::Epsg3857,
            MemoryProfile::Auto,
        );
        assert_eq!(out[0].len(), 2);
        assert_eq!(out[0], vec![3, 8], "the 4th field of each cell crosses");
    }

    /// A polygon bigger than one placeholder contributes at most one
    /// placeholder's worth (tippecanoe's accounting: it never accumulates
    /// a ring above `pixel²`). Ten fields of 1.4 T must leave NO residual
    /// — the 0.5 T field after them cannot cross on its own.
    #[test]
    fn a_polygon_larger_than_the_threshold_contributes_one_placeholder() {
        let mut feats: Vec<AssignFeature> = (0..10)
            .map(|i| square(i, 10.0 + i as f64 * 5.0, 10.0, 1183.0))
            .collect();
        feats.push(square(10, 100.0, 10.0, 707.0));
        let min_levels = vec![1u8; 11];
        let mut areas = vec![1_400_000.0f32; 10];
        areas.push(500_000.0);
        let out = tiny_polygon_carriers(
            &table(&feats),
            &min_levels,
            &areas,
            &level(),
            Crs::Epsg3857,
            MemoryProfile::Auto,
        );
        assert_eq!(
            out[0],
            (0..10).collect::<Vec<_>>(),
            "one carrier per over-threshold field and none for the 0.5 T tail"
        );
    }

    /// Mixed over-threshold (T..8T) and tiny (0.1 T) fields in one patch:
    /// the emitted area (carriers × T) equals Σ min(area, T) to within one
    /// T, i.e. the residual stays bounded however large the big ones are.
    #[test]
    fn over_threshold_areas_are_clamped_before_accumulating() {
        let t = 1_000_000.0f64;
        let big = [1.5, 3.0, 7.9, 1.01, 5.0, 2.0, 6.5, 1.2, 4.4, 7.0];
        let mut feats = Vec::new();
        let mut areas = Vec::new();
        for (i, &b) in big.iter().enumerate() {
            feats.push(square(2 * i, 10.0 + i as f64 * 5.0, 10.0, 100.0));
            areas.push((b * t) as f32);
            feats.push(square(2 * i + 1, 20.0 + i as f64 * 5.0, 10.0, 100.0));
            areas.push((0.1 * t) as f32);
        }
        let min_levels = vec![1u8; feats.len()];
        let out = tiny_polygon_carriers(
            &table(&feats),
            &min_levels,
            &areas,
            &level(),
            Crs::Epsg3857,
            MemoryProfile::Auto,
        );
        let expected: f64 = areas.iter().map(|&a| f64::from(a).min(t)).sum();
        let emitted = out[0].len() as f64 * t;
        assert!(
            emitted <= expected + 1.0 && emitted > expected - t,
            "{} carriers emit {emitted:e} for {expected:e} of clamped area",
            out[0].len()
        );
        // Every big field is its own carrier; the tinies together make
        // exactly one more (10 × 0.1 T).
        assert_eq!(out[0].len(), big.len() + 1, "{:?}", out[0]);
    }

    /// #364: a feature the entry-zoom ladder placed at level 3 is held out
    /// of levels 0..3 on purpose; its area must not turn into carrier
    /// squares there, however large it is.
    #[test]
    fn laddered_features_are_never_accumulated() {
        let mut feats: Vec<AssignFeature> = (0..3).map(|i| square(i, 10.0, 10.0, 5000.0)).collect();
        for f in &mut feats {
            f.entry_level = Some(3);
        }
        let min_levels = vec![3u8; 3];
        let areas = vec![25_000_000.0f32; 3]; // 25 T each
        let out = tiny_polygon_carriers(
            &table(&feats),
            &min_levels,
            &areas,
            &level(),
            Crs::Epsg3857,
            MemoryProfile::Auto,
        );
        assert!(
            out[0].is_empty(),
            "laddered features became carriers: {:?}",
            out[0]
        );
    }

    /// The per-level switch both engines share: a `point` band never
    /// accumulates, whatever the global disposition.
    #[test]
    fn point_bands_never_accumulate() {
        use CollapseMode as C;
        use Representation as R;
        assert!(level_accumulates(C::Square, R::Geometry));
        assert!(level_accumulates(C::Square, R::Square));
        assert!(level_accumulates(C::Drop, R::Square));
        assert!(!level_accumulates(C::Square, R::Point));
        assert!(!level_accumulates(C::Drop, R::Geometry));
        assert!(!level_accumulates(C::Point, R::Geometry));
        assert!(!level_accumulates(C::Point, R::Point));
    }

    // ---- #407, #745: one GSD, floored at one tile unit -----------------

    /// A level whose GSD is under one tile unit: z7 at `--gsd-base 8192`
    /// has an eighth of the default GSD and one unit is two of them, so
    /// its placeholder side is floored.
    fn floored_level() -> Vec<AccumulateLevel> {
        use super::super::level::gsd_with_base;
        vec![
            AccumulateLevel::new(gsd_with_base(7, 8192.0), Some(7), true),
            AccumulateLevel::new(10.0, None, false),
        ]
    }

    /// On a floored level the per-patch residual is dithered, not
    /// truncated: 400 patches each holding half a placeholder of dropped
    /// area yield about 200 carriers (expected area preserved), where an
    /// unfloored level keeps the plain truncation and yields none.
    #[test]
    fn floored_levels_dither_the_patch_residual() {
        use super::super::simplify::placeholder_side;
        let floored_lv = floored_level();
        let side = placeholder_side(floored_lv[0].gsd_meters, floored_lv[0].zoom, Crs::Epsg3857);
        // One feature per patch at both levels (the coarser has 32 km
        // patches).
        let spacing = 40_000.0;
        let n = 400;
        let feats: Vec<AssignFeature> = (0..n)
            .map(|i| square(i, i as f64 * spacing + 7.3 * i as f64, 10.0, 10.0))
            .collect();
        let min_levels = vec![1u8; n];
        let run = |levels: &[AccumulateLevel], area: f64| {
            let areas = vec![area as f32; n];
            tiny_polygon_carriers(
                &table(&feats),
                &min_levels,
                &areas,
                levels,
                Crs::Epsg3857,
                MemoryProfile::Auto,
            )
            .swap_remove(0)
        };
        let floored = run(&floored_lv, 0.5 * side * side);
        let sd = (n as f64 * 0.25).sqrt();
        assert!(
            (floored.len() as f64 - n as f64 / 2.0).abs() < 4.0 * sd,
            "{} residual carriers of {n} half-full patches",
            floored.len()
        );
        // Unfloored (1000 m GSD: T = 1e6 m²), half a T per patch stays unemitted.
        assert!(run(&level(), 500_000.0).is_empty());
    }

    /// One side serves the accumulator's threshold and [`carrier_square`]:
    /// `placeholder_side` is one GSD when that is at least one tile unit,
    /// the unit otherwise, and the carrier square is exactly that wide.
    #[test]
    fn accumulator_and_carrier_square_share_one_side() {
        use super::super::simplify::{
            carrier_square, level_tolerance, placeholder_side, tile_unit_meters,
        };
        use geo::{BoundingRect, Geometry};
        for crs in [Crs::Epsg3857, Crs::Epsg4326] {
            for gsd_m in [0.3, 9.55, 1000.0, 39_135.76] {
                let gsd = level_tolerance(gsd_m, crs, 1.0);
                let unit = crs.meters_to_units(tile_unit_meters(gsd_m, None));
                let side = placeholder_side(gsd_m, None, crs);
                assert_eq!(side, gsd.max(unit), "{crs:?} {gsd_m}");
                let poly = geo::Rect::new((0.0, 0.0), (side * 0.1, side * 0.1)).to_polygon();
                let sq = carrier_square(&Geometry::Polygon(poly), gsd_m, None, crs)
                    .and_then(|g| g.bounding_rect())
                    .expect("a polygon has a carrier square");
                assert!(
                    (sq.width() - side).abs() <= 1e3 * f64::EPSILON * side,
                    "{crs:?} {gsd_m}"
                );
            }
        }
        assert_eq!(placeholder_side(0.0, None, Crs::Epsg3857), 0.0);
    }

    /// The recorded zoom, not the GSD, fixes the floor: at `--gsd-base 8192`
    /// a z7 level has an eighth of the default GSD, and one unit is two of
    /// them.
    #[test]
    fn the_floor_follows_the_recorded_zoom() {
        use super::super::level::gsd_with_base;
        use super::super::simplify::placeholder_side;
        let g = gsd_with_base(7, 8192.0);
        let side = placeholder_side(g, Some(7), Crs::Epsg3857);
        assert!((side - 2.0 * g).abs() < 1e-9, "{side} vs 2 × {g}");
        // Without the zoom the GSD alone implies z10, where one GSD is 4 units.
        assert_eq!(placeholder_side(g, None, Crs::Epsg3857), g);
    }

    #[test]
    fn area_is_conserved_over_many_cells() {
        // 1,000 fields of 90,000 m² (300 m) spread over a 128 km strip:
        // total 9e7 m² ⇒ 90 thresholds; the carriers must number 90 ± one
        // per patch of carry-over (each patch keeps < 1 threshold unemitted).
        let feats: Vec<AssignFeature> = (0..1000)
            .map(|i| square(i, (i as f64) * 128.0, 0.0, 300.0))
            .collect();
        let min_levels = vec![1u8; 1000];
        let areas = vec![90_000.0f32; 1000];
        let out = tiny_polygon_carriers(
            &table(&feats),
            &min_levels,
            &areas,
            &level(),
            Crs::Epsg3857,
            MemoryProfile::Auto,
        );
        let cells = 4; // 128 km / 32 km patches
        let n = out[0].len();
        assert!((90 - cells..=90).contains(&n), "{n} carriers");
        assert!(out[0].windows(2).all(|w| w[0] < w[1]), "sorted");
    }
}
