//! `--mask` (#826): keep only the features that intersect a polygon.
//!
//! The mask's bbox joins `--bbox` in the footer-statistics pruning
//! (`mask_query`); `MaskIndex` then tests each surviving feature
//! exactly. The index answers in about O(feature vertices × log mask
//! vertices): an R-tree over the mask's edges finds boundary contacts, and
//! an interval tree answers point-in-mask.

use std::f64::consts::PI;
use std::path::{Path, PathBuf};

use geo::algorithm::indexed::IntervalTreeMultiPolygon;
use geo::{
    BoundingRect, Contains, Coord, Distance, Euclidean, Geometry, HasDimensions, Intersects, Line,
    LineString, MultiPolygon, Point, Polygon, Translate,
};
use rstar::primitives::{GeomWithData, Rectangle};
use rstar::{RTree, AABB};

use super::config::ConfigError;
use super::convert::{BboxQuery, ConvertError, WORLD_WIDTH_M, WRAP_SLACK_M};
use super::level::Crs;
use crate::diagnostics::{Diagnostic, Diagnostics};
use crate::tile::WEBMERC_HALF_M;

/// Polygons or multipolygons used by
/// [`ConvertOptions::mask`](super::convert::ConvertOptions::mask) to keep
/// intersecting features, including those that only touch the mask.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(untagged)]
#[non_exhaustive]
pub enum MaskSource {
    /// Read a GeoJSON (`.geojson` or `.json`, lon/lat per RFC 7946) or
    /// GeoParquet file.
    /// A GeoParquet mask uses its declared CRS and the same reprojection
    /// rules as input. The mask's edges are straight in lon/lat, or in Web
    /// Mercator for an EPSG:3857 mask; one in another CRS is reprojected to
    /// lon/lat vertex by vertex.
    Path(PathBuf),
    /// Read WKB polygons or multipolygons.
    /// WKB/shapely masks have no CRS: use EPSG:3857 for EPSG:3857 input,
    /// otherwise lon/lat EPSG:4326, including for reprojected input.
    /// Python uses this for shapely geometries (any object with `.wkb`).
    Wkb(Vec<u8>),
}

impl From<PathBuf> for MaskSource {
    fn from(path: PathBuf) -> Self {
        Self::Path(path)
    }
}

/// Clap's parser for `--mask PATH`.
#[cfg(feature = "cli")]
#[expect(clippy::unnecessary_wraps, reason = "clap's value_parser signature")]
pub(crate) fn parse_mask(s: &str) -> Result<MaskSource, std::convert::Infallible> {
    Ok(MaskSource::Path(s.into()))
}

fn invalid(message: String) -> ConfigError {
    ConfigError::InvalidSpec {
        option: "--mask",
        message: format!("--mask: {message}"),
    }
}

/// A loaded mask: its polygons and the CRS its source declares (`None` for
/// WKB, which carries no CRS and is taken to be in the input's).
#[derive(Debug, Clone)]
pub(crate) struct LoadedMask {
    polygons: MultiPolygon<f64>,
    crs: Option<Crs>,
    /// A GeoParquet mask declared no CRS and WGS84 was assumed (#451).
    crs_assumed: bool,
}

/// Read and check a mask: readable, polygonal, not empty.
///
/// # Errors
/// A `--mask` [`ConfigError`] naming what is wrong.
pub(crate) fn load(source: &MaskSource) -> Result<LoadedMask, ConfigError> {
    // Validation runs once per option check, several times a run: parse a
    // mask once and hand out copies while its bytes are unchanged.
    // shortcut: holds the last mask until the process exits (one mask, a
    // few MB); scope it to a run if long-lived callers load huge masks.
    type Key = (MaskSource, Option<u64>);
    static LAST: std::sync::Mutex<Option<(Key, LoadedMask)>> = std::sync::Mutex::new(None);
    let key = (source.clone(), content_hash(source));
    let cacheable = key.1.is_some() || matches!(source, MaskSource::Wkb(_));
    if cacheable {
        if let Some((k, mask)) = &*LAST
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
        {
            if *k == key {
                return Ok(mask.clone());
            }
        }
    }
    let mask = read(source)?;
    if cacheable {
        *LAST
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some((key, mask.clone()));
    }
    Ok(mask)
}

fn read(source: &MaskSource) -> Result<LoadedMask, ConfigError> {
    let (geoms, crs, crs_assumed) = match source {
        MaskSource::Wkb(bytes) => (
            vec![crate::wkb::wkb_to_geometry(bytes)
                .map_err(|e| invalid(format!("invalid WKB: {e}")))?],
            None,
            false,
        ),
        // One regular file: a directory or glob would hide edits from the
        // load cache and the plan fingerprint.
        MaskSource::Path(path) if !path.is_file() => {
            return Err(invalid(format!(
                "cannot read {}: not a file",
                crate::input::redact_path(path)
            )))
        }
        MaskSource::Path(path) if is_geojson(path) => {
            (read_geojson(path)?, Some(Crs::Epsg4326), false)
        }
        MaskSource::Path(path) => read_geoparquet(path)?,
    };
    let mut polygons = Vec::new();
    for g in geoms {
        collect_polygons(g, &mut polygons)?;
    }
    let polygons = MultiPolygon::new(polygons);
    if polygons.is_empty() {
        return Err(invalid("the mask holds no polygon area".into()));
    }
    {
        use geo::CoordsIter;
        if polygons
            .coords_iter()
            .any(|c| !c.x.is_finite() || !c.y.is_finite())
        {
            return Err(invalid("the mask has a non-finite coordinate".into()));
        }
    }
    Ok(LoadedMask {
        polygons,
        crs,
        crs_assumed,
    })
}

