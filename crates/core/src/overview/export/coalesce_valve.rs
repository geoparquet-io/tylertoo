//! The merge step of the tile size valve (#745): when a tile is over its size
//! limit, merge the densest lines and polygons into the feature kept just
//! before them instead of dropping them, so a polygon coverage keeps drawing
//! its whole area.
//!
//! This is tippecanoe's `--coalesce-densest-as-needed` (`tile.cpp`,
//! `write_tile` and `find_feature_to_accumulate_onto`):
//!
//! - Each feature has a **gap** ([`tile_gaps`]): the squared world distance
//!   from the feature before it in the tile, in input order. Small gaps mark
//!   dense areas.
//! - A feature whose gap is below the threshold `mingap` is merged into the
//!   most recent kept feature of the same geometry type. Its geometry is
//!   appended to that feature's; the kept feature's id and attributes win.
//! - If the tile is still too big, the threshold rises to a quantile of the
//!   tile's gaps ([`next_mingap`]) and the tile is tried again.
//!
//! Merged polygons need no union here: the MVT encoder already unions the
//! parts of a multipolygon that overlap or share an edge, in tile
//! coordinates (`mvt.rs`, `resolve_part_overlaps`), which is where tippecanoe
//! unions too.
//!
//! DIVERGENCE FROM TIPPECANOE:
//! - The gap is measured to the corners of the feature's bbox, not to every
//!   vertex. Squared distance is convex, so the bbox gap is never smaller
//!   than tippecanoe's and the bias is the same everywhere; it also lets the
//!   export scan, which reads only bboxes, compute it.
//! - The feature before is the previous member **of the same tile** in input
//!   order. Tippecanoe measures from the previous feature of the whole layer
//!   (`serial.cpp` keeps the gap with the feature), which a shard may not
//!   have read (#854). So a tile's gaps depend on its own members alone, not
//!   on row groups, partitions or shards.
//!   TODO(docs): record it in `context/ARCHITECTURE.md`.
//! - The threshold is one above the quantile gap ([`next_mingap`]), so the
//!   quantile gap itself merges. Tippecanoe uses the quantile itself; on a
//!   regular grid, where every gap is equal, that never merges anything,
//!   because the test is `gap < mingap`.

use geo::{BoundingRect, CoordsIter, Geometry};
use rayon::prelude::*;

use super::{ExportOptions, Member, SharedProps, TileBounds};
use crate::mvt::EncodedFeatureGeometry;

/// The gap of a member with no predecessor in its tile, or with no bbox.
/// Never below any threshold, so such a member is never merged.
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

    pub(super) fn of(geom: &Geometry<f64>) -> Self {
        geom.bounding_rect().map_or(Self::NONE, |r| {
            Self::of_box(&TileBounds::new(r.min().x, r.min().y, r.max().x, r.max().y))
        })
    }

    pub(super) fn of_box(b: &TileBounds) -> Self {
        Self([b.lng_min, b.lat_min, b.lng_max, b.lat_max].map(|v| (v / Self::STEP) as i32))
    }

    /// Every row's box, or [`Self::NONE`]s when the valve merges nothing.
    ///
    /// PERF (#817): in the pool, per row chunk; on the calling thread they
    /// held the collect stage to one core.
    pub(super) fn rows(opts: &ExportOptions, geoms: &[Geometry<f64>]) -> Vec<Self> {
        if !super::valve_merges(opts) {
            return vec![Self::NONE; geoms.len()];
        }
        super::collect_chunks(geoms.len())
            .flat_map_iter(|rows| {
                #[cfg(test)]
                crate::valve_counter::note(|c| c.gap_tasks += 1);
                geoms[rows].iter().map(Self::of)
            })
            .collect()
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

    fn bounds(self) -> Option<TileBounds> {
        let [x0, y0, x1, y1] = self.0.map(|v| f64::from(v) * Self::STEP);
        (self != Self::NONE).then(|| TileBounds::new(x0, y0, x1, y1))
    }
}