/// The xxh3 of a mask file's bytes: the load cache's key and the convert
/// plan's fingerprint, so both see the same mask. `None` for WKB or an
/// unreadable file.
pub(crate) fn content_hash(source: &MaskSource) -> Option<u64> {
    match source {
        // Checked first: opening a pipe or a directory must not block or
        // fail before `read` names the problem.
        MaskSource::Path(p) if !p.is_file() => None,
        MaskSource::Path(p) => std::fs::File::open(p)
            .and_then(super::plan_state::hash_payload)
            .ok(),
        MaskSource::Wkb(b) => Some(xxhash_rust::xxh3::xxh3_64(b)),
    }
}

fn is_geojson(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("geojson") || e.eq_ignore_ascii_case("json"))
}

fn read_geojson(path: &Path) -> Result<Vec<Geometry<f64>>, ConfigError> {
    let text = std::fs::read_to_string(path).map_err(|e| {
        invalid(format!(
            "cannot read {}: {e}",
            crate::input::redact_path(path)
        ))
    })?;
    use geozero::ToGeo;
    match geozero::geojson::GeoJson(&text).to_geo() {
        Ok(Geometry::GeometryCollection(gc)) => Ok(gc.0),
        Ok(g) => Ok(vec![g]),
        Err(e) => Err(invalid(format!(
            "{}: no GeoJSON polygon: {e}",
            crate::input::redact_path(path)
        ))),
    }
}

/// Geometries, their CRS, and whether that CRS was assumed (#451).
type ReadMask = (Vec<Geometry<f64>>, Option<Crs>, bool);

fn read_geoparquet(path: &Path) -> Result<ReadMask, ConfigError> {
    use crate::input_set::{ConvertSource, ReadPlan};
    let fail = |e: &dyn std::fmt::Display| {
        invalid(format!(
            "cannot read {}: {e}",
            crate::input::redact_path(path)
        ))
    };
    let source = ConvertSource::resolve_path(path).map_err(|e| fail(&e))?;
    let descriptor = source.resolved_schema().map_err(|e| fail(&e))?;
    let schema = source.schema().map_err(|e| fail(&e))?;
    let geom_idx = descriptor
        .geometry_name()
        .and_then(|n| schema.index_of(n).ok())
        .ok_or_else(|| {
            invalid(format!(
                "{} has no geometry column",
                crate::input::redact_path(path)
            ))
        })?;
    let (crs, crs_assumed) = super::convert::crs_from_resolved(
        descriptor,
        &source.display_name(),
        &Diagnostics::silent(),
    )
    .map_err(|e| fail(&e))?;
    let field = schema.field(geom_idx).clone();
    let diagnostics = Diagnostics::silent();
    let mut geoms = Vec::new();
    let stream = source
        .open_stream(&ReadPlan {
            batch_size: 8192,
            projection: Some(&[geom_idx]),
            row_groups: None,
        })
        .map_err(|e| fail(&e))?;
    for batch in stream {
        let batch = batch.map_err(|e| fail(&e))?;
        let arr = geoarrow_array::array::from_arrow_array(batch.column(0).as_ref(), &field)
            .map_err(|e| fail(&e))?;
        let mut out = Vec::new();
        crate::batch_processor::extract_geometries_opt_from_array(
            arr.as_ref(),
            &mut out,
            &diagnostics,
        )
        .map_err(|e| fail(&e))?;
        // The reader turns a non-finite geometry into an empty one; a mask
        // must not shrink silently, so an empty row is refused.
        for g in out.into_iter().flatten() {
            if g.is_empty() {
                return Err(invalid(format!(
                    "{} has an empty or non-finite geometry",
                    crate::input::redact_path(path)
                )));
            }
            geoms.push(g);
        }
    }
    Ok((geoms, Some(crs), crs_assumed))
}

fn not_polygonal(kind: &str) -> ConfigError {
    invalid(format!(
        "the mask must be polygons or multipolygons, found a {kind}"
    ))
}

fn collect_polygons(g: Geometry<f64>, out: &mut Vec<Polygon<f64>>) -> Result<(), ConfigError> {
    match g {
        Geometry::Polygon(p) => out.push(p),
        Geometry::MultiPolygon(mp) => out.extend(mp.0),
        Geometry::Rect(r) => out.push(r.to_polygon()),
        Geometry::Triangle(t) => out.push(t.to_polygon()),
        Geometry::GeometryCollection(gc) => {
            for g in gc.0 {
                collect_polygons(g, out)?;
            }
        }
        Geometry::Point(_) | Geometry::MultiPoint(_) => return Err(not_polygonal("point")),
        Geometry::Line(_) | Geometry::LineString(_) | Geometry::MultiLineString(_) => {
            return Err(not_polygonal("line"))
        }
    }
    Ok(())
}

impl LoadedMask {
    /// The mask in Web Mercator meters, as the features it tests are, its
    /// edges straight in the CRS it was read in. One without a CRS is in `input`'s.
    pub(crate) fn into_mercator(self, input: Crs) -> MultiPolygon<f64> {
        if self.crs.unwrap_or(input) == Crs::Epsg3857 {
            return self.polygons;
        }
        let project = |p: &Polygon<f64>| {
            let holes = p.interiors().iter().map(project_ring).collect();
            Polygon::new(project_ring(p.exterior()), holes)
        };
        self.polygons.iter().map(project).collect()
    }
}

/// How far a mask's edge may lie from the lon/lat line it stands for, in Web
/// Mercator meters: about a cell of the coarsest grid.
const MAX_BEND_M: f64 = 0.1;

/// An edge becomes at most `2^MAX_HALVINGS` pieces. Every edge up to 100
/// degrees tall meets [`MAX_BEND_M`] within the world by then.
const MAX_HALVINGS: u32 = 16;

/// `ring`, in lon/lat, in Web Mercator meters. Its edges are straight in
/// lon/lat (RFC 7946), so a slanted one is split until its pieces, straight in
/// Web Mercator, are within [`MAX_BEND_M`] of it.
fn project_ring(ring: &LineString<f64>) -> LineString<f64> {
    let project = |c: Coord<f64>| Coord::from(Crs::Epsg4326.to_mercator(c.x, c.y));
    let mut out = Vec::with_capacity(ring.0.len());
    out.extend(ring.0.first().map(|&c| project(c)));
    for edge in ring.lines() {
        split_edge(edge, MAX_HALVINGS, &mut |c| out.push(project(c)));
    }
    LineString(out)
}

/// Give `vertex` the end of each piece of `edge`. A midpoint does not depend
/// on the edge's direction, so two polygons still share their common edge.
fn split_edge(edge: Line<f64>, halvings: u32, vertex: &mut impl FnMut(Coord<f64>)) {
    if halvings == 0 || bend_m(edge) <= MAX_BEND_M {
        return vertex(edge.end);
    }
    let middle = (edge.start + edge.end) / 2.0;
    split_edge(Line::new(edge.start, middle), halvings - 1, vertex);
    split_edge(Line::new(middle, edge.end), halvings - 1, vertex);
}

/// The most that a lon/lat line may lie from its chord in Web Mercator, in
/// meters. Mercator `y` is off the chord by at most `h^2 / 8` times its second
/// derivative, `R sec(lat) tan(lat)`, over `h` radians of latitude.
fn bend_m(edge: Line<f64>) -> f64 {
    let (dx, h) = (edge.dx(), edge.dy().to_radians());
    if dx == 0.0 || h == 0.0 {
        return 0.0;
    }
    let lat = edge.start.y.abs().max(edge.end.y.abs());
    let lat = lat.min(crate::world::MAX_LAT).to_radians();
    let off_y = WEBMERC_HALF_M / PI * libm::tan(lat) / libm::cos(lat) * h * h / 8.0;
    let [a, b] = [edge.start, edge.end].map(|c| Crs::Epsg4326.to_mercator(c.x, c.y));
    off_y * ((b.0 - a.0) / libm::hypot(b.0 - a.0, b.1 - a.1)).abs()
}

/// Load `source` for an input in `crs`, project it
/// ([`LoadedMask::into_mercator`]) and name the mask in `diagnostics` when its
/// CRS is an assumption (#451).
///
/// # Errors
/// As [`load`].
pub(crate) fn load_projected(
    source: &MaskSource,
    crs: Crs,
    diagnostics: &Diagnostics,
) -> Result<MultiPolygon<f64>, ConvertError> {
    let mask = load(source)?;
    if let (true, MaskSource::Path(path)) = (mask.crs_assumed, source) {
        diagnostics.once(Diagnostic::CrsAssumed {
            count: 1,
            input: format!("--mask {}", crate::input::redact_path(path)),
            root: crate::input::redact_path(path),
        });
    }
    Ok(mask.into_mercator(crs))
}

/// Fuzz hook: `bytes` as a `--mask` GeoJSON file, read and projected. Returns
/// the mask's polygons.
///
/// # Errors
/// As [`load`].
#[cfg(feature = "fuzzing")]
pub fn fuzz_mask_geojson(bytes: &[u8]) -> Result<usize, ConfigError> {
    use geo::CoordsIter;
    let dir = tempfile::tempdir().map_err(|e| invalid(e.to_string()))?;
    let path = dir.path().join("mask.geojson");
    std::fs::write(&path, bytes).map_err(|e| invalid(e.to_string()))?;
    let mask = read(&MaskSource::Path(path))?;
    let polygons = mask.polygons.0.len();
    // One steep edge projects to 65,536 vertices.
    if mask.polygons.coords_count() <= 100 {
        mask.into_mercator(Crs::Epsg4326);
    }
    Ok(polygons)
}

/// The mask's bbox as a query, with its copies one world
/// width west and east (#643). It prunes row groups alongside `--bbox`'s
/// own query; the two are tested apart, so each keeps its wrapped copies.
pub(crate) fn mask_query(mask: Option<&MultiPolygon<f64>>) -> Option<BboxQuery> {
    let r = mask?.bounding_rect()?;
    Some(BboxQuery::in_mercator(rect_box(r)))
}