/// Each member's gap to the member before it, of any kind, in its layer.
/// `ordered` is one tile's members in `seq` (input) order.
pub(super) fn tile_gaps(ordered: &[&Member]) -> Vec<u64> {
    #[cfg(test)]
    crate::valve_counter::note(|c| c.gap_rows += ordered.len());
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
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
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

/// A tile feature after merging: a kept member and the members whose parts it
/// now carries besides its own.
pub(super) struct Merged<'a> {
    pub(super) target: &'a Member,
    ordered: &'a [&'a Member],
    /// How many members were merged into this one.
    pub(super) absorbed: usize,
    /// The members its geometry is made of, as indices into the `ordered` slice
    /// given to [`coalesce_members`]: the kept member, then each merged one
    /// in the order its parts are appended (#758).
    pub(super) members: Vec<usize>,
}

impl Merged<'_> {
    /// Encode its geometry for a tile. The parts are never concatenated: on
    /// a coarse tile of a coverage that held most of the tile's coordinates a
    /// second time.
    pub(super) fn encode(
        &self,
        tb: &TileBounds,
        extent: u32,
        diagnostics: &crate::diagnostics::Diagnostics,
    ) -> EncodedFeatureGeometry {
        if self.absorbed == 0 {
            return EncodedFeatureGeometry::encode(&self.target.geom, tb, extent, diagnostics);
        }
        let parts = self.members.iter().map(|&i| &self.ordered[i].geom);
        EncodedFeatureGeometry::encode_merged(parts, tb, extent, diagnostics)
    }

    /// Same count as the concatenated geometry, without deep copies just
    /// to decide whether encoding is large enough to parallelize.
    pub(super) fn coords_count(&self) -> usize {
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

/// Merge every line and polygon whose gap is below `mingap` into the last
/// kept member of the same kind and layer.
///
/// `ordered` must be in `seq` order (the input's spatial order), with its
/// [`tile_gaps`]; the result keeps that order. A member with nothing of its
/// kind and layer before it is kept. With `mingap == 0` nothing merges, and
/// `gaps` is not read.
pub(super) fn coalesce_members<'a>(
    ordered: &'a [&'a Member],
    gaps: &[u64],
    mingap: u64,
) -> Vec<Merged<'a>> {
    #[cfg(test)]
    crate::valve_counter::note(|c| c.coalesce_calls += 1);
    // (kept member, members merged into it), as indices into `ordered`
    let mut kept: Vec<(usize, Vec<usize>)> = Vec::with_capacity(ordered.len());
    // The index in `kept` of the last kept member per (layer, kind). Layers
    // are few, so a linear scan beats a map.
    let mut last: Vec<(u16, MergeKind, usize)> = Vec::new();
    for (i, &m) in ordered.iter().enumerate() {
        let kind = merge_kind(&m.geom);
        if let Some(kind) = kind {
            if mingap > 0 && gaps[i] < mingap {
                if let Some(&(_, _, t)) = last.iter().find(|(l, k, _)| *l == m.layer && *k == kind)
                {
                    kept[t].1.push(i);
                    continue;
                }
            }
        }
        kept.push((i, Vec::new()));
        if let Some(kind) = kind {
            let idx = kept.len() - 1;
            match last
                .iter_mut()
                .find(|(l, k, _)| *l == m.layer && *k == kind)
            {
                Some(slot) => slot.2 = idx,
                None => last.push((m.layer, kind, idx)),
            }
        }
    }
    kept.into_iter()
        .map(|(t, absorbed)| {
            let target = ordered[t];
            let n = absorbed.len();
            let mut members = Vec::with_capacity(n + 1);
            members.push(t);
            members.extend(absorbed);
            Merged {
                target,
                ordered,
                absorbed: n,
                members,
            }
        })
        .collect()
}

/// The gaps the threshold is chosen from: those of the members that can
/// merge (lines and polygons with a predecessor).
pub(super) fn mergeable_gaps(ordered: &[&Member], gaps: &[u64]) -> Vec<u64> {
    ordered
        .iter()
        .zip(gaps)
        .filter(|(m, &gap)| gap != GAP_NONE && merge_kind(&m.geom).is_some())
        .map(|(_, &gap)| gap)
        .collect()
}