fn rect_box(r: geo::Rect<f64>) -> [f64; 4] {
    [r.min().x, r.min().y, r.max().x, r.max().y]
}

/// A mask indexed for exact per-feature intersects tests. `Send + Sync`,
/// so pass 1's chunk tasks share one.
pub(crate) struct MaskIndex {
    area: IntervalTreeMultiPolygon<f64>,
    edges: RTree<Line<f64>>,
    /// Each mask polygon's bbox, carrying one exterior vertex: a feature
    /// whose boundary no mask edge meets intersects that polygon only by
    /// holding it, so holding this vertex.
    parts: RTree<GeomWithData<Rectangle<[f64; 2]>, Coord<f64>>>,
    /// The mask bbox, and its copies one world width west and east (#643).
    query: BboxQuery,
}

impl MaskIndex {
    pub(crate) fn new(mask: &MultiPolygon<f64>) -> Self {
        use geo::{orient::Direction, LinesIter, Orient};
        // The interval tree counts winding numbers: holes must wind against
        // their exterior.
        let mask = &mask.orient(Direction::Default);
        let parts = mask
            .0
            .iter()
            .filter_map(|p| {
                let r = p.bounding_rect()?;
                Some(GeomWithData::new(
                    Rectangle::from_corners(r.min().into(), r.max().into()),
                    p.exterior().0[0],
                ))
            })
            .collect();
        Self {
            area: IntervalTreeMultiPolygon::new(mask),
            edges: RTree::bulk_load(mask.lines_iter().collect()),
            parts: RTree::bulk_load(parts),
            query: mask_query(Some(mask)).expect("a mask has a bbox"),
        }
    }

    /// Whether a feature with bbox `fbbox` can reach the mask at all.
    pub(crate) fn may_hit(&self, fbbox: &[f64; 4]) -> bool {
        self.query.intersects(fbbox)
    }

    /// The row check conversion and the zoom estimate share: `g`, which is in
    /// `crs`, projected (its bbox then is `fbbox`) when it meets the mask,
    /// else `None`.
    pub(crate) fn keep<G: geo_traits::to_geo::ToGeoGeometry<f64>>(
        &self,
        g: &G,
        crs: Crs,
        fbbox: &[f64; 4],
    ) -> Option<Geometry<f64>> {
        self.may_hit(fbbox)
            .then(|| g.try_to_geometry())
            .flatten()
            .map(|geom| crs.geometry_to_mercator(geom))
            .filter(|geom| self.intersects(geom, fbbox))
    }

    /// Whether `g` (bbox `fbbox`) intersects the mask, or would one world
    /// width away, as `--bbox` matches (#643).
    pub(crate) fn intersects(&self, g: &Geometry<f64>, fbbox: &[f64; 4]) -> bool {
        let shifts = [0.0, WORLD_WIDTH_M, -WORLD_WIDTH_M];
        self.query.boxes().iter().zip(shifts).any(|(b, dx)| {
            super::convert::bboxes_intersect(fbbox, b) && self.intersects_at(g, fbbox, dx)
        })
    }

    /// Whether `g` (bbox `fbbox`), moved east by `dx`, intersects the mask. A
    /// move rounds, so a moved one also does within [`WRAP_SLACK_M`].
    fn intersects_at(&self, g: &Geometry<f64>, fbbox: &[f64; 4], dx: f64) -> bool {
        let slack = if dx == 0.0 { 0.0 } else { WRAP_SLACK_M };
        // No mask edge reaches the feature's bbox: the box lies
        // wholly inside or outside the mask, so one vertex decides.
        let env = AABB::from_corners(
            Point::new(fbbox[0] + dx - slack, fbbox[1] - slack),
            Point::new(fbbox[2] + dx + slack, fbbox[3] + slack),
        );
        let near: Vec<&Line<f64>> = self
            .edges
            .locate_in_envelope_intersecting(&env)
            .take(NEAR_EDGES_MAX + 1)
            .collect();
        if near.is_empty() {
            use geo::CoordsIter;
            return g.coords_iter().next().is_some_and(|c| {
                self.area.contains(&Coord {
                    x: c.x + dx,
                    y: c.y,
                })
            });
        }
        let hit = Hit {
            mask: self,
            near: (near.len() <= NEAR_EDGES_MAX).then_some(near.as_slice()),
            slack,
        };
        if dx == 0.0 {
            hit.hits(g)
        } else {
            hit.hits(&g.translate(dx, 0.0))
        }
    }
}

/// Above this many mask edges near a feature, its segments query the R-tree
/// one at a time instead of scanning the near edges.
const NEAR_EDGES_MAX: usize = 64;

/// One feature's exact test: the mask, plus the mask edges near the feature
/// when there are few.
struct Hit<'a> {
    mask: &'a MaskIndex,
    near: Option<&'a [&'a Line<f64>]>,
    /// How near a mask edge counts as meeting it.
    slack: f64,
}

impl Hit<'_> {
    fn hits(&self, g: &Geometry<f64>) -> bool {
        match g {
            Geometry::Point(p) => self.hits_point(p.0),
            Geometry::MultiPoint(mp) => mp.iter().any(|p| self.hits_point(p.0)),
            Geometry::Line(l) => self.hits_line(&LineString::from(vec![l.start, l.end])),
            Geometry::LineString(ls) => self.hits_line(ls),
            Geometry::MultiLineString(mls) => mls.iter().any(|ls| self.hits_line(ls)),
            Geometry::Polygon(p) => self.hits_polygon(p),
            Geometry::MultiPolygon(mp) => mp.iter().any(|p| self.hits_polygon(p)),
            Geometry::Rect(r) => self.hits_polygon(&r.to_polygon()),
            Geometry::Triangle(t) => self.hits_polygon(&t.to_polygon()),
            Geometry::GeometryCollection(gc) => gc.iter().any(|g| self.hits(g)),
        }
    }

    /// Whether segment `a`–`b` meets a mask edge.
    fn meets_edge(&self, a: Coord<f64>, b: Coord<f64>) -> bool {
        let seg = Line::new(a, b);
        let slack = self.slack;
        let (lo, hi) = (
            Point::new(a.x.min(b.x) - slack, a.y.min(b.y) - slack),
            Point::new(a.x.max(b.x) + slack, a.y.max(b.y) + slack),
        );
        let meets = |e: &Line<f64>| {
            e.intersects(&seg) || slack > 0.0 && Euclidean.distance(e, &seg) <= slack
        };
        match self.near {
            Some(near) => near.iter().any(|e| {
                e.start.x.min(e.end.x) <= hi.x()
                    && e.start.x.max(e.end.x) >= lo.x()
                    && e.start.y.min(e.end.y) <= hi.y()
                    && e.start.y.max(e.end.y) >= lo.y()
                    && meets(e)
            }),
            None => self
                .mask
                .edges
                .locate_in_envelope_intersecting(&AABB::from_corners(lo, hi))
                .any(meets),
        }
    }

    fn hits_point(&self, c: Coord<f64>) -> bool {
        self.mask.area.contains(&c) || self.meets_edge(c, c)
    }

    /// A vertex inside the mask decides at once; otherwise the line hits
    /// only by meeting a mask edge.
    fn hits_line(&self, ls: &LineString<f64>) -> bool {
        if let [c] = ls.0.as_slice() {
            // No segments: a single coordinate tests as a point.
            return self.hits_point(*c);
        }
        ls.0.first().is_some_and(|c| self.mask.area.contains(c))
            || ls.lines().any(|l| self.meets_edge(l.start, l.end))
    }

    /// As [`Self::hits_line`] for the rings, plus a mask polygon wholly
    /// inside the feature.
    fn hits_polygon(&self, p: &Polygon<f64>) -> bool {
        if p.is_empty() {
            return false;
        }
        if self.mask.area.contains(&p.exterior().0[0])
            || std::iter::once(p.exterior())
                .chain(p.interiors())
                .any(|r| r.lines().any(|l| self.meets_edge(l.start, l.end)))
        {
            return true;
        }
        let Some(r) = p.bounding_rect() else {
            return false;
        };
        let env = AABB::from_corners([r.min().x, r.min().y], [r.max().x, r.max().y]);
        self.mask
            .parts
            .locate_in_envelope_intersecting(&env)
            .any(|part| p.intersects(&part.data))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use geo::{line_string, point, polygon, wkt};

    /// An L-shaped (concave) mask with a hole: the notch at x,y in 2..4 is
    /// outside, as is the hole (0.5..1.5)².
    fn l_mask() -> MaskIndex {
        let mask = MultiPolygon::new(vec![polygon!(
            exterior: [
                (x: 0.0, y: 0.0), (x: 4.0, y: 0.0), (x: 4.0, y: 2.0),
                (x: 2.0, y: 2.0), (x: 2.0, y: 4.0), (x: 0.0, y: 4.0),
            ],
            interiors: [[
                (x: 0.5, y: 0.5), (x: 1.5, y: 0.5), (x: 1.5, y: 1.5), (x: 0.5, y: 1.5),
            ]],
        )]);
        MaskIndex::new(&mask)
    }

    fn hit(m: &MaskIndex, g: Geometry<f64>) -> bool {
        let r = g.bounding_rect().unwrap();
        m.intersects(&g, &rect_box(r))
    }

    #[test]
    fn exact_intersects_on_a_concave_mask_with_a_hole() {
        let m = l_mask();
        // Points: inside, in the notch, in the hole, on the boundary.
        assert!(hit(&m, point!(x: 3.0, y: 1.0).into()));
        assert!(!hit(&m, point!(x: 3.0, y: 3.0).into()));
        assert!(!hit(&m, point!(x: 1.0, y: 1.0).into()));
        assert!(hit(&m, point!(x: 2.0, y: 3.0).into()));
        assert!(hit(&m, point!(x: 0.5, y: 1.0).into()));
        // Lines: in the notch, crossing into the mask, inside.
        assert!(!hit(
            &m,
            line_string![(x: 2.5, y: 2.5), (x: 3.5, y: 3.5)].into()
        ));
        assert!(hit(
            &m,
            line_string![(x: 3.0, y: 3.0), (x: 3.0, y: 1.0)].into()
        ));
        assert!(hit(
            &m,
            line_string![(x: 3.0, y: 0.5), (x: 3.5, y: 1.5)].into()
        ));
        // A one-coordinate line on the boundary tests as a point.
        assert!(hit(&m, LineString::from(vec![(2.0, 3.0)]).into()));
        assert!(!hit(&m, LineString::from(vec![(3.0, 3.0)]).into()));
        // Polygons: in the notch, in the hole, holding the whole mask,
        // holding the mask in its own hole.
        assert!(!hit(
            &m,
            wkt!(POLYGON((2.5 2.5,3.5 2.5,3.5 3.5,2.5 2.5))).into()
        ));
        assert!(!hit(
            &m,
            wkt!(POLYGON((0.7 0.7,1.3 0.7,1.3 1.3,0.7 0.7))).into()
        ));
        assert!(hit(
            &m,
            wkt!(POLYGON((-1.0 -1.0,5.0 -1.0,5.0 5.0,-1.0 5.0,-1.0 -1.0))).into()
        ));
        assert!(!hit(
            &m,
            wkt!(POLYGON((-2.0 -2.0,6.0 -2.0,6.0 6.0,-2.0 6.0,-2.0 -2.0),(-1.0 -1.0,5.0 -1.0,5.0 5.0,-1.0 5.0,-1.0 -1.0))).into()
        ));
    }

    /// More near edges than `NEAR_EDGES_MAX`: segments query the R-tree.
    #[test]
    fn a_feature_near_many_mask_edges_uses_the_tree() {
        let ring: Vec<Coord<f64>> = (0..=400)
            .map(|i| {
                let t = f64::from(i) * std::f64::consts::TAU / 400.0;
                Coord {
                    x: t.cos(),
                    y: t.sin(),
                }
            })
            .collect();
        let m = MaskIndex::new(&MultiPolygon::new(vec![Polygon::new(
            LineString::new(ring),
            vec![],
        )]));
        assert!(hit(
            &m,
            line_string![(x: -2.0, y: 0.0), (x: 2.0, y: 0.5)].into()
        ));
        assert!(!hit(
            &m,
            wkt!(POLYGON((
                -2.0 - 2.0,
                2.0 - 2.0,
                2.0 - 1.5,
                -2.0 - 1.5,
                -2.0 - 2.0
            )))
            .into()
        ));
        // A ring around the circle: no edge contact, the mask inside it.
        assert!(hit(
            &m,
            wkt!(POLYGON((-2.0 -2.0,2.0 -2.0,2.0 2.0,-2.0 2.0,-2.0 -2.0))).into()
        ));
        // The circle in the feature's hole: no hit.
        assert!(!hit(
            &m,
            wkt!(POLYGON((-3.0 -3.0,3.0 -3.0,3.0 3.0,-3.0 3.0,-3.0 -3.0),(-2.0 -2.0,2.0 -2.0,2.0 2.0,-2.0 2.0,-2.0 -2.0))).into()
        ));
    }

    #[test]
    fn a_feature_one_world_away_matches_as_bbox_does() {
        let m = l_mask();
        let x = 3.0 + WORLD_WIDTH_M;
        assert!(hit(&m, point!(x: x, y: 1.0).into()));
        assert!(!hit(&m, point!(x: x, y: 3.0).into()));
    }

    /// A point on the edge of a mask's wrapped copy, which the shift by a
    /// world in metres rounds, still touches it.
    #[test]
    fn a_wrapped_mask_keeps_the_points_on_its_edges() {
        for lng in 181..=360 {
            let (east, _) = crate::world::lnglat_to_metres(f64::from(lng), 0.0);
            let (west, _) = crate::world::lnglat_to_metres(f64::from(lng - 360), 0.0);
            let on = |x: f64| -> Geometry<f64> { point!(x: x, y: 0.0).into() };
            for (at, x) in [(west, east), (east, west)] {
                let ring = |x0: f64, x1: f64| {
                    MaskIndex::new(&MultiPolygon::new(vec![geo::Rect::new(
                        (x0, -1e5),
                        (x1, 1e5),
                    )
                    .to_polygon()]))
                };
                assert!(hit(&ring(at, at + 1e5), on(x)), "west edge at {lng}");
                assert!(hit(&ring(at - 1e5, at), on(x)), "east edge at {lng}");
                assert!(!hit(&ring(at + 1e-3, at + 1e5), on(x)), "1 mm off {lng}");
                // The tip of a diamond has no edge to its left or right.
                for tip in [-1e5, 1e5] {
                    let ring = vec![(at, 0.0), (at - 1e5, tip), (at, 2.0 * tip), (at + 1e5, tip)];
                    let diamond = Polygon::new(LineString::from(ring), vec![]);
                    let index = MaskIndex::new(&MultiPolygon::new(vec![diamond]));
                    assert!(hit(&index, on(x)), "tip at {lng}");
                }
            }
        }
    }

    fn lnglat_mask(polygons: Vec<Polygon<f64>>) -> LoadedMask {
        LoadedMask {
            polygons: MultiPolygon::new(polygons),
            crs: Some(Crs::Epsg4326),
            crs_assumed: false,
        }
    }

    /// Only a slanted lon/lat edge bends in Web Mercator, so only one is
    /// split, and never without end.
    #[test]
    fn only_slanted_lnglat_edges_are_split() {
        let count = |p: Polygon<f64>, crs: Crs| {
            let mut mask = lnglat_mask(vec![p]);
            mask.crs = Some(crs);
            geo::CoordsIter::coords_count(&mask.into_mercator(Crs::Epsg4326))
        };
        let world = geo::Rect::new((-180.0, -90.0), (180.0, 90.0)).to_polygon();
        assert_eq!(count(world, Crs::Epsg4326), 5);
        let slanted = || wkt!(POLYGON((-180.0 -90.0,180.0 -90.0,180.0 90.0,-180.0 -90.0)));
        assert_eq!(count(slanted(), Crs::Epsg3857), 4);
        let n = count(slanted(), Crs::Epsg4326);
        assert!((1_000..=1 << MAX_HALVINGS).contains(&n), "{n}");
        let field = wkt!(POLYGON((10.0 50.0,10.01 50.0,10.0 50.01,10.0 50.0)));
        assert_eq!(count(field, Crs::Epsg4326), 4, "short edges stay whole");
    }

    proptest::proptest! {
        /// GeoJSON's edges are straight in lon/lat (RFC 7946): the mask keeps
        /// the points a lon/lat test does, to within the split's tolerance.
        #[test]
        fn a_lnglat_mask_keeps_what_a_lnglat_test_does(
            ring in proptest::collection::vec((-180.0..180.0f64, -84.0..84.0f64), 3..6),
            at in 0.0..1.0f64,
            edge in 0..6usize,
            off in -5.0..0.5f64,
            west in proptest::bool::ANY,
            crs in proptest::sample::select(vec![Crs::Epsg4326, Crs::Epsg3857]),
        ) {
            let polygon = Polygon::new(LineString::from(ring), vec![]);
            let edges: Vec<Line<f64>> = polygon.exterior().lines().collect();
            let e = edges[edge % edges.len()];
            let shift = 10f64.powf(off) * if west { -1.0 } else { 1.0 };
            let p = e.start + (e.end - e.start) * at + Coord { x: shift, y: 0.0 };
            // A degree is 111 km of Web Mercator or more, either way.
            let far = edges.iter().all(|e| {
                Euclidean.distance(&Point::from(p), e) * 111_000.0 > 2.0 * MAX_BEND_M
            });
            proptest::prop_assume!(far);
            // Winding, not even-odd, as the index's: a ring may cross itself.
            let want = {
                use geo::{orient::Direction, Orient};
                let mask = MultiPolygon::new(vec![polygon.clone()]).orient(Direction::Default);
                IntervalTreeMultiPolygon::new(&mask).contains(&p)
            };
            let index = MaskIndex::new(&lnglat_mask(vec![polygon]).into_mercator(crs));
            let (x, y) = crate::world::lnglat_to_metres(p.x, p.y);
            // Only the mask as given: a copy a world away may hold the point.
            let hit = Hit { mask: &index, near: None, slack: 0.0 };
            proptest::prop_assert_eq!(hit.hits_point(Coord { x, y }), want);
        }
    }

    fn write(name: &str, text: &str) -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(name);
        std::fs::write(&path, text).unwrap();
        (dir, path)
    }

    #[test]
    fn loads_geojson_and_refuses_bad_masks() {
        let (_d, ok) = write(
            "m.geojson",
            r#"{"type":"FeatureCollection","features":[{"type":"Feature","properties":{},
            "geometry":{"type":"Polygon","coordinates":[[[0,0],[1,0],[1,1],[0,0]]]}}]}"#,
        );
        let loaded = load(&MaskSource::Path(ok)).unwrap();
        assert_eq!(loaded.polygons.0.len(), 1);
        assert_eq!(loaded.crs, Some(Crs::Epsg4326));
        // #670: a lon/lat mask is projected.
        let merc = loaded.into_mercator(Crs::Epsg3857);
        let (x, y) = crate::world::lnglat_to_metres(1.0, 1.0);
        assert!(merc.0[0].exterior().0.contains(&Coord { x, y }));

        let (_d, line) = write(
            "l.geojson",
            r#"{"type":"LineString","coordinates":[[0,0],[1,1]]}"#,
        );
        let err = load(&MaskSource::Path(line)).unwrap_err().to_string();
        assert!(
            err.contains("--mask") && err.contains("found a line"),
            "{err}"
        );

        let (_d, empty) = write("e.geojson", r#"{"type":"FeatureCollection","features":[]}"#);
        let err = load(&MaskSource::Path(empty)).unwrap_err().to_string();
        assert!(err.contains("--mask") && err.contains("no "), "{err}");

        let err = load(&MaskSource::Path("/nonexistent/m.geojson".into()))
            .unwrap_err()
            .to_string();
        assert!(err.contains("cannot read"), "{err}");
    }

    #[test]
    fn loads_a_geoparquet_mask_with_its_crs() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("m.parquet");
        crate::overview::testutil::write_input(
            &path,
            &[
                Some(wkt!(POLYGON((0.0 0.0,1.0 0.0,1.0 1.0,0.0 0.0))).into()),
                None,
            ],
            false,
            None,
        );
        let loaded = load(&MaskSource::Path(path)).unwrap();
        assert_eq!(loaded.polygons.0.len(), 1);
        assert_eq!(loaded.crs, Some(Crs::Epsg4326));
    }

    /// #451: a GeoParquet mask that declares no CRS is taken as WGS84, and
    /// the run's diagnostics name the mask so the guess stays visible.
    #[test]
    fn a_geoparquet_mask_without_a_crs_is_named_as_assumed() {
        use arrow_array::{BinaryArray, RecordBatch};
        use arrow_schema::{DataType, Field, Schema};
        use std::sync::Arc;

        // Little-endian WKB polygon: one ring (0 0, 1 0, 1 1, 0 0).
        let mut wkb = vec![1u8];
        wkb.extend_from_slice(&3u32.to_le_bytes());
        wkb.extend_from_slice(&1u32.to_le_bytes());
        wkb.extend_from_slice(&4u32.to_le_bytes());
        for (x, y) in [(0.0f64, 0.0f64), (1.0, 0.0), (1.0, 1.0), (0.0, 0.0)] {
            wkb.extend_from_slice(&x.to_le_bytes());
            wkb.extend_from_slice(&y.to_le_bytes());
        }
        let field = Field::new("geometry", DataType::Binary, true).with_metadata(
            [(
                "ARROW:extension:name".to_string(),
                "geoarrow.wkb".to_string(),
            )]
            .into(),
        );
        let schema = Arc::new(Schema::new(vec![field]));
        let batch = RecordBatch::try_new(
            schema.clone(),
            vec![Arc::new(BinaryArray::from(vec![wkb.as_slice()]))],
        )
        .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bare.parquet");
        let mut writer = tylertoo_io::test_support::ArrowWriter::try_new(
            std::fs::File::create(&path).unwrap(),
            schema,
            None,
        )
        .unwrap();
        writer.write(&batch).unwrap();
        writer.close().unwrap();

        let diagnostics = Diagnostics::silent();
        let mask =
            load_projected(&MaskSource::Path(path.clone()), Crs::Epsg4326, &diagnostics).unwrap();
        assert_eq!(mask.0.len(), 1);
        let named = diagnostics.snapshot().iter().any(|d| {
            matches!(d, Diagnostic::CrsAssumed { input, .. }
                if input == &format!("--mask {}", path.display()))
        });
        assert!(named, "{:?}", diagnostics.snapshot());
    }

    #[test]
    fn refuses_a_directory_and_non_finite_coordinates() {
        let dir = tempfile::tempdir().unwrap();
        let err = load(&MaskSource::Path(dir.path().into()))
            .unwrap_err()
            .to_string();
        assert!(err.contains("not a file"), "{err}");
        let wkb = crate::wkb::geometry_to_wkb(
            &Polygon::new(
                LineString::from(vec![(0.0, 0.0), (f64::NAN, 0.0), (1.0, 1.0), (0.0, 0.0)]),
                vec![],
            )
            .into(),
        )
        .unwrap();
        let err = load(&MaskSource::Wkb(wkb)).unwrap_err().to_string();
        assert!(err.contains("non-finite"), "{err}");
    }

    #[test]
    fn refuses_a_geoparquet_mask_with_an_empty_or_non_finite_row() {
        let valid: Geometry<f64> = wkt!(POLYGON((0.0 0.0,1.0 0.0,1.0 1.0,0.0 0.0))).into();
        let non_finite: Geometry<f64> = Polygon::new(
            LineString::from(vec![(0.0, 0.0), (f64::NAN, 0.0), (1.0, 1.0), (0.0, 0.0)]),
            vec![],
        )
        .into();
        let empty: Geometry<f64> = Polygon::new(LineString::new(vec![]), vec![]).into();
        for bad in [non_finite, empty] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("m.parquet");
            crate::overview::testutil::write_input(
                &path,
                &[Some(valid.clone()), Some(bad)],
                false,
                None,
            );
            let err = load(&MaskSource::Path(path)).unwrap_err().to_string();
            assert!(err.contains("empty or non-finite"), "{err}");
        }
    }

    /// The load cache keys on content: an edit that keeps the length and
    /// the modification time is still seen.
    #[test]
    fn the_load_cache_sees_an_edit_that_keeps_size_and_mtime() {
        let (_d, path) = write(
            "m.geojson",
            r#"{"type":"Polygon","coordinates":[[[0,0],[1,0],[1,1],[0,0]]]}"#,
        );
        let source = MaskSource::Path(path.clone());
        let first = load(&source).unwrap();
        let mtime = std::fs::metadata(&path).unwrap().modified().unwrap();
        std::fs::write(
            &path,
            r#"{"type":"Polygon","coordinates":[[[0,0],[2,0],[2,2],[0,0]]]}"#,
        )
        .unwrap();
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(mtime)
            .unwrap();
        let second = load(&source).unwrap();
        assert_ne!(first.polygons, second.polygons);
    }

    #[test]
    fn loads_wkb_without_a_crs() {
        let wkb =
            crate::wkb::geometry_to_wkb(&wkt!(POLYGON((0.0 0.0,1.0 0.0,1.0 1.0,0.0 0.0))).into())
                .unwrap();
        let loaded = load(&MaskSource::Wkb(wkb)).unwrap();
        let polygons = loaded.polygons.clone();
        assert_eq!(loaded.into_mercator(Crs::Epsg3857), polygons);
    }
}