/// The next merge threshold, tippecanoe's `choose_mingap`: keep about
/// `keep_fraction` of the features by choosing the gap at that quantile from
/// the top, forced above `current`. The threshold is that gap plus one, so
/// it merges every gap `<=` the quantile, ties included.
///
/// It used to snap up to the next power of two, which overshot the quantile
/// by up to 2×: on a tile whose gaps all sat within one octave, the first
/// step merged every polygon into one feature. Merging only what the
/// quantile asks for takes more encodes on a dense tile (up to 30 against
/// 13 on 4.58M Mato Grosso fields). A quarter-octave rung, tried to win
/// them back, took as many (25 against 27 at 2M): the shrinking
/// `keep_fraction`, not the rounding, sets how many steps a tile needs.
///
/// `None` when no gap lies above `current`: the threshold cannot rise, and
/// the tile has merged everything it can.
pub(super) fn next_mingap(gaps: &mut [u64], keep_fraction: f64, current: u64) -> Option<u64> {
    if gaps.is_empty() {
        return None;
    }
    gaps.sort_unstable();
    let f = keep_fraction.clamp(0.0, 1.0);
    let mut ix = ((gaps.len() - 1) as f64 * (1.0 - f)) as usize;
    // Every gap below `current` already merges; step to the first that
    // does not.
    while ix + 1 < gaps.len() && gaps[ix] < current {
        ix += 1;
    }
    if gaps[ix] < current {
        return None;
    }
    // `gaps` never holds GAP_NONE, so this stays a real threshold, and it
    // is above `current` because `gaps[ix] >= current`.
    Some(gaps[ix].saturating_add(1))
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

    fn member(seq: u64, geom: Geometry<f64>, gap: u64, layer: u16) -> (Member, u64) {
        let m = Member {
            key: 0,
            seq,
            rank: super::super::point_rank(seq),
            bbox: GapBox::of(&geom),
            geom,
            props: SharedProps::new(vec![(Arc::from("n"), crate::mvt::PropertyValue::UInt(seq))]),
            id: Some(seq * 10),
            layer,
        };
        (m, gap)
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

    fn polygon_count(g: &Geometry<f64>) -> usize {
        match g {
            Geometry::Polygon(_) => 1,
            Geometry::MultiPolygon(mp) => mp.0.len(),
            _ => 0,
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
            let (ms, gaps): (Vec<Member>, Vec<u64>) = (0..)
                .zip(geoms)
                .map(|(i, g)| member(i, g, if i == 0 { GAP_NONE } else { 1 }, 0))
                .unzip();
            let ordered: Vec<&Member> = ms.iter().collect();
            let merged = coalesce_members(&ordered, &gaps, 2);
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
        let (ms, gaps): (Vec<Member>, Vec<u64>) = [
            member(
                0,
                Geometry::Rect(geo::Rect::new((0., 0.), (1., 1.))),
                GAP_NONE,
                0,
            ),
            member(
                1,
                Geometry::Triangle(geo::Triangle::new(
                    coord! { x: 2., y: 0. },
                    coord! { x: 3., y: 0. },
                    coord! { x: 2., y: 1. },
                )),
                1,
                0,
            ),
            member(2, square(4.), 1, 0),
        ]
        .into_iter()
        .unzip();
        let ordered: Vec<_> = ms.iter().collect();
        let separate = coalesce_members(&ordered, &gaps, 0);
        assert_eq!(
            separate
                .iter()
                .map(Merged::coords_count)
                .collect::<Vec<_>>(),
            [4, 3, 5]
        );
        let merged = coalesce_members(&ordered, &gaps, 2);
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

        let (ms, gaps): (Vec<Member>, Vec<u64>) =
            [member(0, line(0.), GAP_NONE, 0), member(1, line(2.), 1, 0)]
                .into_iter()
                .unzip();
        let ordered: Vec<_> = ms.iter().collect();
        for (threshold, expected) in [(0, 2), (2, 4)] {
            let merged = coalesce_members(&ordered, &gaps, threshold);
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
                member(0, rect.into(), 0, layer).0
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
        let (mut a, _) = member(0, square(0.0), 0, 0);
        let (b, _) = member(1, square(8.0), 0, 0);
        a.bbox = GapBox::NONE;
        assert_eq!(tile_gaps(&[&b, &a, &b])[1], GAP_NONE);
        assert_eq!(tile_gaps(&[&b, &a, &b])[2], tile_gaps(&[&b, &b])[1]);
    }

    /// #817: the boxes are taken in the pool, one task a row chunk.
    #[test]
    fn row_boxes_run_as_collect_chunks_not_per_row_tasks() {
        let geoms: Vec<Geometry<f64>> = (0..1000).map(|i| square(f64::from(i) * 8.0)).collect();
        let opts = ExportOptions::default();
        let ((boxes, chunks), counts) = crate::valve_counter::measure(|| {
            let chunks = geoms
                .len()
                .div_ceil(super::super::collect_chunk_rows(geoms.len()));
            (GapBox::rows(&opts, &geoms), chunks)
        });
        assert_eq!(chunks, 2, "one chunk per thread of the 2-thread pool");
        assert_eq!(counts.gap_tasks, chunks);
        assert_eq!(boxes, geoms.iter().map(GapBox::of).collect::<Vec<_>>());
        let drop = ExportOptions {
            size_valve: super::super::SizeValve::Drop,
            ..opts
        };
        assert_eq!(GapBox::rows(&drop, &geoms), vec![GapBox::NONE; 1000]);
    }

    #[test]
    fn dense_polygons_merge_into_the_previous_kept_polygon() {
        let (ms, gaps): (Vec<Member>, Vec<u64>) = [
            member(0, square(0.0), GAP_NONE, 0),
            member(1, square(1.0), 5, 0),
            member(2, square(2.0), 50, 0),
            member(3, square(3.0), 5, 0),
        ]
        .into_iter()
        .unzip();
        let ordered: Vec<&Member> = ms.iter().collect();
        let out = coalesce_members(&ordered, &gaps, 10);
        let seqs: Vec<u64> = out.iter().map(|m| m.target.seq).collect();
        assert_eq!(
            seqs,
            [0, 2],
            "gaps below 10 merge into the kept polygon before them"
        );
        assert_eq!(out[0].absorbed, 1);
        assert_eq!(polygon_count(&concat_geometry(&out[0])), 2);
        assert_eq!(out[1].absorbed, 1);
        // The kept member's id and attributes win.
        assert_eq!(out[0].target.id, Some(0));
        assert_eq!(
            out[0].props().iter().next().unwrap().1.to_owned(),
            crate::mvt::PropertyValue::UInt(0)
        );
    }

    #[test]
    fn zero_threshold_merges_nothing() {
        let (ms, gaps): (Vec<Member>, Vec<u64>) = [
            member(0, square(0.0), GAP_NONE, 0),
            member(1, square(1.0), 0, 0),
        ]
        .into_iter()
        .unzip();
        let ordered: Vec<&Member> = ms.iter().collect();
        let out = coalesce_members(&ordered, &gaps, 0);
        assert_eq!(out.len(), 2);
        assert!(out.iter().all(|m| m.absorbed == 0));
    }

    #[test]
    fn points_and_collections_never_merge() {
        let (ms, gaps): (Vec<Member>, Vec<u64>) = [
            member(0, Geometry::Point(point!(x: 0.0, y: 0.0)), GAP_NONE, 0),
            member(1, Geometry::Point(point!(x: 0.1, y: 0.0)), 1, 0),
            member(
                2,
                Geometry::GeometryCollection(geo::GeometryCollection(vec![square(0.0)])),
                1,
                0,
            ),
        ]
        .into_iter()
        .unzip();
        let ordered: Vec<&Member> = ms.iter().collect();
        assert_eq!(coalesce_members(&ordered, &gaps, u64::MAX).len(), 3);
    }

    #[test]
    fn merges_stay_within_kind_and_layer() {
        let (ms, gaps): (Vec<Member>, Vec<u64>) = [
            member(0, square(0.0), GAP_NONE, 0),
            member(1, line(1.0), GAP_NONE, 0),
            member(2, square(2.0), 1, 1), // layer 1 has no polygon yet: kept
            member(3, square(3.0), 1, 0), // into seq 0, not the layer-1 polygon
            member(4, line(4.0), 1, 0),   // into the line, not a polygon
        ]
        .into_iter()
        .unzip();
        let ordered: Vec<&Member> = ms.iter().collect();
        let out = coalesce_members(&ordered, &gaps, 10);
        let seqs: Vec<(u64, usize)> = out.iter().map(|m| (m.target.seq, m.absorbed)).collect();
        assert_eq!(seqs, [(0, 1), (1, 1), (2, 0)]);
        assert!(
            matches!(concat_geometry(&out[1]), Geometry::MultiLineString(ml) if ml.0.len() == 2)
        );
        // Each feature names its members by their index in `ordered`, kept
        // member first, in the order their parts are appended (#758).
        let members: Vec<&[usize]> = out.iter().map(|m| m.members.as_slice()).collect();
        assert_eq!(members, [&[0, 3][..], &[1, 4], &[2]]);
    }

    #[test]
    fn coalesce_is_deterministic() {
        let (ms, gaps): (Vec<Member>, Vec<u64>) = (0..200)
            .map(|i| member(i, square(i as f64), (i * 7919) % 97, (i % 3) as u16))
            .unzip();
        let ordered: Vec<&Member> = ms.iter().collect();
        let a: Vec<(u64, usize)> = coalesce_members(&ordered, &gaps, 40)
            .iter()
            .map(|m| (m.target.seq, m.absorbed))
            .collect();
        let b: Vec<(u64, usize)> = coalesce_members(&ordered, &gaps, 40)
            .iter()
            .map(|m| (m.target.seq, m.absorbed))
            .collect();
        assert_eq!(a, b);
    }

    /// Gaps all within one octave, as for a near-regular grid of similar
    /// parcels, on a tile just over its limit: the threshold merges about
    /// the 20% the quantile asks for, not the whole tile (the power-of-two
    /// snap merged 1000 of 1000 here).
    #[test]
    fn the_threshold_does_not_overshoot_the_quantile() {
        for (lo, hi) in [(130u64, 250u64), (100, 199), (2000, 3900)] {
            let mut gaps: Vec<u64> = (0..1000).map(|i| lo + (hi - lo) * i / 999).collect();
            let m = next_mingap(&mut gaps, 0.8, 0).unwrap();
            let merged = gaps.iter().filter(|&&g| g < m).count();
            assert!(
                (195..=210).contains(&merged),
                "{lo}..{hi}: {merged} of 1000"
            );
        }
        // The largest real gap still yields a threshold that merges it.
        let mut top = [GAP_NONE - 1];
        assert_eq!(next_mingap(&mut top, 0.5, 0), Some(GAP_NONE));
    }

    #[test]
    fn tied_gaps_still_merge() {
        // A regular grid: every gap equal. The quantile is that gap, and the
        // threshold must sit above it or `gap < mingap` never fires.
        let mut gaps = vec![100u64; 50];
        let m = next_mingap(&mut gaps, 0.5, 0).expect("threshold must rise");
        assert!(m > 100);
        let ms: Vec<Member> = (0..50)
            .map(|i| member(i, square(i as f64), 100, 0).0)
            .collect();
        let ordered: Vec<&Member> = ms.iter().collect();
        assert!(coalesce_members(&ordered, &gaps, m).len() < 50);
    }

    #[test]
    fn next_mingap_rises_and_stops() {
        let mut gaps: Vec<u64> = (1..=100).collect();
        let m1 = next_mingap(&mut gaps, 0.8, 0).unwrap();
        let m2 = next_mingap(&mut gaps, 0.5, m1).unwrap();
        assert!(m2 > m1);
        // Everything already merges: nothing left to raise to.
        assert_eq!(next_mingap(&mut gaps, 0.5, 1 << 20), None);
        assert_eq!(next_mingap(&mut [], 0.5, 0), None);
    }

    #[test]
    fn mergeable_gaps_skip_points_and_gap_none() {
        let (ms, gaps): (Vec<Member>, Vec<u64>) = [
            member(0, square(0.0), GAP_NONE, 0),
            member(1, square(1.0), 3, 0),
            member(2, Geometry::Point(point!(x: 0.0, y: 0.0)), 4, 0),
        ]
        .into_iter()
        .unzip();
        let ordered: Vec<&Member> = ms.iter().collect();
        assert_eq!(mergeable_gaps(&ordered, &gaps), [3]);
    }
}
