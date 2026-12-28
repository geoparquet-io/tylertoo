//! Cell aggregation for `pyramid` cell bands (#332).
//!
//! A cell band reads its input once, drops every feature into the cell of a
//! discrete grid that holds its representative point, and writes one table
//! of cell polygons per zoom: one row per occupied cell, carrying
//! `point_count` and the `--accumulate-attribute` / `--cluster-categories`
//! rollups of the features inside it. The pyramid then tiles each table
//! verbatim at its own zoom.
//!
//! Memory is bounded by occupied cells, not input rows: the input streams
//! through [`read_in_order`] once and each batch folds into a per-cell map.
//! The map is charged to the run's [`MemoryBudget`].
//!
//! Grid and S2 children tile their parent exactly, so the map holds the
//! band's finest resolution and every coarser zoom is a group-by of the
//! next finer zoom's cells on their parent id. H3 and A5 parents do not
//! contain their children, so there each feature counts directly in the
//! cell holding its point at every resolution the band draws; their ids
//! carry their resolution, so one map holds them all.
//!
//! An input that is already a table of cells (`--cell-column`, #945) rolls
//! up by id instead: each row counts in its cell's ancestor in the system's
//! own hierarchy, H3 and A5 included, and its geometry is never read.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

use arrow_array::cast::AsArray;
use arrow_array::types::{Float64Type, Int64Type};
use arrow_array::{Array, ArrayRef, Int64Array, RecordBatch, StringArray, UInt64Array};
use arrow_schema::{DataType, Field, Schema};
use geo::{Centroid, Coord, Geometry, LineString, MultiPolygon, Polygon};
use geoarrow::array::{from_arrow_array, GeometryBuilder};
use geoarrow::datatypes::GeometryType;
use geoarrow_array::GeoArrowArray;
use geoparquet::writer::{
    GeoParquetRecordBatchEncoder, GeoParquetWriterEncoding, GeoParquetWriterOptionsBuilder,
};
use rayon::prelude::*;

use super::cluster::{rank_categories, AccumulateOp, AccumulateSpec, AggState, CategoryCounts};
use super::cluster::{MAX_CLUSTER_CATEGORIES, OTHER_CATEGORY, POINT_COUNT_COLUMN};
use super::convert::{ConvertError, ConvertOptions, GroupInterner};
use super::level::Crs;
use super::memory::{MemoryBudget, MemoryPhase};
use super::read::{footer_price, grant_read_ahead, read_in_order, ReadFlow, ReadPass, ReadTuning};
use super::stream::reserve_rolling_stage;
use crate::input_set::ConvertSource;

/// A discrete global grid a cell band aggregates into.
///
/// Each feature counts in the cell holding its centroid, at every zoom.
/// Cells cover about a 4×4-pixel block of a 256-pixel tile at the equator;
/// resolutions follow the tables in this module and stop at each system's
/// resolution limit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
#[non_exhaustive]
pub enum CellSystem {
    /// Web Mercator quadkey grid at zoom + 6, capped at 30.
    Grid,
    /// H3 hexagonal cells, with resolution chosen by equatorial cell area.
    H3,
    /// S2 quadrilateral cells, with resolution chosen by equatorial cell area.
    S2,
    /// A5 pentagonal cells, with resolution chosen by equatorial cell area.
    A5,
}

/// A `tiles` zoom range drawn as cells (#332): `--band LO-HI:SYSTEM`.
///
/// Each zoom holds one polygon per occupied cell of `system`, carrying
/// `point_count` and the `--accumulate-attribute` and
/// `--cluster-categories` rollups, in the tiles layer. See
/// [`TilesOptions::cell_bands`](crate::TilesOptions::cell_bands).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[non_exhaustive]
pub struct CellBand {
    /// Coarsest zoom (inclusive).
    pub min_zoom: u8,
    /// Finest zoom (inclusive).
    pub max_zoom: u8,
    /// The grid the features are counted in.
    pub system: CellSystem,
}

impl CellBand {
    /// `system` cells at zooms `min_zoom..=max_zoom`.
    pub fn new(min_zoom: u8, max_zoom: u8, system: CellSystem) -> Self {
        Self {
            min_zoom,
            max_zoom,
            system,
        }
    }
}

/// The band as `--band` spells it: `LO-HI:SYSTEM`.
impl std::fmt::Display for CellBand {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{}-{}:{}",
            self.min_zoom,
            self.max_zoom,
            self.system.name()
        )
    }
}

/// Name of a cell table's id column, unless `--cell-column` names it.
const CELL_COLUMN: &str = "cell";

/// The export options a cell table is tiled with, from the run's: `tiles`
/// and `pyramid` both tile their cell tables with these. A cell table
/// holds `cell`, `point_count`, its accumulators and category counts,
/// never a feature column. So a `--feature-order`, `--string-property`
/// (#942) or `--property-min-zoom` (#794) applies where the table holds its column, as on the layer's
/// feature zooms, and the others name feature columns; there is no
/// feature id, and the property selection is the feature bands' (the
/// table writes only its rollups). The merged archive's metadata is the
/// merge's. `table` is the cell table's schema.
pub(crate) fn cell_table_export(
    export: &super::export::ExportOptions,
    table: &Schema,
) -> super::export::ExportOptions {
    use super::export::{ExportOptions, FeatureOrder};
    let holds = |name: &str| table.field_with_name(name).is_ok();
    ExportOptions {
        properties: super::properties::PropertySelection::all(),
        metadata: crate::pmtiles_metadata::TilesetMetadata::default(),
        feature_order: match &export.feature_order {
            FeatureOrder::Column { name, .. } if holds(name) => export.feature_order.clone(),
            _ => FeatureOrder::default(),
        },
        feature_id: None,
        string_properties: export
            .string_properties
            .iter()
            .filter(|name| holds(name))
            .cloned()
            .collect(),
        property_min_zooms: (export.property_min_zooms.iter())
            .filter(|rule| holds(&rule.name))
            .cloned()
            .collect(),
        ..export.clone()
    }
}

// Zoom → resolution, one entry per zoom 0..=30. A cell is sized to about a
// 4×4 pixel block of a 256-pixel tile: 1/64 of the tile's width, so a tile
// holds at most ~4,096 cells. Grid cells are exactly that (zoom + 6, capped
// at the tile math's z30). For H3, S2 and A5 each entry is the resolution
// whose average cell area is nearest, in log ratio, to that block's area at
// the equator (`resolution_tables_follow_the_rule` checks it). Web Mercator
// cells shrink away from the equator and the equal-area systems do not, so
// at 60° an H3 cell covers about four grid cells.
const GRID_RES: [u8; 31] = [
    6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25, 26, 27, 28, 29, 30,
    30, 30, 30, 30, 30, 30,
];
const H3_RES: [u8; 31] = [
    1, 2, 3, 3, 4, 5, 5, 6, 7, 8, 8, 9, 10, 10, 11, 12, 13, 13, 14, 15, 15, 15, 15, 15, 15, 15, 15,
    15, 15, 15, 15,
];
const S2_RES: [u8; 31] = [
    4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25, 26, 27, 28,
    29, 30, 30, 30, 30, 30,
];
// A5's resolution 30 covers only part of the globe, so it stops at 29.
const A5_RES: [u8; 31] = [
    3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25, 26, 27,
    28, 29, 29, 29, 29, 29,
];

impl CellSystem {
    /// Every supported cell system, in grid, H3, S2, A5 order.
    pub const ALL: [Self; 4] = [Self::Grid, Self::H3, Self::S2, Self::A5];

    /// The lowercase system name used in a band spec.
    pub fn name(self) -> &'static str {
        match self {
            Self::Grid => "grid",
            Self::H3 => "h3",
            Self::S2 => "s2",
            Self::A5 => "a5",
        }
    }

    /// Parse a lowercase system name, or return `None` for an unknown name.
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|s| s.name() == name)
    }

    /// The resolution this system aggregates at for Web Mercator zoom `z`.
    pub(crate) fn resolution(self, z: u8) -> u8 {
        let z = usize::from(z.min(30));
        match self {
            Self::Grid => GRID_RES[z],
            Self::H3 => H3_RES[z],
            Self::S2 => S2_RES[z],
            Self::A5 => A5_RES[z],
        }
    }

    /// The finest resolution whose cells all draw at `zoom` in tiles of
    /// `extent` units. One past it, some are under a unit wide and collapse:
    /// measured in all four systems, five zooms finer at an extent of 4096.
    pub(crate) fn finest_drawn(self, zoom: u8, extent: u32) -> u8 {
        let finer = extent.max(1).ilog2() as i8 - 7;
        let zoom = zoom as i8 + finer;
        // Below z0, a resolution per zoom.
        let below = zoom.min(0).unsigned_abs();
        self.resolution(zoom.max(0) as u8).saturating_sub(below)
    }

    /// The id of the cell at `res` holding `(lon, lat)` degrees, or `None`
    /// for a point the system cannot place.
    fn cell(self, lon: f64, lat: f64, res: u8) -> Option<u64> {
        if !lon.is_finite() || !lat.is_finite() || !(-90.0..=90.0).contains(&lat) {
            return None;
        }
        // Past ±180 (a reprojection hair, or wrapped data): wrap back in.
        let lon = if (-180.0..=180.0).contains(&lon) {
            lon
        } else {
            (lon + 180.0).rem_euclid(360.0) - 180.0
        };
        match self {
            Self::Grid => {
                let t = crate::tile::lng_lat_to_tile(lon, lat, res);
                Some(u64::from(t.x) << 32 | u64::from(t.y))
            }
            Self::H3 => {
                let res = h3o::Resolution::try_from(res).ok()?;
                Some(u64::from(h3o::LatLng::new(lat, lon).ok()?.to_cell(res)))
            }
            Self::S2 => {
                let [x, y, z] = unit_vector((lon, lat));
                let at = s2::point::Point(s2::r3::vector::Vector { x, y, z });
                let leaf = s2::cellid::CellID::from(at);
                Some(leaf.parent(u64::from(res)).0)
            }
            Self::A5 => a5::lonlat_to_cell(a5::LonLat::new(lon, lat), i32::from(res)).ok(),
        }
    }

    /// Whether `pct_cell` takes this system's cells.
    pub(crate) fn has_area(self) -> bool {
        matches!(self, Self::H3 | Self::A5)
    }

    /// The area of the cell `(id, resolution)` over that of its ancestor;
    /// meaningless without [`has_area`](Self::has_area).
    fn area_share(self, cell: (u64, u8), ancestor: (u64, u8)) -> f64 {
        let area = |(id, res)| match self {
            Self::H3 => h3o::CellIndex::try_from(id).map_or(f64::NAN, h3o::CellIndex::area_m2),
            Self::A5 => a5::cell_area(i32::from(res)),
            Self::Grid | Self::S2 => f64::NAN,
        };
        if cell == ancestor {
            return 1.0;
        }
        area(cell) / area(ancestor)
    }

    /// Whether every cell tiles its parent exactly, so a coarse cell is the
    /// sum of its children.
    fn nests(self) -> bool {
        matches!(self, Self::Grid | Self::S2)
    }

    /// Read `token`, a cell id as [`token`](Self::token) writes it, as the
    /// cell's id and resolution. `None` when it is not a cell of this system.
    fn parse_token(self, token: &str) -> Option<(u64, u8)> {
        // The integer parsers take a sign.
        if token.contains('+') {
            return None;
        }
        match self {
            Self::Grid => {
                let mut parts = token.split('/');
                let res: u8 = parts.next()?.parse().ok()?;
                let (x, y): (u32, u32) = (parts.next()?.parse().ok()?, parts.next()?.parse().ok()?);
                let side = 1u32.checked_shl(res.into())?;
                (parts.next().is_none() && res <= self.resolution(30) && x < side && y < side)
                    .then(|| (u64::from(x) << 32 | u64::from(y), res))
            }
            Self::S2 => {
                // A token is the id's hex without its trailing zeros.
                let digits = (1..=16).contains(&token.len());
                let id = digits.then(|| u64::from_str_radix(token, 16).ok())??;
                self.checked_id(id << (4 * (16 - token.len())))
            }
            Self::H3 | Self::A5 => self.checked_id(u64::from_str_radix(token, 16).ok()?),
        }
    }

    /// An integer cell id and its resolution. `None` when it is not a cell of
    /// this system; a grid cell has no integer form.
    fn checked_id(self, id: u64) -> Option<(u64, u8)> {
        let res = match self {
            Self::Grid => return None,
            Self::S2 => {
                // `CellID::is_valid` overflows on 1 << 63. One of six faces,
                // then two bits a level, ended by a 1.
                let zeros = id.trailing_zeros() as u8;
                (id >> 61 < 6 && zeros <= 60 && zeros % 2 == 0).then(|| 30 - zeros / 2)?
            }
            Self::H3 => self.id_resolution(id)?,
            // The world cell (-1) is no `u8`.
            Self::A5 => u8::try_from(a5::core::serialization::checked_resolution(id).ok()?).ok()?,
        };
        // Any odd number reads as an A5 cell at 30, H3 ids included.
        (res <= self.resolution(30)).then_some((id, res))
    }

    /// The resolution an H3 or A5 id encodes; `None` for the others.
    fn id_resolution(self, id: u64) -> Option<u8> {
        match self {
            Self::H3 => h3o::CellIndex::try_from(id)
                .ok()
                .map(|c| u8::from(c.resolution())),
            Self::A5 => u8::try_from(a5::core::serialization::get_resolution(id)).ok(),
            Self::Grid | Self::S2 => None,
        }
    }

    /// The ancestor at `to` of the valid cell `id` at `from` (`to <= from`)
    /// in the system's hierarchy. It holds all of the cell only when the
    /// system [`nests`](Self::nests).
    fn parent(self, id: u64, from: u8, to: u8) -> u64 {
        match self {
            Self::Grid => {
                let k = from - to;
                (id >> 32 >> k) << 32 | (id & 0xFFFF_FFFF) >> k
            }
            Self::S2 => s2::cellid::CellID(id).parent(u64::from(to)).0,
            Self::H3 => h3o::Resolution::try_from(to)
                .ok()
                .and_then(|to| h3o::CellIndex::try_from(id).ok()?.parent(to))
                .map_or(id, u64::from),
            Self::A5 => a5::cell_to_parent(id, Some(i32::from(to))).unwrap_or(id),
        }
    }

    /// The cell id as its system writes it: hex for H3 and A5, the S2
    /// token, and `res/x/y` for a grid cell.
    fn token(self, id: u64, res: u8) -> String {
        match self {
            Self::Grid => format!("{res}/{}/{}", id >> 32, id & 0xFFFF_FFFF),
            Self::H3 => format!("{id:x}"),
            Self::S2 => s2::cellid::CellID(id).to_token(),
            Self::A5 => a5::u64_to_hex(id),
        }
    }

    /// The cell's outline as a lon/lat polygon, split at the antimeridian
    /// and closed over a pole it encircles.
    fn polygon(self, id: u64, res: u8) -> MultiPolygon<f64> {
        let ring: Vec<(f64, f64)> = match self {
            Self::Grid => {
                let b = crate::tile::tile_bounds((id >> 32) as u32, id as u32, res);
                return MultiPolygon(vec![Polygon::new(
                    LineString::from(vec![
                        (b.lng_min, b.lat_min),
                        (b.lng_max, b.lat_min),
                        (b.lng_max, b.lat_max),
                        (b.lng_min, b.lat_max),
                        (b.lng_min, b.lat_min),
                    ]),
                    vec![],
                )]);
            }
            Self::H3 => h3o::CellIndex::try_from(id)
                .map(|c| c.boundary().iter().map(|ll| (ll.lng(), ll.lat())).collect())
                .unwrap_or_default(),
            Self::S2 => {
                let cell = s2::cell::Cell::from(s2::cellid::CellID(id));
                (0..4)
                    .map(|k| {
                        let v = cell.vertex(k).0;
                        lonlat_of([v.x, v.y, v.z])
                    })
                    .collect()
            }
            Self::A5 => a5::cell_to_boundary(id, None)
                .map(|b| b.iter().map(|p| (p.longitude(), p.latitude())).collect())
                .unwrap_or_default(),
        };
        lonlat_cell(&ring)
    }
}

/// A great-circle ring as a lon/lat polygon.
///
/// Edges longer than a degree are densified along the great circle (S2 and
/// H3 hand back only corners), longitudes are unwrapped into one continuous
/// run, a ring that winds once around a pole is closed over it, and the
/// result is cut at ±180 into pieces inside the lon/lat extent.
fn lonlat_cell(ring: &[(f64, f64)]) -> MultiPolygon<f64> {
    let mut pts: Vec<(f64, f64)> = ring.to_vec();
    if pts.first() == pts.last() {
        pts.pop();
    }
    if pts.len() < 3 {
        return MultiPolygon(vec![]);
    }
    let mut dense: Vec<(f64, f64)> = Vec::with_capacity(pts.len() * 2);
    for (i, &a) in pts.iter().enumerate() {
        let b = pts[(i + 1) % pts.len()];
        dense.extend(great_circle(a, b));
    }
    // A pole has no longitude: a corner on one becomes the pole at the
    // longitudes of the edges either side of it.
    let m = dense.len();
    let dense: Vec<(f64, f64)> = (0..m)
        .flat_map(|i| {
            let (lon, lat) = dense[i];
            if lat.abs() < 90.0 - 1e-9 {
                return vec![(lon, lat)];
            }
            vec![(dense[(i + m - 1) % m].0, lat), (dense[(i + 1) % m].0, lat)]
        })
        .collect();
    // Unwrap: each step takes the short way round.
    let mut out: Vec<(f64, f64)> = Vec::with_capacity(dense.len() + 4);
    for (lon, lat) in dense {
        let lon = match out.last() {
            Some(&(prev, _)) => prev + (lon - prev + 540.0).rem_euclid(360.0) - 180.0,
            None => lon,
        };
        out.push((lon, lat));
    }
    let (first, last) = (out[0], out[out.len() - 1]);
    let winding = last.0 + (first.0 - last.0 + 540.0).rem_euclid(360.0) - 180.0 - first.0;
    if winding.abs() > 180.0 {
        // Encircles a pole: run along it from the end back to the start.
        let pole = if out.iter().map(|p| p.1).sum::<f64>() > 0.0 {
            90.0
        } else {
            -90.0
        };
        let end = first.0 + winding;
        out.push((end, last.1));
        out.push((end, pole));
        out.push((first.0, pole));
    }
    out.push(out[0]);
    let poly = Polygon::new(LineString::from(out), vec![]);
    split_antimeridian(&poly)
}

/// The unit vector of a lon/lat position.
fn unit_vector((lon, lat): (f64, f64)) -> [f64; 3] {
    let (sin_lon, cos_lon) = libm::sincos(lon.to_radians());
    let (sin_lat, cos_lat) = libm::sincos(lat.to_radians());
    [cos_lon * cos_lat, sin_lon * cos_lat, sin_lat]
}

/// The lon/lat position a vector of any length points at.
fn lonlat_of([x, y, z]: [f64; 3]) -> (f64, f64) {
    let lat = libm::atan2(z, (x * x + y * y).sqrt());
    (libm::atan2(y, x).to_degrees(), lat.to_degrees())
}

/// Points from `a` to just before `b` along the great circle, at most a
/// degree apart.
fn great_circle(a: (f64, f64), b: (f64, f64)) -> Vec<(f64, f64)> {
    let (u, v) = (unit_vector(a), unit_vector(b));
    let chord = (0..3).map(|k| (u[k] - v[k]) * (u[k] - v[k])).sum::<f64>();
    let angle = 2.0 * libm::asin((chord.sqrt() / 2.0).min(1.0));
    let steps = angle.to_degrees().ceil() as u32;
    let mut out = vec![a];
    out.extend((1..steps).map(|i| {
        let t = f64::from(i) / f64::from(steps);
        let (p, q) = (libm::sin((1.0 - t) * angle), libm::sin(t * angle));
        lonlat_of([0, 1, 2].map(|k| p * u[k] + q * v[k]))
    }));
    out
}

/// Cut a polygon whose longitudes run past ±180 into pieces inside
/// [-180, 180], shifting the overhang back by 360°.
fn split_antimeridian(poly: &Polygon<f64>) -> MultiPolygon<f64> {
    use geo::{BooleanOps, BoundingRect, MapCoords, Translate};
    let Some(r) = poly.bounding_rect() else {
        return MultiPolygon(vec![]);
    };
    if r.min().x >= -180.0 && r.max().x <= 180.0 {
        return MultiPolygon(vec![poly.clone()]);
    }
    let window = |lo: f64| {
        geo::Rect::new(
            Coord { x: lo, y: -90.0 },
            Coord {
                x: lo + 360.0,
                y: 90.0,
            },
        )
        .to_polygon()
    };
    let mut parts = Vec::new();
    for shift in [-360.0, 0.0, 360.0] {
        let piece = poly.intersection(&window(-180.0 - shift));
        parts.extend(piece.translate(shift, 0.0).0);
    }
    // The shift can leave a cut edge a rounding error past ±180.
    MultiPolygon(parts).map_coords(|c| Coord {
        x: c.x.clamp(-180.0, 180.0),
        y: c.y,
    })
}

/// What each cell rolls up besides its `point_count`.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct CellRollup<'a> {
    /// `--accumulate-attribute` specs.
    pub accumulate: &'a [AccumulateSpec],
    /// `--cluster-categories` column.
    pub categories: Option<&'a str>,
    /// `--cell-column`: the input's cell ids, when it is a table of cells.
    pub cell_column: Option<&'a str>,
    /// `--weight-column`: how many features each input row stands for.
    pub weight_column: Option<&'a str>,
    /// `SYSTEM@RES`: the resolution to draw at every zoom, not each zoom's own.
    pub resolution: Option<u8>,
}

impl CellRollup<'_> {
    /// The resolution of `system`'s cells at `zoom`.
    fn resolution_at(&self, system: CellSystem, zoom: u8) -> u8 {
        self.resolution.unwrap_or_else(|| system.resolution(zoom))
    }

    /// Whether the input must have a column these rollups name.
    pub(crate) fn names_columns(&self) -> bool {
        !self.accumulate.is_empty()
            || self.categories.is_some()
            || self.cell_column.is_some()
            || self.weight_column.is_some()
    }

    /// The table's cell id column: a named input column keeps its name.
    fn id_name(&self) -> &str {
        self.cell_column.unwrap_or(CELL_COLUMN)
    }

    /// The table's count column: a named input column keeps its name.
    fn count_name(&self) -> &str {
        self.weight_column.unwrap_or(POINT_COUNT_COLUMN)
    }

    /// The properties of every cell table with these rollups: all but the
    /// category counts, whose labels are the data's.
    pub(crate) fn fixed_columns(&self) -> impl Iterator<Item = &str> {
        let accumulated = self.accumulate.iter().map(|spec| spec.column.as_str());
        [self.id_name(), self.count_name()]
            .into_iter()
            .chain(accumulated)
    }

    /// Whether a cell table with these rollups holds a property `name`.
    pub(crate) fn holds(&self, name: &str) -> bool {
        self.fixed_columns().any(|column| column == name)
            || self
                .categories
                .is_some_and(|column| super::convert::is_category_count(column, name))
    }
}

/// Refuse a `pct_cell` of anything but a table of cells (#945): a feature is
/// no percentage of a cell.
pub(super) fn check_pct_cell(
    accumulate: &[AccumulateSpec],
    cell_column: Option<&str>,
) -> Result<(), super::config::ConfigError> {
    let pct = (accumulate.iter()).find(|spec| spec.op == AccumulateOp::PctCell);
    match pct {
        Some(spec) if cell_column.is_none() => Err(super::config::ConfigError::invalid_spec(
            "--accumulate-attribute",
            format!(
                "{}:pct_cell needs --cell-column, which `pyramid` takes: it rolls up a \
                 table of h3 or a5 cells",
                spec.column
            ),
        )),
        _ => Ok(()),
    }
}

/// Refuse rollups that would name two columns of a cell table (#332): a
/// table writes one column per spec, named after its source, beside its
/// own cell id, count, geometry and category columns.
///
/// # Errors
///
/// [`ConfigError::InvalidSpec`](super::config::ConfigError::InvalidSpec)
/// naming the column.
pub(crate) fn check_rollup_columns(
    rollup: CellRollup<'_>,
) -> Result<(), super::config::ConfigError> {
    check_pct_cell(rollup.accumulate, rollup.cell_column)?;
    let mut seen = std::collections::HashSet::new();
    let category_prefix = rollup.categories.map(|c| format!("{c}:"));
    let reserved = [rollup.id_name(), rollup.count_name(), "geometry"];
    for (option, column) in [
        ("--cell-column", rollup.cell_column),
        ("--weight-column", rollup.weight_column),
    ] {
        let Some(column) = column else { continue };
        let counted = category_prefix
            .as_ref()
            .is_some_and(|p| column.starts_with(p.as_str()));
        if counted || reserved.iter().filter(|name| **name == column).count() > 1 {
            return Err(super::config::ConfigError::invalid_spec(
                option,
                format!(
                    "column {column:?} would name two columns of a cell band, whose own \
                     are {}",
                    reserved.join(", ")
                ),
            ));
        }
    }
    for spec in rollup.accumulate {
        let counted = category_prefix
            .as_ref()
            .is_some_and(|p| spec.column.starts_with(p.as_str()));
        if !seen.insert(spec.column.as_str()) || reserved.contains(&spec.column.as_str()) || counted
        {
            return Err(super::config::ConfigError::invalid_spec(
                "--accumulate-attribute",
                format!(
                    "column {:?} would name two columns of a cell band: aggregate \
                     each column once, and none named {} or {}LABEL",
                    spec.column,
                    reserved.join(", "),
                    category_prefix.as_deref().unwrap_or("CATEGORY:")
                ),
            ));
        }
    }
    Ok(())
}

/// One cell's partial aggregate. Merges in any order to the same totals.
#[derive(Debug, Clone)]
struct CellAcc {
    count: i64,
    aggs: Vec<AggState>,
    cats: CategoryCounts,
}

impl CellAcc {
    fn new(specs: usize) -> Self {
        Self {
            count: 0,
            aggs: vec![AggState::new(); specs],
            cats: CategoryCounts::default(),
        }
    }

    fn merge(&mut self, other: &Self) {
        self.count += other.count;
        for (a, b) in self.aggs.iter_mut().zip(&other.aggs) {
            a.merge(b);
        }
        self.cats.merge(&other.cats);
    }
}

type CellMap = HashMap<u64, CellAcc>;

/// Rows per parallel task within a batch. Fixed, so float rollups add up
/// the same way on any number of cores.
const CHUNK_ROWS: usize = 1024;

/// Rows per read batch: enough chunks to keep every core busy.
const READ_ROWS: usize = 64 * CHUNK_ROWS;

/// Shards of the cell map, so batches and rollups merge on every core.
const SHARDS: usize = 64;

/// Which shard holds cell `id`: a multiplicative hash, since cell ids of
/// one area share their high bits.
fn shard_of(id: u64) -> usize {
    (id.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 58) as usize
}

/// The cell map, split into [`SHARDS`] maps by [`shard_of`].
struct Cells(Vec<CellMap>);

impl Cells {
    fn new() -> Self {
        Self((0..SHARDS).map(|_| CellMap::new()).collect())
    }

    fn len(&self) -> usize {
        self.0.iter().map(HashMap::len).sum()
    }

    /// The cells a table at `res` writes: all of them for a nesting
    /// system, else those whose id is at `res`.
    fn at(&self, system: CellSystem, res: u8) -> impl Iterator<Item = (u64, &CellAcc)> {
        self.0
            .iter()
            .flat_map(HashMap::iter)
            .filter_map(move |(&id, acc)| {
                system
                    .id_resolution(id)
                    .is_none_or(|r| r == res)
                    .then_some((id, acc))
            })
    }

    fn len_at(&self, system: CellSystem, res: u8) -> usize {
        self.at(system, res).count()
    }

    /// Drop the cells finer than `res`, once their table is written.
    fn retain_at_most(&mut self, system: CellSystem, res: u8) {
        self.0.par_iter_mut().for_each(|m| {
            m.retain(|&id, _| system.id_resolution(id).is_none_or(|r| r <= res));
        });
    }

    /// Merge partial maps, each split by shard, into these cells: shard by
    /// shard in parallel, the parts in order, so the result is the same on
    /// every run. Returns the category heap bytes added.
    fn absorb(&mut self, parts: Vec<Vec<CellMap>>) -> u64 {
        let mut by_shard: Vec<Vec<CellMap>> = (0..SHARDS).map(|_| Vec::new()).collect();
        for part in parts {
            for (s, map) in part.into_iter().enumerate() {
                by_shard[s].push(map);
            }
        }
        self.0
            .par_iter_mut()
            .zip(by_shard)
            .map(|(shard, maps)| {
                let mut bytes = 0u64;
                for map in maps {
                    for (id, acc) in map {
                        match shard.get_mut(&id) {
                            Some(c) => {
                                let before = c.cats.heap_bytes();
                                c.merge(&acc);
                                bytes += c.cats.heap_bytes() - before;
                            }
                            None => {
                                bytes += acc.cats.heap_bytes();
                                shard.insert(id, acc);
                            }
                        }
                    }
                }
                bytes
            })
            .sum()
    }

    /// The cells at resolution `to`, each the merge of its children at
    /// `from` in child id order (so a float sum adds up the same way every
    /// run). Consumes the children shard by shard.
    fn roll_up(self, system: CellSystem, from: u8, to: u8, specs: &[AccumulateSpec]) -> Self {
        let pct_cell = specs.iter().any(|s| s.op == AccumulateOp::PctCell);
        let parts: Vec<Vec<CellMap>> = self
            .0
            .into_par_iter()
            .map(|shard| {
                let mut out: Vec<CellMap> = (0..SHARDS).map(|_| CellMap::new()).collect();
                let mut children: Vec<(u64, CellAcc)> = shard.into_iter().collect();
                children.sort_unstable_by_key(|c| c.0);
                for (id, mut acc) in children {
                    let parent = system.parent(id, from, to);
                    if pct_cell {
                        let share = system.area_share((id, from), (parent, to));
                        for (state, spec) in acc.aggs.iter_mut().zip(specs) {
                            if spec.op == AccumulateOp::PctCell {
                                state.scale(share);
                            }
                        }
                    }
                    out[shard_of(parent)]
                        .entry(parent)
                        .and_modify(|p| p.merge(&acc))
                        .or_insert(acc);
                }
                out
            })
            .collect();
        let mut parents = Self::new();
        parents.absorb(parts);
        parents
    }

    /// Heap bytes of every cell's category counts, by allocated capacity.
    fn category_bytes(&self) -> u64 {
        self.0
            .par_iter()
            .map(|m| m.values().map(|c| c.cats.heap_bytes()).sum::<u64>())
            .sum()
    }

    /// What holding these cells costs (#332): every shard's slots and
    /// `category_bytes` of counts, with room for `incoming[s]` more cells in
    /// shard `s`, each with its first counts. A shard that must grow to
    /// take them holds its old and its doubled table at once.
    fn bytes(&self, specs: usize, category_bytes: u64, incoming: &[usize]) -> u64 {
        let incoming = incoming.iter().copied().chain(std::iter::repeat(0));
        let (slots, new) =
            self.0
                .iter()
                .zip(incoming)
                .fold((0u64, 0u64), |(slots, new), (m, k)| {
                    let (cap, need) = (m.capacity() as u64, (m.len() + k) as u64);
                    let held = if need > cap {
                        cap + 2 * cap.max(need)
                    } else {
                        cap
                    };
                    (slots + held, new + k as u64)
                });
        RSS_PER_PRICED_BYTE
            * (slots * cell_bytes(specs) + category_bytes + new * FIRST_COUNTS_BYTES)
    }
}

/// Resident bytes per byte the cells are priced at (#332). The gap is the
/// allocator holding the batches' freed partial maps and the map's pre-growth
/// tables, and each cell's own small allocations.
const RSS_PER_PRICED_BYTE: u64 = 2;

/// Resident bytes each pool thread's allocator heap holds while it builds a
/// batch's partial maps (#332).
const THREAD_HEAP_BYTES: u64 = 5 << 20;

/// What the pool's allocator heaps hold while `threads` aggregate batches
/// of `batch_rows` rows: one [`THREAD_HEAP_BYTES`] per thread with a chunk.
fn thread_heap_bytes(batch_rows: usize, threads: usize) -> u64 {
    batch_rows.div_ceil(CHUNK_ROWS).min(threads) as u64 * THREAD_HEAP_BYTES
}

/// Heap bytes of a cell's first category count: a `Vec` grows from empty to
/// four `(u32, i64)` slots.
const FIRST_COUNTS_BYTES: u64 = 4 * std::mem::size_of::<(u32, i64)>() as u64;

/// Bytes one occupied cell holds, besides its category counts.
fn cell_bytes(specs: usize) -> u64 {
    // The map slot and control byte, the key, the struct, and its specs.
    (std::mem::size_of::<(u64, CellAcc)>() + 8 + specs * std::mem::size_of::<AggState>()) as u64
}

/// Aggregate `input` into cells for every zoom `min_zoom..=max_zoom` and
/// write zoom `z`'s table to `tables[z - min_zoom]` as GeoParquet in
/// EPSG:4326, rows ordered by cell id.
///
/// Each feature lands in the cell holding its centroid (a point is its own
/// centroid), or, with a [`cell_column`](CellRollup::cell_column) (#945), in
/// the ancestor of the cell its id names. A table of cells has none finer
/// than its own, so zooms past its resolution draw the input's cells, and a
/// [`resolution`](CellRollup::resolution) past it is an error.
/// With `gates` (#332), only the rows `--filter`, `--bbox` and
/// `--mask` keep are counted, each kept or dropped by its own geometry as
/// conversion keeps it, and only the row groups they select are read.
/// A feature with no usable geometry is skipped and counted on
/// [`Diagnostic::UnusableGeometry`](crate::Diagnostic::UnusableGeometry),
/// and a row with no cell id on
/// [`Diagnostic::CellIdMissing`](crate::Diagnostic::CellIdMissing).
///
/// # Errors
///
/// The input cannot be read, its CRS is unsupported, a rollup column is
/// missing or of the wrong type, a cell id or weight is not valid, or the
/// cell map outgrows the memory budget.
#[expect(
    clippy::too_many_arguments,
    reason = "#332: a cell band's input, gates, grid, zooms, rollups and outputs"
)]
pub(crate) fn write_cell_tables(
    source: &ConvertSource,
    gates: Option<&super::layer_column::Gates>,
    system: CellSystem,
    (min_zoom, max_zoom): (u8, u8),
    rollup: CellRollup<'_>,
    tables: &[&Path],
    read: &ConvertOptions,
    diagnostics: &crate::diagnostics::Diagnostics,
) -> Result<(), ConvertError> {
    debug_assert_eq!(tables.len(), usize::from(max_zoom - min_zoom) + 1);
    let started = std::time::Instant::now();
    // A nesting system aggregates at the finest resolution and rolls up, as
    // cell ids do; the others count each feature at every resolution the
    // band draws.
    let rolls_up = system.nests() || rollup.cell_column.is_some();
    let mut resolutions: Vec<u8> = if rolls_up {
        vec![rollup.resolution_at(system, max_zoom)]
    } else {
        (min_zoom..=max_zoom)
            .map(|z| rollup.resolution_at(system, z))
            .collect()
    };
    resolutions.dedup();
    let Aggregated {
        mut cells,
        labels,
        budget,
        mut cat_bytes,
        input_resolution,
    } = aggregate(
        source,
        gates,
        system,
        &resolutions,
        rollup,
        read,
        diagnostics,
    )?;
    let specs = rollup.accumulate.len();
    log::info!(
        "[cells] {} aggregate: {} cell(s) up to z{max_zoom} in {:.1}s, priced {} B",
        system.name(),
        cells.len(),
        started.elapsed().as_secs_f64(),
        cells.bytes(specs, cat_bytes, &[])
    );
    let finest = input_resolution.unwrap_or(u8::MAX);
    let mut res = rollup.resolution_at(system, max_zoom).min(finest);
    for z in (min_zoom..=max_zoom).rev() {
        let to = rollup.resolution_at(system, z).min(finest);
        if to < res && !rolls_up {
            // The finer cells are written; the coarser ones were counted.
            cells.retain_at_most(system, to);
            cat_bytes = cells.category_bytes();
            res = to;
        } else if to < res {
            // A rollup holds children and their parents at once; a parent
            // holds no more cells or category pairs than its children.
            budget.require_allowance(
                read.profile,
                MemoryPhase::Scan,
                2 * cells.bytes(specs, cat_bytes, &[]),
            )?;
            cells = cells.roll_up(system, res, to, rollup.accumulate);
            cat_bytes = cells.category_bytes();
            res = to;
        }
        // Writing adds an id-ordered index of the cells and one batch's
        // columns: counts (8 bytes plus null bits), rollups, id and outline.
        let batch_bytes = cells.len().min(WRITE_ROWS) as u64
            * (17 * labels.len() as u64 + 9 * specs as u64 + 512);
        let priced = cells.bytes(specs, cat_bytes, &[]) + cells.len() as u64 * 16 + batch_bytes;
        budget.require_allowance(read.profile, MemoryPhase::Scan, priced)?;
        write_table(
            tables[usize::from(z - min_zoom)],
            system,
            res,
            &cells,
            rollup,
            &labels,
        )?;
        log::info!(
            "[cells] z{z}: {} cell(s), {} label(s), total {:.1}s, priced {priced} B",
            cells.len_at(system, res),
            labels.len(),
            started.elapsed().as_secs_f64()
        );
    }
    Ok(())
}

/// The options of a `--cluster` with the columns of `rollup`, under the names
/// the file has for them.
fn rollup_options(schema: &Schema, rollup: CellRollup<'_>) -> ConvertOptions {
    let named = |name: &str| crate::resolved_schema::exact_file_name(schema, name);
    let mut options = ConvertOptions {
        accumulate: rollup.accumulate.to_vec(),
        cluster_categories: rollup.categories.map(str::to_string),
        ..ConvertOptions::default()
    };
    super::convert::rename_columns(&mut options, &named, &named);
    options
}

/// Refuse a rollup column that `source` lacks or that cannot be rolled up.
/// Returns the accumulate columns' indices.
pub(super) fn check_source_columns(
    source: &ConvertSource,
    rollup: CellRollup<'_>,
) -> Result<Vec<usize>, ConvertError> {
    let check = rollup_options(&*source.file_schema()?, rollup);
    // A cell table drops the input's other columns: they cannot collide.
    super::convert::validate_rollup_columns(source.resolved_schema()?, &check, false)
}

/// Refuse an input that lacks a column `rollup` names, from its footer.
pub(crate) fn check_input(
    source: &ConvertSource,
    rollup: CellRollup<'_>,
) -> Result<(), ConvertError> {
    let silent = crate::diagnostics::Diagnostics::silent();
    Columns::resolve(source, rollup, None, &silent).map(drop)
}

/// The index of the column `name` that `option` asks for.
fn named_column(
    source: &ConvertSource,
    option: &'static str,
    name: &str,
    accepts: impl Fn(&DataType) -> bool,
    must_be: &str,
) -> Result<usize, ConvertError> {
    let problem = |problem| ConvertError::cell_table_column(option, name, problem);
    let file = crate::resolved_schema::exact_file_name(&*source.file_schema()?, name);
    let schema = source.resolved_schema()?.schema();
    let index = schema
        .index_of(file.as_deref().unwrap_or(name))
        .map_err(|_| problem("is not in the input schema".to_string()))?;
    let data_type = schema.field(index).data_type();
    if accepts(data_type) {
        Ok(index)
    } else {
        Err(problem(format!("is {data_type:?} but must be {must_be}")))
    }
}

/// A batch's `--cell-column`.
enum CellIds {
    Tokens(StringArray),
    Unsigned(UInt64Array),
    /// The same 64 bits: half of the S2 and A5 ids are negative here.
    Signed(Int64Array),
}

impl CellIds {
    fn holds(data_type: &DataType) -> bool {
        if let DataType::Dictionary(_, values) = data_type {
            return values.is_string();
        }
        matches!(
            data_type,
            DataType::Utf8
                | DataType::LargeUtf8
                | DataType::Utf8View
                | DataType::Int64
                | DataType::UInt64
        )
    }

    fn new(column: &dyn Array) -> Result<Self, ConvertError> {
        Ok(match column.data_type() {
            DataType::UInt64 => Self::Unsigned(column.as_primitive().clone()),
            DataType::Int64 => Self::Signed(column.as_primitive().clone()),
            _ => Self::Tokens(
                arrow_cast::cast(column, &DataType::Utf8)?
                    .as_string()
                    .clone(),
            ),
        })
    }

    /// The cell and resolution in `row`, `None` for a null, or the id that is
    /// no cell of `system`.
    fn get(&self, system: CellSystem, row: usize) -> Result<Option<(u64, u8)>, String> {
        match self {
            Self::Tokens(ids) if ids.is_valid(row) => (system.parse_token(ids.value(row)))
                .map(Some)
                .ok_or_else(|| format!("{:?}", ids.value(row))),
            Self::Unsigned(ids) if ids.is_valid(row) => (system.checked_id(ids.value(row)))
                .map(Some)
                .ok_or_else(|| ids.value(row).to_string()),
            Self::Signed(ids) if ids.is_valid(row) => (system.checked_id(ids.value(row) as u64))
                .map(Some)
                .ok_or_else(|| ids.value(row).to_string()),
            _ => Ok(None),
        }
    }
}

/// A batch's `--weight-column`, nulls as 0, adding its sum to `total`. Every
/// weight is non-negative and `total` fits, so no cell's count can overflow.
fn read_weights(column: &dyn Array, total: &mut i64) -> Result<Vec<i64>, String> {
    let exact = arrow_cast::CastOptions {
        safe: false,
        ..Default::default()
    };
    let weights = arrow_cast::cast_with_options(column, &DataType::Int64, &exact)
        .map_err(|e| format!("holds a value past the 64-bit range: {e}"))?;
    (weights.as_primitive::<Int64Type>().iter())
        .map(|w| {
            let w = w.unwrap_or(0);
            if w < 0 {
                return Err(format!("holds {w}, but a weight cannot be negative"));
            }
            *total = (total.checked_add(w)).ok_or("adds up past the 64-bit range")?;
            Ok(w)
        })
        .collect()
}

/// The coarsest and finest resolutions of some `--cell-column` ids.
type ResolutionSpan = Option<(u8, u8)>;

fn widen(a: ResolutionSpan, b: ResolutionSpan) -> ResolutionSpan {
    match (a, b) {
        (Some(a), Some(b)) => Some((a.0.min(b.0), a.1.max(b.1))),
        (a, b) => a.or(b),
    }
}

/// What places a row in a cell: its geometry, or the id of its own cell.
enum Place<Geometry, Ids> {
    Geometry(Geometry, Crs),
    Id(Ids),
}

/// The columns [`aggregate`] reads, by the names the file has for them.
struct Columns {
    place: Place<String, String>,
    weight: Option<String>,
    /// One per `--accumulate-attribute` spec.
    accumulate: Vec<String>,
    category: Option<String>,
    /// All of them and the filter's, as ascending indices.
    projection: Vec<usize>,
}

impl Columns {
    fn resolve(
        source: &ConvertSource,
        rollup: CellRollup<'_>,
        filter: Option<&super::filter::BoundFilter>,
        diagnostics: &crate::diagnostics::Diagnostics,
    ) -> Result<Self, ConvertError> {
        let descriptor = source.resolved_schema()?;
        // A cell id leaves the geometry, and so its CRS, unread.
        let place = if let Some(name) = rollup.cell_column {
            let must_be = "a string or 64-bit integer cell id";
            Place::Id(named_column(
                source,
                "--cell-column",
                name,
                CellIds::holds,
                must_be,
            )?)
        } else {
            let input = source.display_name();
            let (crs, assumed) =
                super::convert::crs_from_resolved(descriptor, &input, diagnostics)?;
            if assumed {
                super::convert::warn_assumed_wgs84(source, diagnostics);
            }
            let index = descriptor.geometry_index();
            Place::Geometry(index.ok_or(ConvertError::NoGeometryColumn { input })?, crs)
        };
        let weight = (rollup.weight_column)
            .map(|name| {
                let accepts = DataType::is_integer;
                named_column(source, "--weight-column", name, accepts, "an integer")
            })
            .transpose()?;
        // The rollup columns are checked exactly as `--cluster` checks them.
        let accumulate = check_source_columns(source, rollup)?;
        let check = rollup_options(&*source.file_schema()?, rollup);
        let schema = descriptor.schema();
        let category = super::convert::cluster_category_column(schema, &check);
        let (Place::Geometry(placing, _) | Place::Id(placing)) = place;
        let mut projection: Vec<usize> = std::iter::once(placing)
            .chain(weight)
            .chain(accumulate.iter().copied())
            .chain(category)
            .chain(filter.map_or(&[][..], |f| f.columns()).iter().copied())
            .collect();
        projection.sort_unstable();
        projection.dedup();
        let name = |i: usize| schema.field(i).name().clone();
        Ok(Self {
            place: match place {
                Place::Geometry(index, crs) => Place::Geometry(name(index), crs),
                Place::Id(index) => Place::Id(name(index)),
            },
            weight: weight.map(name),
            accumulate: accumulate.into_iter().map(name).collect(),
            category: category.map(name),
            projection,
        })
    }
}

/// One batch's columns, ready to fold.
struct Rows<'a> {
    batch: &'a RecordBatch,
    /// The geometry column's index, or the ids.
    place: Place<usize, CellIds>,
    weights: Option<Vec<i64>>,
    /// One Float64 column per `--accumulate-attribute` spec.
    values: Vec<ArrayRef>,
    /// Interned category values; empty without `--cluster-categories`.
    categories: Vec<u32>,
    /// The `--filter` verdicts, when there is one.
    keep: Option<Vec<Option<bool>>>,
    /// Which rows the `--bbox` and `--mask` drop; empty without either.
    outside: Vec<bool>,
}

/// The cells of a chunk of rows.
struct Partial {
    /// By [`shard_of`].
    maps: Vec<CellMap>,
    /// Rows no cell could be found for.
    skipped: usize,
    span: ResolutionSpan,
}

impl Rows<'_> {
    /// Fold rows `off..off + len` into cells at `resolutions`.
    fn fold(
        &self,
        (off, len): (usize, usize),
        system: CellSystem,
        resolutions: &[u8],
        rollup: CellRollup<'_>,
        diagnostics: &crate::diagnostics::Diagnostics,
    ) -> Result<Partial, ConvertError> {
        let mut geoms = Vec::new();
        if let Place::Geometry(index, _) = self.place {
            let part = self.batch.column(index).slice(off, len);
            let array = from_arrow_array(part.as_ref(), self.batch.schema().field(index))
                .map_err(|e| crate::GeoParquetReadError::decode("geometry decode", e))?;
            geoms.reserve(len);
            crate::batch_processor::extract_geometries_opt_from_array(
                array.as_ref(),
                &mut geoms,
                diagnostics,
            )?;
        }
        let mut out = Partial {
            maps: (0..SHARDS).map(|_| CellMap::new()).collect(),
            skipped: 0,
            span: None,
        };
        let pct_cell = (rollup.accumulate.iter()).any(|s| s.op == AccumulateOp::PctCell);
        for row in off..off + len {
            if self.keep.as_ref().is_some_and(|k| k[row] != Some(true))
                || self.outside.get(row) == Some(&true)
            {
                continue;
            }
            // What a percentage of the row's own cell is of the one it is in.
            let mut share = 1.0;
            let placed = match &self.place {
                Place::Geometry(_, crs) => geoms[row - off]
                    .as_ref()
                    .and_then(|g| cells_of(system, *crs, g, resolutions)),
                Place::Id(ids) => ids
                    .get(system, row)
                    .map_err(|id| {
                        let system = system.name();
                        bad_ids(rollup, format!("holds {id}, not a cell of {system}"))
                    })?
                    .map(|(id, res)| {
                        out.span = widen(out.span, Some((res, res)));
                        let to = res.min(resolutions[0]);
                        let ancestor = system.parent(id, res, to);
                        if pct_cell {
                            share = system.area_share((id, res), (ancestor, to));
                        }
                        vec![ancestor]
                    }),
            };
            let Some(cells) = placed else {
                out.skipped += 1;
                continue;
            };
            let weight = self.weights.as_ref().map_or(1, |w| w[row]);
            for id in cells {
                let acc = out.maps[shard_of(id)]
                    .entry(id)
                    .or_insert_with(|| CellAcc::new(rollup.accumulate.len()));
                acc.count += weight;
                let specs = self.values.iter().zip(rollup.accumulate);
                for (state, (v, spec)) in acc.aggs.iter_mut().zip(specs) {
                    let v = v.as_primitive::<Float64Type>();
                    // NaN is skipped, as `--cluster` skips it.
                    if v.is_valid(row) && !v.value(row).is_nan() {
                        match spec.op {
                            AccumulateOp::Mean => state.add_mean(v.value(row), weight as u64),
                            AccumulateOp::PctCell => state.add(v.value(row) * share),
                            _ => state.add(v.value(row)),
                        }
                    }
                }
                if let Some(&id) = self.categories.get(row).filter(|_| weight > 0) {
                    acc.cats.add_n(id, weight);
                }
            }
        }
        Ok(out)
    }
}

/// A problem with the values of the `--cell-column`.
fn bad_ids(rollup: CellRollup<'_>, problem: String) -> ConvertError {
    ConvertError::cell_table_column(
        "--cell-column",
        rollup.cell_column.unwrap_or_default(),
        problem,
    )
}

/// What [`aggregate`] reads from an input.
struct Aggregated {
    cells: Cells,
    /// The category slots' labels; the cells' counts are keyed by slot.
    labels: Vec<String>,
    /// The budget the cells are charged to.
    budget: MemoryBudget,
    /// The cells' category heap bytes.
    cat_bytes: u64,
    /// The resolution of a table of cells; `None` for features, or no ids.
    input_resolution: Option<u8>,
}

/// Read `source` once into the cell map at `resolutions`, the rows `gates`
/// keep only. A `--cell-column` row counts in its cell's ancestor at the
/// first of `resolutions`, or in its own cell if that is no finer.
fn aggregate(
    source: &ConvertSource,
    gates: Option<&super::layer_column::Gates>,
    system: CellSystem,
    resolutions: &[u8],
    rollup: CellRollup<'_>,
    read: &ConvertOptions,
    diagnostics: &crate::diagnostics::Diagnostics,
) -> Result<Aggregated, ConvertError> {
    let row_groups = gates.and_then(|g| g.row_groups.as_ref());
    super::convert::prepare_staging(source, row_groups, read);
    let filter = gates.and_then(|g| g.filter.as_ref());
    let (bbox, mask) = (
        gates.and_then(|g| g.bbox.as_ref()),
        gates.and_then(|g| g.mask.as_ref()),
    );
    let columns = Columns::resolve(source, rollup, filter, diagnostics)?;
    let projection = &columns.projection;

    let specs = rollup.accumulate.len();
    let mut budget = MemoryBudget::probe();
    reserve_rolling_stage(
        source,
        row_groups,
        Some(projection),
        &mut budget,
        read.profile,
    )?;
    // A small input is priced as the batches it can fill, not as full ones.
    let total_rows = source.selected_row_count(row_groups)?;
    let tuning = ReadTuning {
        budget,
        batch_size: READ_ROWS.min(usize::try_from(total_rows).unwrap_or(READ_ROWS).max(1)),
        workers: super::convert::resolve_pass_read_workers(ReadPass::Scan, read.read_workers),
        avg_geom_bytes: None,
        footer: footer_price(source, row_groups, projection.iter().copied())?,
        profile: read.profile,
    };
    // Every reader's queue, plus the batch being aggregated.
    let read_ahead = grant_read_ahead(&mut budget, tuning, 1);
    // Checked before the readers start, so a budget too small for the pool
    // fails here. Only as many threads work as a batch has chunks.
    let threads = thread_heap_bytes(tuning.batch_size, rayon::current_num_threads());
    budget.require_allowance(read.profile, MemoryPhase::Scan, threads)?;
    let mut cells = Cells::new();
    let mut interner = GroupInterner::default();
    let (mut rows, mut skipped, mut cat_bytes) = (0usize, 0usize, 0u64);
    let (mut total_weight, mut span) = (0i64, ResolutionSpan::None);
    if gates.is_some() {
        super::stream::stage_for_read(
            source,
            &crate::input_set::ReadPlan {
                batch_size: tuning.batch_size,
                projection: Some(projection),
                row_groups,
            },
            read.profile,
            "cells",
        );
    }
    read_in_order(
        source,
        row_groups,
        Some(projection),
        tuning,
        |batch, _, _| {
            let n = batch.num_rows();
            rows += n;
            // Checked before the batch lands, so a cell map that would outgrow
            // the budget fails here, not by OOM kill: first for the batch's
            // partial maps at worst (a new cell per row, in a table that may be
            // mid-doubling: three slots a row), then, once they are built, for
            // them as they are and the shards they grow.
            let per_row = resolutions.len() as u64 * (3 * cell_bytes(specs) + FIRST_COUNTS_BYTES);
            budget.require_allowance(
                read.profile,
                MemoryPhase::Scan,
                threads
                    + cells.bytes(specs, cat_bytes, &[])
                    + interner.heap_bytes()
                    + n as u64 * per_row,
            )?;
            let bschema = batch.schema();
            let col = |name: &str| bschema.index_of(name).map(|i| batch.column(i).clone());
            let place = match &columns.place {
                Place::Geometry(name, crs) => Place::Geometry(bschema.index_of(name)?, *crs),
                Place::Id(name) => Place::Id(CellIds::new(&col(name)?)?),
            };
            let weights = match (&columns.weight, rollup.weight_column) {
                (Some(name), Some(option)) => Some(
                    read_weights(&col(name)?, &mut total_weight).map_err(|problem| {
                        ConvertError::cell_table_column("--weight-column", option, problem)
                    })?,
                ),
                _ => None,
            };
            // The batch holds the projected columns, in projection order. SQL
            // semantics: a row the filter cannot decide is dropped.
            let keep = filter.map(|f| {
                f.eval_mask(&batch, &|i| {
                    projection
                        .binary_search(&i)
                        .expect("the filter's columns are projected")
                })
            });
            let outside = match place {
                Place::Geometry(index, crs) if bbox.is_some() || mask.is_some() => {
                    super::layer_column::outside_gates(&batch, (index, crs), bbox, mask)?
                }
                _ => Vec::new(),
            };
            let values = (columns.accumulate.iter())
                .map(|name| Ok(arrow_cast::cast(&col(name)?, &DataType::Float64)?))
                .collect::<Result<_, ConvertError>>()?;
            let mut categories: Vec<u32> = Vec::new();
            if let Some(name) = &columns.category {
                interner.extend(col(name)?.as_ref(), &mut categories);
            }
            let batch = Rows {
                batch: &batch,
                place,
                weights,
                values,
                categories,
                keep,
                outside,
            };
            let chunks: Vec<Partial> = (0..n)
                .step_by(CHUNK_ROWS)
                .collect::<Vec<_>>()
                .into_par_iter()
                .map(|off| {
                    let rows = (off, CHUNK_ROWS.min(n - off));
                    batch.fold(rows, system, resolutions, rollup, diagnostics)
                })
                .collect::<Result<_, ConvertError>>()?;
            skipped += chunks.iter().map(|c| c.skipped).sum::<usize>();
            span = chunks.iter().fold(span, |span, c| widen(span, c.span));
            if let Some((coarse, fine)) = span.filter(|(coarse, fine)| coarse != fine) {
                return Err(bad_ids(
                    rollup,
                    format!(
                        "holds cells at resolutions {coarse} and {fine}, but a band rolls up \
                     cells of one resolution"
                    ),
                ));
            }
            if let (Some((input, _)), Some(res)) = (span, rollup.resolution) {
                if res > input {
                    return Err(bad_ids(
                        rollup,
                        format!(
                            "holds cells at resolution {input}, coarser than the band's @{res}"
                        ),
                    ));
                }
            }
            let mut incoming = vec![0usize; SHARDS];
            let mut partial = 0u64;
            for Partial { maps, .. } in &chunks {
                for (s, m) in maps.iter().enumerate() {
                    incoming[s] += m.len();
                    partial += m.capacity() as u64 * cell_bytes(specs)
                        + m.values().map(|c| c.cats.heap_bytes()).sum::<u64>();
                }
            }
            let need = threads
                + cells.bytes(specs, cat_bytes, &incoming)
                + interner.heap_bytes()
                + partial;
            budget.require_allowance(read.profile, MemoryPhase::Scan, need)?;
            cat_bytes += cells.absorb(chunks.into_iter().map(|c| c.maps).collect());
            Ok(ReadFlow::Continue)
        },
    )?;
    budget.release(read_ahead);
    if skipped > 0 {
        use crate::diagnostics::Diagnostic;
        let (count, total) = (skipped, rows);
        match rollup.cell_column {
            // Each band has its own input.
            Some(_) => diagnostics.record_each(Diagnostic::CellIdMissing { count, total }),
            None => diagnostics.once(Diagnostic::UnusableGeometry { count, total }),
        }
    }
    let labels = if columns.category.is_some() {
        let labels = relabel_categories(&mut cells, &interner.into_values());
        cat_bytes = cells.category_bytes();
        labels
    } else {
        Vec::new()
    };
    Ok(Aggregated {
        cells,
        labels,
        budget,
        cat_bytes,
        input_resolution: span.map(|(coarse, _)| coarse),
    })
}

/// The cells at each of `resolutions` that hold `g`'s representative
/// point, `None` when the system cannot place it.
fn cells_of(
    system: CellSystem,
    crs: Crs,
    g: &Geometry<f64>,
    resolutions: &[u8],
) -> Option<Vec<u64>> {
    let (x, y) = representative_point(g)?;
    let (lon, lat) = match crs {
        Crs::Epsg3857 => super::export::webmerc_to_lnglat(x, y),
        _ => (x, y),
    };
    resolutions
        .iter()
        .map(|&res| system.cell(lon, lat, res))
        .collect()
}

/// The point a feature is counted at: its centroid, `None` when it has
/// none or it is not finite.
fn representative_point(g: &Geometry<f64>) -> Option<(f64, f64)> {
    let p = match g {
        Geometry::Point(p) => *p,
        other => other.centroid()?,
    };
    (p.x().is_finite() && p.y().is_finite()).then_some((p.x(), p.y()))
}

/// Re-key every cell's category counts from interned value ids to the
/// ranked category slots of `--cluster-categories`, and return the slot
/// labels.
fn relabel_categories(cells: &mut Cells, values: &[String]) -> Vec<String> {
    let null = GroupInterner::NULL_GROUP;
    let mut freq = vec![0u64; values.len()];
    for acc in cells.0.iter().flat_map(HashMap::values) {
        for &(id, n) in acc.cats.as_slice() {
            if id != null {
                // The weights fit an `i64` once, not once per resolution.
                let freq = &mut freq[id as usize];
                *freq = freq.saturating_add(n as u64);
            }
        }
    }
    let (slot_of, mut labels) = rank_categories(&freq, values, MAX_CLUSTER_CATEGORIES);
    let other = labels.len() as u32;
    let uses_other = cells
        .0
        .par_iter_mut()
        .map(|shard| {
            let mut uses_other = false;
            for acc in shard.values_mut() {
                let mut slots = CategoryCounts::default();
                for &(id, n) in acc.cats.as_slice() {
                    let slot = if id == null {
                        other
                    } else {
                        slot_of[id as usize]
                    };
                    uses_other |= slot == other;
                    slots.add_n(slot, n);
                }
                acc.cats = slots;
            }
            uses_other
        })
        .reduce(|| false, |a, b| a || b);
    if uses_other {
        labels.push(OTHER_CATEGORY.to_string());
    }
    labels
}

/// Rows per written batch: bounds the output buffers to a slice of cells.
const WRITE_ROWS: usize = 65_536;

/// Write one zoom's cells as a GeoParquet table, rows in cell id order.
fn write_table(
    path: &Path,
    system: CellSystem,
    res: u8,
    cells: &Cells,
    rollup: CellRollup<'_>,
    labels: &[String],
) -> Result<(), ConvertError> {
    use super::writer::WriterError;
    let gpq = |e: geoarrow::error::GeoArrowError| WriterError::GeoParquet(e.to_string());
    let geom_type = GeometryType::new(Default::default());
    let mut fields = vec![
        Field::new(rollup.id_name(), DataType::Utf8, false),
        Field::new(rollup.count_name(), DataType::Int64, false),
    ];
    for spec in rollup.accumulate {
        fields.push(Field::new(&spec.column, DataType::Float64, true));
    }
    if let Some(col) = rollup.categories {
        for label in labels {
            fields.push(Field::new(format!("{col}:{label}"), DataType::Int64, true));
        }
    }
    let geom_field = GeometryBuilder::new(geom_type.clone())
        .finish()
        .data_type()
        .to_field("geometry", true);
    fields.push(geom_field);
    let schema = Arc::new(Schema::new(fields));

    let options = GeoParquetWriterOptionsBuilder::default()
        .set_encoding(GeoParquetWriterEncoding::WKB)
        .build();
    let mut encoder = GeoParquetRecordBatchEncoder::try_new(&schema, &options).map_err(gpq)?;
    let (file, pending) = crate::atomic_output::create(path)?;
    let mut writer = tylertoo_io::batch_writer(file, encoder.target_schema(), false)?;

    let mut all: Vec<(u64, &CellAcc)> = cells.at(system, res).collect();
    all.par_sort_unstable_by_key(|c| c.0);
    for chunk in all.chunks(WRITE_ROWS) {
        let ids: Vec<u64> = chunk.iter().map(|c| c.0).collect();
        let rows: Vec<&CellAcc> = chunk.iter().map(|c| c.1).collect();
        let tokens: Vec<String> = ids.par_iter().map(|&id| system.token(id, res)).collect();
        let mut columns: Vec<ArrayRef> = vec![
            Arc::new(StringArray::from(tokens)),
            Arc::new(Int64Array::from_iter_values(rows.iter().map(|c| c.count))),
        ];
        for (i, spec) in rollup.accumulate.iter().enumerate() {
            columns.push(Arc::new(arrow_array::Float64Array::from_iter(
                rows.iter().map(|c| c.aggs[i].finalize(spec.op)),
            )));
        }
        if rollup.categories.is_some() {
            // One pass over the cells' counts, scattered into a column per
            // slot; a zero count is null, as `--cluster-categories` writes it.
            let n = rows.len();
            let mut counts = vec![0i64; labels.len() * n];
            for (r, c) in rows.iter().enumerate() {
                for &(slot, k) in c.cats.as_slice() {
                    counts[slot as usize * n + r] = k;
                }
            }
            let arrays: Vec<ArrayRef> = counts
                .par_chunks(n.max(1))
                .take(labels.len())
                .map(|col| {
                    Arc::new(Int64Array::from_iter(
                        col.iter().map(|&k| (k != 0).then_some(k)),
                    )) as ArrayRef
                })
                .collect();
            columns.extend(arrays);
        }
        let geoms: Vec<Geometry<f64>> = ids
            .par_iter()
            .map(|&id| Geometry::MultiPolygon(system.polygon(id, res)))
            .collect();
        let mut builder = GeometryBuilder::new(geom_type.clone()).with_prefer_multi(false);
        builder.extend_from_iter(geoms.iter().map(Some));
        columns.push(builder.finish().to_array_ref());
        let batch = RecordBatch::try_new(schema.clone(), columns)?;
        writer.write(&encoder.encode_record_batch(&batch).map_err(gpq)?)?;
        // One row group per batch, so the writer buffers one batch at most.
        writer.flush()?;
    }
    writer.append_key_value_metadata(encoder.into_keyvalue().map_err(gpq)?);
    writer.close()?;
    pending.publish()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Cell ids and outlines are the same bits on every platform (#870). A5's
    /// are not: its crate calls std.
    #[test]
    fn cells_are_pinned_to_the_bit() {
        let digest = |system: CellSystem| {
            let mut hash = xxhash_rust::xxh3::Xxh3::new();
            for i in 0..2_000_u32 {
                let lon = f64::from(i * 7919 % 36_000) / 100.0 - 180.0;
                let lat = f64::from(i * 104_729 % 17_000) / 100.0 - 85.0;
                let res = (i % 12) as u8;
                let id = system.cell(lon, lat, res).unwrap();
                hash.update(&id.to_le_bytes());
                for c in system
                    .polygon(id, res)
                    .0
                    .iter()
                    .flat_map(|p| &p.exterior().0)
                {
                    hash.update(&c.x.to_bits().to_le_bytes());
                    hash.update(&c.y.to_bits().to_le_bytes());
                }
            }
            format!("{:#x}", hash.digest())
        };
        assert_eq!(
            [CellSystem::Grid, CellSystem::H3, CellSystem::S2].map(digest),
            [
                "0x2bdffc4892997a86",
                "0x3261c11aa062b115",
                "0x9abc11dff6576ca0"
            ]
        );
    }

    /// Every table entry is the resolution whose average cell area is
    /// nearest, in log ratio, to a 1/64-tile block at the equator.
    #[test]
    fn resolution_tables_follow_the_rule() {
        let sphere = 4.0 * std::f64::consts::PI * 6_371_008.8_f64.powi(2);
        let nearest = |target: f64, areas: &[f64]| {
            (0..areas.len())
                .min_by(|&a, &b| {
                    let d = |i: usize| (areas[i] / target).ln().abs();
                    d(a).total_cmp(&d(b))
                })
                .unwrap() as u8
        };
        let h3: Vec<f64> = (0..=15)
            .map(|r| h3o::Resolution::try_from(r).unwrap().area_m2())
            .collect();
        let s2: Vec<f64> = (0..=30).map(|l| sphere / (6.0 * 4f64.powi(l))).collect();
        let a5: Vec<f64> = (0..=29).map(a5::cell_area).collect();
        for z in 0..=30u8 {
            let side = 40_075_016.686 / 2f64.powi(i32::from(z) + 6);
            let target = side * side;
            assert_eq!(CellSystem::Grid.resolution(z), (z + 6).min(30), "grid z{z}");
            assert_eq!(
                CellSystem::H3.resolution(z),
                nearest(target, &h3),
                "h3 z{z}"
            );
            assert_eq!(
                CellSystem::S2.resolution(z),
                nearest(target, &s2),
                "s2 z{z}"
            );
            assert_eq!(
                CellSystem::A5.resolution(z),
                nearest(target, &a5),
                "a5 z{z}"
            );
        }
    }

    /// A finer zoom never aggregates coarser, so every zoom's cells roll up
    /// from the next finer zoom's.
    #[test]
    fn resolutions_never_coarsen_with_zoom() {
        for system in CellSystem::ALL {
            for z in 1..=30u8 {
                assert!(
                    system.resolution(z) >= system.resolution(z - 1),
                    "{system:?} z{z}"
                );
            }
        }
    }

    #[test]
    fn names_round_trip() {
        for system in CellSystem::ALL {
            assert_eq!(CellSystem::from_name(system.name()), Some(system));
        }
        assert_eq!(CellSystem::from_name("H3"), None);
        assert_eq!(CellSystem::from_name("hex"), None);
    }

    /// A nesting system's parent by id holds the point.
    #[test]
    fn parents_contain_their_children() {
        let pts = [
            (-73.98, 40.75),
            (2.35, 48.86),
            (179.99, -16.5),
            (-0.0001, 0.0001),
        ];
        for system in CellSystem::ALL.into_iter().filter(|s| s.nests()) {
            for &(lon, lat) in &pts {
                let fine = system.resolution(14);
                let coarse = system.resolution(3);
                let id = system.cell(lon, lat, fine).unwrap();
                let parent = system.parent(id, fine, coarse);
                assert_eq!(parent, system.cell(lon, lat, coarse).unwrap(), "{system:?}");
            }
        }
    }

    #[test]
    fn unplaceable_points_have_no_cell() {
        for system in CellSystem::ALL {
            for (lon, lat) in [(f64::NAN, 0.0), (0.0, f64::INFINITY), (0.0, 91.0)] {
                assert_eq!(system.cell(lon, lat, 5), None, "{system:?}");
            }
            // Just past the antimeridian wraps in rather than vanishing.
            assert!(system.cell(180.000_000_1, 10.0, 5).is_some(), "{system:?}");
        }
    }

    /// Cell outlines are closed, inside the lon/lat extent, and contain the
    /// point that made them, across the antimeridian and at the poles.
    #[test]
    fn polygons_contain_their_point_everywhere() {
        use geo::{Area, Contains, Point};
        let pts = [
            (-73.98, 40.75),
            (179.99, -16.5),
            (-179.99, 65.0),
            (10.0, 89.9),
            (-150.0, -89.9),
            (0.0, 0.0),
        ];
        for system in CellSystem::ALL {
            for z in [0u8, 2, 7, 12] {
                for &(lon, lat) in &pts {
                    let res = system.resolution(z);
                    let id = system.cell(lon, lat, res).unwrap();
                    let poly = system.polygon(id, res);
                    assert!(poly.unsigned_area() > 0.0, "{system:?} z{z} ({lon},{lat})");
                    for p in &poly.0 {
                        assert!(p.exterior().is_closed());
                        for c in p.exterior().coords() {
                            assert!((-180.0..=180.0).contains(&c.x), "{system:?} {c:?}");
                            assert!((-90.0..=90.0).contains(&c.y), "{system:?} {c:?}");
                        }
                    }
                    // The grid clamps latitude to Web Mercator's extent.
                    if system == CellSystem::Grid && lat.abs() > 85.0 {
                        continue;
                    }
                    // Straight lon/lat edges stand in for great circles, so
                    // test a point nudged toward the cell's center.
                    let part = poly
                        .0
                        .iter()
                        .find(|p| {
                            let r = geo::BoundingRect::bounding_rect(*p).unwrap();
                            r.min().x <= lon && lon <= r.max().x
                        })
                        .unwrap();
                    let c = part.centroid().unwrap();
                    let probe = Point::new(lon + (c.x() - lon) * 1e-3, lat + (c.y() - lat) * 1e-3);
                    assert!(
                        poly.contains(&probe),
                        "{system:?} z{z} ({lon},{lat}) {poly:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn partial_cells_merge_in_any_order() {
        let mut a = CellAcc::new(1);
        a.count = 2;
        a.aggs[0].add(1.0);
        a.aggs[0].add(5.0);
        a.cats.add(0);
        a.cats.add(1);
        let mut b = CellAcc::new(1);
        b.count = 1;
        b.aggs[0].add(3.0);
        b.cats.add(1);
        let mut ab = a.clone();
        ab.merge(&b);
        let mut ba = b.clone();
        ba.merge(&a);
        assert_eq!(ab.count, 3);
        assert_eq!(ab.cats, ba.cats);
        for op in [
            super::super::cluster::AccumulateOp::Sum,
            super::super::cluster::AccumulateOp::Mean,
            super::super::cluster::AccumulateOp::Min,
            super::super::cluster::AccumulateOp::Max,
        ] {
            assert_eq!(ab.aggs[0].finalize(op), ba.aggs[0].finalize(op));
        }
        assert_eq!(
            ab.aggs[0].finalize(super::super::cluster::AccumulateOp::Mean),
            Some(3.0)
        );
    }

    /// At every zoom of a band, each feature counts in the cell that holds
    /// its point, for every system: H3 and A5 parents do not contain their
    /// children, so a coarse cell cannot be a rollup of fine ones there.
    #[test]
    fn every_zoom_counts_each_point_in_the_cell_that_holds_it() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("pts.parquet");
        // A 60x60 lattice over 6 degrees: plenty of points near coarse edges.
        let pts: Vec<(f64, f64)> = (0..3600)
            .map(|i| (-56.0 + (i % 60) as f64 * 0.1, -13.0 + (i / 60) as f64 * 0.1))
            .collect();
        let geoms: Vec<Option<Geometry<f64>>> = pts
            .iter()
            .map(|&(x, y)| Some(Geometry::Point(geo::Point::new(x, y))))
            .collect();
        crate::overview::testutil::write_input(&src, &geoms, false, None);
        let rollup = CellRollup {
            accumulate: &[],
            categories: None,
            ..Default::default()
        };
        let (lo, hi) = (0u8, 7u8);
        for system in CellSystem::ALL {
            let tables: Vec<_> = (lo..=hi)
                .map(|z| dir.path().join(format!("{}-{z}.parquet", system.name())))
                .collect();
            let paths: Vec<&Path> = tables.iter().map(|t| t.as_path()).collect();
            write_cell_tables(
                &ConvertSource::resolve_path(&src).unwrap(),
                None,
                system,
                (lo, hi),
                rollup,
                &paths,
                &ConvertOptions::default(),
                &crate::diagnostics::Diagnostics::default(),
            )
            .unwrap();
            for (z, table) in (lo..=hi).zip(&tables) {
                let res = system.resolution(z);
                let mut want: HashMap<String, i64> = HashMap::new();
                for &(lon, lat) in &pts {
                    let id = system.cell(lon, lat, res).unwrap();
                    *want.entry(system.token(id, res)).or_default() += 1;
                }
                let source = ConvertSource::resolve_path(table).unwrap();
                let plan = crate::input_set::ReadPlan {
                    batch_size: 1 << 20,
                    projection: None,
                    row_groups: None,
                };
                let mut got: HashMap<String, i64> = HashMap::new();
                for batch in source.open_stream(&plan).unwrap() {
                    let batch = batch.unwrap();
                    let col =
                        |name: &str| batch.column(batch.schema().index_of(name).unwrap()).clone();
                    let counts = col(POINT_COUNT_COLUMN);
                    let counts = counts.as_primitive::<arrow_array::types::Int64Type>();
                    for (t, n) in col(CELL_COLUMN).as_string::<i32>().iter().zip(counts) {
                        got.insert(t.unwrap().to_string(), n.unwrap());
                    }
                }
                assert_eq!(got, want, "{system:?} z{z}");
            }
        }
    }

    /// A table longer than one written batch keeps every cell, once, in
    /// cell id order.
    #[test]
    fn tables_span_several_batches() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("pts.parquet");
        let n = WRITE_ROWS + 4_464;
        let geoms: Vec<Option<Geometry<f64>>> = (0..n)
            .map(|i| {
                let (x, y) = ((i % 300) as f64 * 0.01, (i / 300) as f64 * 0.01);
                Some(Geometry::Point(geo::Point::new(x, y)))
            })
            .collect();
        crate::overview::testutil::write_input(&src, &geoms, false, None);
        let table = dir.path().join("z12.parquet");
        let rollup = CellRollup {
            accumulate: &[],
            categories: None,
            ..Default::default()
        };
        let diagnostics = crate::diagnostics::Diagnostics::default();
        write_cell_tables(
            &ConvertSource::resolve_path(&src).unwrap(),
            None,
            CellSystem::Grid,
            (12, 12),
            rollup,
            &[&table],
            &ConvertOptions::default(),
            &diagnostics,
        )
        .unwrap();
        let source = ConvertSource::resolve_path(&table).unwrap();
        let plan = crate::input_set::ReadPlan {
            batch_size: 1 << 20,
            projection: None,
            row_groups: None,
        };
        let mut cells: Vec<(u64, u64)> = Vec::new();
        let mut total = 0i64;
        for batch in source.open_stream(&plan).unwrap() {
            let batch = batch.unwrap();
            let col = |name: &str| batch.column(batch.schema().index_of(name).unwrap()).clone();
            let tokens = col(CELL_COLUMN);
            for t in tokens.as_string::<i32>().iter().flatten() {
                let mut parts = t.split('/').skip(1).map(|v| v.parse::<u64>().unwrap());
                cells.push((parts.next().unwrap(), parts.next().unwrap()));
            }
            total += col(POINT_COUNT_COLUMN)
                .as_primitive::<arrow_array::types::Int64Type>()
                .iter()
                .flatten()
                .sum::<i64>();
        }
        assert_eq!(total, n as i64);
        assert_eq!(
            cells.len(),
            n,
            "0.01° apart, every point has its own z12 cell"
        );
        assert!(
            cells.windows(2).all(|w| w[0] < w[1]),
            "rows in cell id order"
        );
        let groups = source.num_row_groups_total().unwrap();
        assert_eq!(groups, 2, "one row group per written batch");
    }

    /// A float sum adds up the same way on any number of cores, even where
    /// the order of additions decides the result.
    #[test]
    fn sums_do_not_depend_on_core_count() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("pts.parquet");
        let n = 3 * READ_ROWS;
        let geoms = vec![Some(Geometry::Point(geo::Point::new(1.0, 1.0))); n];
        let mut values = vec![0.0; n];
        // Chunked by core count, 1 core sums these to 1 and 16 cores to 0.
        for (row, v) in [
            (0, 1e16),
            (READ_ROWS / 64, -1e16),
            (READ_ROWS / 64 + 1, 1.0),
        ] {
            values[row] = v;
        }
        crate::overview::testutil::write_input_with_f64(&src, &geoms, "v", &values);
        let spec = [AccumulateSpec::new(
            "v",
            super::super::cluster::AccumulateOp::Sum,
        )];
        let rollup = CellRollup {
            accumulate: &spec,
            categories: None,
            ..Default::default()
        };
        let sum_on = |threads: usize| {
            let table = dir.path().join(format!("t{threads}.parquet"));
            let pool = rayon::ThreadPoolBuilder::new()
                .num_threads(threads)
                .build()
                .unwrap();
            let diagnostics = crate::diagnostics::Diagnostics::default();
            pool.install(|| {
                write_cell_tables(
                    &ConvertSource::resolve_path(&src).unwrap(),
                    None,
                    CellSystem::S2,
                    (3, 3),
                    rollup,
                    &[&table],
                    &ConvertOptions::default(),
                    &diagnostics,
                )
            })
            .unwrap();
            std::fs::read(&table).unwrap()
        };
        assert_eq!(sum_on(1), sum_on(16));
    }

    /// A cell table drops the input's other columns, so one named like a
    /// category count column (`name:legacy` beside `name`) is no collision.
    #[test]
    fn unrelated_category_named_columns_are_allowed() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("pts.parquet");
        let geoms = vec![Some(Geometry::Point(geo::Point::new(1.0, 1.0))); 3];
        crate::overview::testutil::write_input(&src, &geoms, false, Some("name:legacy"));
        let table = dir.path().join("t.parquet");
        let rollup = CellRollup {
            accumulate: &[],
            categories: Some("name"),
            ..Default::default()
        };
        let diagnostics = crate::diagnostics::Diagnostics::default();
        let read = ConvertOptions::default();
        write_cell_tables(
            &ConvertSource::resolve_path(&src).unwrap(),
            None,
            CellSystem::S2,
            (3, 3),
            rollup,
            &[&table],
            &read,
            &diagnostics,
        )
        .unwrap();
    }

    /// Category counts are priced by what they allocate: a first count
    /// takes four 16-byte `(u32, i64)` slots, and the tracked total matches
    /// a recount after batches merge.
    #[test]
    fn category_bytes_are_priced_by_capacity() {
        let mut one = CategoryCounts::default();
        one.add(7);
        assert_eq!(one.heap_bytes(), FIRST_COUNTS_BYTES);
        assert_eq!(FIRST_COUNTS_BYTES, 64);
        for slot in 0..5 {
            one.add(slot);
        }
        assert_eq!(
            one.heap_bytes(),
            8 * 16,
            "six pairs grow the Vec to eight slots"
        );

        let part = |ids: &[u64], slot: u32| {
            let mut maps: Vec<CellMap> = (0..SHARDS).map(|_| CellMap::new()).collect();
            for &id in ids {
                let acc = maps[shard_of(id)]
                    .entry(id)
                    .or_insert_with(|| CellAcc::new(0));
                acc.count += 1;
                acc.cats.add(slot);
            }
            maps
        };
        let mut cells = Cells::new();
        let tracked = cells.absorb(vec![part(&[1, 2, 3], 0), part(&[2, 3, 4], 1)]);
        assert_eq!(tracked, cells.category_bytes());
        assert_eq!(tracked, 4 * FIRST_COUNTS_BYTES);

        // Ten new cells in an empty shard: it grows to hold them, old and
        // doubled table at once, and each brings its first counts; all of
        // it resident at the measured allocator overhead.
        let empty = Cells::new();
        assert_eq!(
            empty.bytes(0, 0, &[10]),
            RSS_PER_PRICED_BYTE * (20 * cell_bytes(0) + 10 * FIRST_COUNTS_BYTES)
        );

        // A full shard grows even when the others have room to spare.
        let mut uneven = Cells::new();
        uneven.0[1] = CellMap::with_capacity(4096);
        let mut id = 0u64;
        while uneven.0[0].len() < uneven.0[0].capacity().max(1) {
            uneven.0[0].insert(id, CellAcc::new(0));
            id += 1;
        }
        let cap0 = uneven.0[0].capacity() as u64;
        let still = uneven.bytes(0, 0, &[]);
        let grown = uneven.bytes(0, 0, &[1]);
        assert!(
            grown - still >= 2 * cap0 * cell_bytes(0),
            "{still} -> {grown}"
        );
    }

    /// A small input is priced for the threads it can keep busy, not the
    /// whole pool.
    #[test]
    fn thread_heaps_follow_the_chunks() {
        assert_eq!(thread_heap_bytes(1, 64), THREAD_HEAP_BYTES);
        assert_eq!(thread_heap_bytes(3 * CHUNK_ROWS, 64), 3 * THREAD_HEAP_BYTES);
        assert_eq!(thread_heap_bytes(READ_ROWS, 8), 8 * THREAD_HEAP_BYTES);
    }

    /// A parquet file of `columns`, with no geometry and no `geo` metadata.
    fn write_table_of(path: &Path, columns: Vec<(&str, ArrayRef)>) {
        let batch = RecordBatch::try_from_iter_with_nullable(
            columns
                .into_iter()
                .map(|(name, column)| (name, column, true)),
        )
        .unwrap();
        let file = std::fs::File::create(path).unwrap();
        let mut writer = tylertoo_io::batch_writer(file, batch.schema(), false).unwrap();
        writer.write(&batch).unwrap();
        writer.close().unwrap();
    }

    fn spec(column: &str, op: AccumulateOp) -> AccumulateSpec {
        AccumulateSpec::new(column, op)
    }

    /// A cell table's rows: token to count and rollups.
    type Table = std::collections::BTreeMap<String, (i64, Vec<Option<f64>>)>;

    /// Roll `src` up over `zooms`: each zoom's rows, and the diagnostics.
    fn roll(
        src: &Path,
        system: CellSystem,
        zooms: (u8, u8),
        rollup: CellRollup<'_>,
    ) -> Result<(Vec<Table>, Vec<crate::Diagnostic>), ConvertError> {
        let dir = tempfile::tempdir().unwrap();
        let tables: Vec<_> = (zooms.0..=zooms.1)
            .map(|z| dir.path().join(format!("{z}.parquet")))
            .collect();
        let paths: Vec<&Path> = tables.iter().map(|t| t.as_path()).collect();
        let diagnostics = crate::diagnostics::Diagnostics::default();
        write_cell_tables(
            &ConvertSource::resolve_path(src).unwrap(),
            None,
            system,
            zooms,
            rollup,
            &paths,
            &ConvertOptions::default(),
            &diagnostics,
        )?;
        let read = |path: &std::path::PathBuf| {
            let mut rows = Table::new();
            let source = ConvertSource::resolve_path(path).unwrap();
            let plan = crate::input_set::ReadPlan {
                batch_size: 1 << 20,
                projection: None,
                row_groups: None,
            };
            for batch in source.open_stream(&plan).unwrap() {
                let batch = batch.unwrap();
                let schema = batch.schema();
                let col = |name: &str| batch.column(schema.index_of(name).unwrap()).clone();
                let (ids, counts) = (col(rollup.id_name()), col(rollup.count_name()));
                let values: Vec<_> = (rollup.accumulate.iter()).map(|s| col(&s.column)).collect();
                for row in 0..batch.num_rows() {
                    let values = values.iter().map(|v| {
                        let v = v.as_primitive::<Float64Type>();
                        v.is_valid(row).then(|| v.value(row))
                    });
                    let of = (
                        counts.as_primitive::<Int64Type>().value(row),
                        values.collect(),
                    );
                    let id = ids.as_string::<i32>().value(row).to_string();
                    assert_eq!(rows.insert(id, of), None, "a cell has one row");
                }
            }
            rows
        };
        Ok((tables.iter().map(read).collect(), diagnostics.snapshot()))
    }

    /// #945: `@RES` draws one resolution at every zoom, of features and of
    /// cells, but never one the input's cells cannot be split into.
    #[test]
    fn a_fixed_resolution_draws_at_every_zoom() {
        let dir = tempfile::tempdir().unwrap();
        let (raw, src) = (dir.path().join("raw.parquet"), dir.path().join("c.parquet"));
        let points: Vec<(f64, f64)> = (0..60)
            .map(|i| (f64::from(i) * 0.37, f64::from(i % 7) * 0.9))
            .collect();
        let geoms: Vec<_> = (points.iter())
            .map(|&p| Some(Geometry::Point(p.into())))
            .collect();
        crate::overview::testutil::write_input(&raw, &geoms, false, None);
        for system in CellSystem::ALL {
            let at = |res| {
                let token =
                    |&(x, y): &(f64, f64)| system.token(system.cell(x, y, res).unwrap(), res);
                points.iter().map(token).collect::<Vec<_>>()
            };
            let fixed = |resolution| CellRollup {
                resolution: Some(resolution),
                ..Default::default()
            };
            let mut want = Table::new();
            for id in at(4) {
                want.entry(id).or_default().0 += 1;
            }
            let (rows, _) = roll(&raw, system, (0, 9), fixed(4)).unwrap();
            assert!(rows.iter().all(|r| *r == want), "{system:?}");

            let ids: ArrayRef = Arc::new(StringArray::from(at(6)));
            write_table_of(
                &src,
                vec![("h3_cell", ids), ("count", ints(&[Some(1); 60]))],
            );
            let same = roll(&src, system, (3, 5), with_resolution(6)).unwrap().0;
            assert_eq!(
                same[0].len(),
                at(6).iter().collect::<std::collections::HashSet<_>>().len()
            );
            assert!(same.iter().all(|r| *r == same[0]));
            assert_eq!(
                roll(&src, system, (0, 1), with_resolution(0)).unwrap().0[0]
                    .values()
                    .map(|c| c.0)
                    .sum::<i64>(),
                60
            );
            let err = roll(&src, system, (0, 1), with_resolution(7))
                .unwrap_err()
                .to_string();
            assert!(
                err.contains("at resolution 6, coarser than the band's @7"),
                "{err}"
            );
        }
    }

    fn with_resolution(resolution: u8) -> CellRollup<'static> {
        CellRollup {
            resolution: Some(resolution),
            ..BY_ID
        }
    }

    const BY_ID: CellRollup<'static> = CellRollup {
        resolution: None,
        accumulate: &[],
        categories: None,
        cell_column: Some("h3_cell"),
        weight_column: Some("count"),
    };

    fn strings(values: &[Option<&str>]) -> ArrayRef {
        Arc::new(StringArray::from(values.to_vec()))
    }

    fn ints(values: &[Option<i64>]) -> ArrayRef {
        Arc::new(Int64Array::from(values.to_vec()))
    }

    /// #945: a cell rolls up to its parent by id, also where the cell that
    /// holds its centroid is another one, and without a geometry column.
    #[test]
    fn a_cell_rolls_up_to_its_lineage_parent() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("cells.parquet");
        let (zoom, coarse) = (4, CellSystem::H3.resolution(4));
        let parent = h3o::LatLng::new(40.75, -73.98)
            .unwrap()
            .to_cell(h3o::Resolution::try_from(coarse).unwrap());
        let fine = h3o::Resolution::try_from(coarse + 2).unwrap();
        let stray = parent
            .children(fine)
            .find(|c| h3o::LatLng::from(*c).to_cell(parent.resolution()) != parent)
            .expect("an H3 parent does not hold all of its children");
        let id = stray.to_string();
        write_table_of(
            &src,
            vec![
                ("h3_cell", strings(&[Some(&id)])),
                ("count", ints(&[Some(40)])),
            ],
        );
        let (rows, diagnostics) = roll(&src, CellSystem::H3, (zoom, zoom), BY_ID).unwrap();
        assert_eq!(
            rows[0],
            Table::from([(parent.to_string(), (40, Vec::new()))])
        );
        assert!(diagnostics.is_empty(), "{diagnostics:?}");
    }

    /// #945: only the mean and the count are weighted. A weight of 0 or null
    /// takes its row out of those two alone.
    #[test]
    fn weights_apply_to_the_count_and_the_mean() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("cells.parquet");
        let run = |weights: &[Option<i64>], values: &[Option<f64>]| {
            let id = CellSystem::H3.cell(2.35, 48.86, 9).unwrap();
            let ids: ArrayRef = Arc::new(UInt64Array::from(vec![id; values.len()]));
            let column = || Arc::new(arrow_array::Float64Array::from(values.to_vec())) as ArrayRef;
            write_table_of(
                &src,
                vec![
                    ("h3_cell", ids),
                    ("count", ints(weights)),
                    ("sum_x", column()),
                    ("avg_x", column()),
                    ("min_x", column()),
                    ("max_x", column()),
                ],
            );
            let accumulate = [
                spec("sum_x", AccumulateOp::Sum),
                spec("avg_x", AccumulateOp::Mean),
                spec("min_x", AccumulateOp::Min),
                spec("max_x", AccumulateOp::Max),
            ];
            let rollup = CellRollup {
                accumulate: &accumulate,
                ..BY_ID
            };
            let (rows, _) = roll(&src, CellSystem::H3, (2, 2), rollup).unwrap();
            rows[0].values().next().unwrap().clone()
        };
        assert_eq!(
            run(&[Some(1), Some(3), Some(9)], &[Some(2.0), Some(6.0), None]),
            (13, vec![Some(8.0), Some(5.0), Some(2.0), Some(6.0)]),
            "a null mean brings no weight"
        );
        assert_eq!(
            run(&[Some(0), None], &[Some(2.0), Some(6.0)]),
            (0, vec![Some(8.0), None, Some(2.0), Some(6.0)]),
        );
    }

    /// #945: `pct_cell` is the percentage that the covered area of the cells
    /// is of their parent's area, not a mean of their percentages.
    #[test]
    fn pct_cell_is_the_covered_share_of_the_parent() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("cells.parquet");
        let pct = [spec("pct_x", AccumulateOp::PctCell)];
        let rollup = CellRollup {
            accumulate: &pct,
            weight_column: None,
            ..BY_ID
        };
        let area = |system, id, res| match system {
            CellSystem::H3 => h3o::CellIndex::try_from(id).unwrap().area_m2(),
            _ => a5::cell_area(i32::from(res)),
        };
        for system in [CellSystem::H3, CellSystem::A5] {
            let ids: Vec<u64> = (0..80)
                .map(|i| {
                    system
                        .cell(f64::from(i) * 0.4, f64::from(i % 9), 6)
                        .unwrap()
                })
                .collect();
            let covered = |i: usize| (i % 5 != 0).then_some((i % 7) as f64 * 1e6);
            let shares = ids.iter().enumerate();
            let shares = shares.map(|(i, &id)| Some(100.0 * covered(i)? / area(system, id, 6)));
            write_table_of(
                &src,
                vec![
                    ("h3_cell", Arc::new(UInt64Array::from(ids.clone()))),
                    (
                        "pct_x",
                        Arc::new(arrow_array::Float64Array::from_iter(shares)),
                    ),
                ],
            );
            let (rows, _) = roll(&src, system, (0, 9), rollup).unwrap();
            for (z, rows) in (0..).zip(rows) {
                let res = system.resolution(z).min(6);
                let mut want = std::collections::BTreeMap::<String, Option<f64>>::new();
                for (i, &id) in ids.iter().enumerate() {
                    let parent = system.parent(id, 6, res);
                    let share = covered(i).map(|a| 100.0 * a / area(system, parent, res));
                    let sum = want.entry(system.token(parent, res)).or_default();
                    *sum = match (*sum, share) {
                        (Some(a), Some(b)) => Some(a + b),
                        (a, b) => a.or(b),
                    };
                }
                assert!(rows.keys().eq(want.keys()));
                for (got, want) in rows.values().map(|c| c.1[0]).zip(want.values()) {
                    let close = |(a, b): (f64, f64)| (a - b).abs() <= 1e-9 * b.abs();
                    assert_eq!(got.is_some(), want.is_some());
                    assert!(
                        got.zip(*want).is_none_or(close),
                        "{system:?} z{z}: {got:?} {want:?}"
                    );
                }
            }
        }
        assert!(check_rollup_columns(rollup).is_ok());
        let of_features = CellRollup {
            cell_column: None,
            ..rollup
        };
        assert!(check_rollup_columns(of_features).is_err());
    }

    /// #945: a cell drawn as it came keeps its values to the bit, and equal
    /// means stay equal.
    #[test]
    fn a_cell_at_its_own_resolution_keeps_its_values() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("cells.parquet");
        let values = |i: u32| (100.0 - f64::from(i % 7) * 0.1, f64::from(i % 401) * 0.1);
        for system in [CellSystem::H3, CellSystem::A5] {
            let ids: Vec<u64> = (0..900)
                .map(|i| (f64::from(i % 30) * 5.0, f64::from(i / 30) * 2.0))
                .map(|(lon, lat)| system.cell(lon, lat, 6).unwrap())
                .collect();
            let of = |f: &dyn Fn(u32) -> f64| -> ArrayRef {
                Arc::new(arrow_array::Float64Array::from_iter_values((0..900).map(f)))
            };
            let weights = Int64Array::from_iter_values((0..900).map(|i| 1 + i * 37 % 1009));
            write_table_of(
                &src,
                vec![
                    ("h3_cell", Arc::new(UInt64Array::from(ids.clone()))),
                    ("count", Arc::new(weights)),
                    ("pct_x", of(&|i| values(i).0)),
                    ("avg_x", of(&|i| values(i).1)),
                    ("flat", of(&|_| 21.4)),
                ],
            );
            let accumulate = [
                spec("pct_x", AccumulateOp::PctCell),
                spec("avg_x", AccumulateOp::Mean),
                spec("flat", AccumulateOp::Mean),
            ];
            let rollup = CellRollup {
                accumulate: &accumulate,
                ..BY_ID
            };
            let (rows, _) = roll(&src, system, (0, 14), rollup).unwrap();
            assert!(rows
                .iter()
                .flat_map(|r| r.values())
                .all(|c| c.1[2] == Some(21.4)));
            for (i, id) in (0..).zip(&ids) {
                let got = &rows[14][&system.token(*id, 6)].1;
                let (pct, avg) = values(i);
                assert_eq!(got[..2], [Some(pct), Some(avg)], "{system:?}");
            }
        }
    }

    /// #945: category counts and their ranking follow the weights, and a row
    /// that stands for no feature counts nowhere.
    #[test]
    fn weights_apply_to_category_counts() {
        let dir = tempfile::tempdir().unwrap();
        let (src, table) = (
            dir.path().join("cells.parquet"),
            dir.path().join("t.parquet"),
        );
        let id = format!("{:x}", CellSystem::H3.cell(2.35, 48.86, 5).unwrap());
        let of = |kinds: &[Option<&str>], weights: &[Option<i64>]| {
            write_table_of(
                &src,
                vec![
                    ("h3_cell", strings(&vec![Some(id.as_str()); kinds.len()])),
                    ("count", ints(weights)),
                    ("kind", strings(kinds)),
                ],
            );
            let rollup = CellRollup {
                categories: Some("kind"),
                ..BY_ID
            };
            write_cell_tables(
                &ConvertSource::resolve_path(&src).unwrap(),
                None,
                CellSystem::H3,
                (0, 0),
                rollup,
                &[&table],
                &ConvertOptions::default(),
                &Default::default(),
            )
            .unwrap();
            let plan = crate::input_set::ReadPlan {
                batch_size: 8,
                projection: None,
                row_groups: None,
            };
            let source = ConvertSource::resolve_path(&table).unwrap();
            let batch = source.open_stream(&plan).unwrap().next().unwrap().unwrap();
            let schema = batch.schema();
            (schema.fields().iter().zip(batch.columns()))
                .filter(|(field, _)| field.name().starts_with("kind:"))
                .map(|(field, c)| {
                    let count = c.as_primitive::<Int64Type>().value(0);
                    (field.name().clone(), count)
                })
                .collect::<Vec<_>>()
        };
        let kinds = [Some("a"), Some("a"), Some("b"), Some("c"), Some("d")];
        assert_eq!(
            of(&kinds, &[Some(1), Some(2), Some(40), Some(0), None]),
            [("kind:b".to_string(), 40), ("kind:a".to_string(), 3)]
        );
    }

    /// #945: features count once at each resolution an H3 band draws, so the
    /// ranking adds up more than the largest total weight.
    #[test]
    fn the_largest_weight_ranks_at_several_resolutions() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("pts.parquet");
        let geoms = [Some(Geometry::Point(geo::Point::new(1.0, 1.0)))];
        crate::overview::testutil::write_input_columns(
            &src,
            &geoms,
            false,
            vec![
                (
                    Field::new("kind", DataType::Utf8, true),
                    strings(&[Some("a")]),
                ),
                (
                    Field::new("count", DataType::Int64, true),
                    ints(&[Some(i64::MAX)]),
                ),
            ],
        );
        let rollup = CellRollup {
            categories: Some("kind"),
            weight_column: Some("count"),
            ..Default::default()
        };
        let (rows, _) = roll(&src, CellSystem::H3, (0, 6), rollup).unwrap();
        for rows in rows {
            assert_eq!(rows.values().next().unwrap().0, i64::MAX);
        }
    }

    /// #945: raw features take a weight too, and keep the default id name.
    #[test]
    fn weights_apply_to_features_placed_by_centroid() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("pts.parquet");
        let geoms = vec![Some(Geometry::Point(geo::Point::new(1.0, 1.0))); 2];
        let weights = ints(&[Some(40), Some(2)]);
        crate::overview::testutil::write_input_with_column(&src, &geoms, "count", weights, None);
        let rollup = CellRollup {
            weight_column: Some("count"),
            categories: None,
            ..Default::default()
        };
        for system in CellSystem::ALL {
            let (rows, _) = roll(&src, system, (3, 3), rollup).unwrap();
            let res = system.resolution(3);
            let id = system.token(system.cell(1.0, 1.0, res).unwrap(), res);
            assert_eq!(rows[0], Table::from([(id, (42, Vec::new()))]), "{system:?}");
        }
    }

    /// #945: what a table of cells cannot hold is refused by name, never
    /// dropped or wrapped.
    #[test]
    fn bad_ids_and_weights_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("cells.parquet");
        let h3 = |res| CellSystem::H3.cell(2.35, 48.86, res).unwrap();
        let (at5, at6) = (format!("{:x}", h3(5)), format!("{:x}", h3(6)));
        let one = ints(&[Some(1)]);
        let fails = |ids: ArrayRef, weights: ArrayRef, system: CellSystem, want: &str| {
            write_table_of(&src, vec![("h3_cell", ids), ("count", weights)]);
            let err = roll(&src, system, (0, 1), BY_ID).unwrap_err();
            assert_eq!(crate::error::Classify::kind(&err), crate::ErrorKind::Input);
            assert!(err.to_string().contains(want), "{want}: {err}");
        };
        let h3_int: ArrayRef = Arc::new(UInt64Array::from(vec![h3(5)]));
        // Not S2: an H3 integer is also the id of a real S2 leaf cell.
        for system in [CellSystem::A5, CellSystem::Grid] {
            let want = format!("not a cell of {}", system.name());
            fails(h3_int.clone(), one.clone(), system, &want);
        }
        for (system, ids) in [
            (CellSystem::H3, vec!["zz", "", "0"]),
            (CellSystem::S2, vec!["", "X", "00000000000000001", "0"]),
            (CellSystem::A5, vec!["", "0", "ffffffffffffffff"]),
            (
                CellSystem::Grid,
                vec![
                    "3/8/0", "3/0/8", "31/0/0", "3/1", "3/1/1/1", "255/0/0", "3/-1/0",
                ],
            ),
        ] {
            for id in ids {
                fails(strings(&[Some(id)]), one.clone(), system, "not a cell of");
            }
        }
        fails(
            strings(&[Some("8")]),
            one.clone(),
            CellSystem::S2,
            "not a cell of s2",
        );
        fails(
            ints(&[Some(i64::MIN)]),
            one.clone(),
            CellSystem::S2,
            "not a cell of s2",
        );
        let signed = format!("+{at5}");
        fails(
            strings(&[Some(&signed)]),
            one.clone(),
            CellSystem::H3,
            "not a cell of h3",
        );
        fails(
            strings(&[Some("+3/1/1")]),
            one.clone(),
            CellSystem::Grid,
            "not a cell of grid",
        );
        fails(
            ints(&[Some(-1)]),
            one.clone(),
            CellSystem::A5,
            "holds -1, not",
        );
        let two = strings(&[Some(&at5), Some(&at6)]);
        fails(
            two,
            ints(&[Some(1), Some(1)]),
            CellSystem::H3,
            "resolutions 5 and 6",
        );
        let id = || strings(&[Some(&at5)]);
        fails(
            id(),
            ints(&[Some(-1)]),
            CellSystem::H3,
            "cannot be negative",
        );
        fails(id(), id(), CellSystem::H3, "must be an integer");
        fails(one.clone(), one, CellSystem::H3, "holds 1, not a cell");
        let past: ArrayRef = Arc::new(UInt64Array::from(vec![u64::MAX]));
        fails(id(), past, CellSystem::H3, "past the 64-bit range");
        fails(
            strings(&[Some(&at5), Some(&at5)]),
            ints(&[Some(i64::MAX), Some(1)]),
            CellSystem::H3,
            "adds up past the 64-bit range",
        );
        write_table_of(&src, vec![("other", id())]);
        let err = roll(&src, CellSystem::H3, (0, 1), BY_ID).unwrap_err();
        assert_eq!(
            err.to_string(),
            "--cell-column \"h3_cell\" is not in the input schema"
        );
    }

    /// #945: a row with no id, as gpio's `unassigned` bucket, is counted out
    /// loud; a table of nothing else gives no cells.
    #[test]
    fn rows_without_an_id_are_skipped_and_counted() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("cells.parquet");
        let id = format!("{:x}", CellSystem::H3.cell(2.35, 48.86, 5).unwrap());
        for (ids, cells, skipped) in [(vec![Some(id.as_str()), None], 1, 1), (vec![None], 0, 1)] {
            let weights = ints(&vec![Some(7); ids.len()]);
            write_table_of(&src, vec![("h3_cell", strings(&ids)), ("count", weights)]);
            let (rows, diagnostics) = roll(&src, CellSystem::H3, (0, 3), BY_ID).unwrap();
            assert!(rows.iter().all(|r| r.len() == cells));
            let total = ids.len();
            assert_eq!(
                diagnostics,
                [crate::Diagnostic::CellIdMissing {
                    count: skipped,
                    total
                }]
            );
        }
    }

    /// #945: S2 and A5 ids past `i64::MAX`, which a signed column holds as
    /// negative numbers, are the same cells as their unsigned ids and tokens.
    #[test]
    fn integer_and_token_ids_are_the_same_cells() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("cells.parquet");
        for system in [CellSystem::H3, CellSystem::S2, CellSystem::A5] {
            let ids: Vec<u64> = (0..200)
                .map(|i| (f64::from(i) * 1.8 - 179.0, f64::from(i % 160) - 80.0))
                .map(|(lon, lat)| system.cell(lon, lat, 8).unwrap())
                .collect();
            if system != CellSystem::H3 {
                assert!(ids.iter().any(|&id| id > i64::MAX as u64), "{system:?}");
            }
            let tokens = ids.iter().map(|&id| system.token(id, 8));
            let tokens = StringArray::from_iter_values(tokens);
            let dictionary =
                DataType::Dictionary(Box::new(DataType::Int32), Box::new(DataType::Utf8));
            let columns: [ArrayRef; 4] = [
                arrow_cast::cast(&tokens, &dictionary).unwrap(),
                Arc::new(tokens),
                Arc::new(UInt64Array::from(ids.clone())),
                Arc::new(Int64Array::from_iter_values(
                    ids.iter().map(|&id| id as i64),
                )),
            ];
            let rolled = columns.map(|column| {
                let weights = ints(&vec![Some(1); ids.len()]);
                write_table_of(&src, vec![("h3_cell", column), ("count", weights)]);
                roll(&src, system, (0, 9), BY_ID).unwrap().0
            });
            assert_eq!(rolled[0], rolled[1], "{system:?}");
            assert_eq!(rolled[0], rolled[2], "{system:?}");
            assert_eq!(rolled[0], rolled[3], "{system:?}");
        }
    }

    /// DuckDB's `a5_lonlat_to_cell` at resolution 5: the ids gpio writes.
    #[test]
    fn a5_ids_match_duckdb() {
        for id in [
            "2652000000000000",
            "63da000000000000",
            "8706000000000000",
            "4f0a000000000000",
        ] {
            let (cell, res) = CellSystem::A5.parse_token(id).unwrap();
            assert_eq!((res, CellSystem::A5.token(cell, res).as_str()), (5, id));
        }
    }

    /// Names that would clash in the table are refused before any read.
    #[test]
    fn named_columns_cannot_clash() {
        let sum = |name| [spec(name, AccumulateOp::Sum)];
        let check = |rollup: CellRollup<'_>| check_rollup_columns(rollup).is_ok();
        assert!(check(BY_ID));
        for (cell, weight) in [
            ("n", "n"),
            ("geometry", "n"),
            ("h3", "geometry"),
            ("k:a", "n"),
        ] {
            assert!(!check(CellRollup {
                cell_column: Some(cell),
                weight_column: Some(weight),
                categories: Some("k"),
                ..Default::default()
            }));
        }
        assert!(!check(CellRollup {
            accumulate: &sum("count"),
            ..BY_ID
        }));
        // A named column frees the default name it replaces.
        assert!(check(CellRollup {
            accumulate: &sum("cell"),
            ..BY_ID
        }));
        assert!(!check(CellRollup {
            accumulate: &sum("cell"),
            ..Default::default()
        }));
    }

    /// Weighted means over several batches do not depend on the core count.
    #[test]
    fn weighted_means_do_not_depend_on_core_count() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("cells.parquet");
        let n = 2 * READ_ROWS as u32 + 17;
        let ids = (0..n).map(|i| {
            let (lon, lat) = (f64::from(i % 500) * 0.01, f64::from(i / 500) * 0.01);
            CellSystem::H3.cell(lon, lat, 8).unwrap()
        });
        let ids: ArrayRef = Arc::new(UInt64Array::from_iter_values(ids));
        let avg = (0..n).map(|i| 0.1 * f64::from(i % 977) + 1e-9 * f64::from(i));
        write_table_of(
            &src,
            vec![
                ("h3_cell", ids),
                (
                    "count",
                    Arc::new(Int64Array::from_iter_values(
                        (0..n).map(|i| i64::from(i % 13)),
                    )),
                ),
                (
                    "avg_x",
                    Arc::new(arrow_array::Float64Array::from_iter_values(avg)),
                ),
            ],
        );
        let accumulate = [spec("avg_x", AccumulateOp::Mean)];
        let rollup = CellRollup {
            accumulate: &accumulate,
            ..BY_ID
        };
        let on = |threads| {
            let pool = rayon::ThreadPoolBuilder::new()
                .num_threads(threads)
                .build()
                .unwrap();
            pool.install(|| roll(&src, CellSystem::H3, (0, 7), rollup).unwrap().0)
        };
        assert_eq!(on(1), on(16));
    }

    mod properties {
        use super::*;
        use proptest::prelude::*;

        fn system() -> impl Strategy<Value = CellSystem> {
            proptest::sample::select(CellSystem::ALL.to_vec())
        }

        /// The ancestor of the cell holding a point, by each crate's own
        /// parent function on typed cells rather than on our packed ids.
        fn ancestor(system: CellSystem, id: u64, res: u8, to: u8) -> String {
            match system {
                CellSystem::Grid => {
                    let k = 1u64 << (res - to);
                    format!("{to}/{}/{}", (id >> 32) / k, (id & 0xFFFF_FFFF) / k)
                }
                CellSystem::S2 => {
                    let mut cell = s2::cellid::CellID(id);
                    for _ in to..res {
                        cell = cell.immediate_parent();
                    }
                    cell.to_token()
                }
                CellSystem::H3 => h3o::CellIndex::try_from(id)
                    .unwrap()
                    .parent(h3o::Resolution::try_from(to).unwrap())
                    .unwrap()
                    .to_string(),
                CellSystem::A5 => {
                    let mut cell = id;
                    for _ in to..res {
                        cell = a5::cell_to_parent(cell, None).unwrap();
                    }
                    a5::u64_to_hex(cell)
                }
            }
        }

        type Row = ((i32, i32), Option<i64>, Option<i32>);

        fn rows() -> impl Strategy<Value = Vec<Row>> {
            // Hundredths of a degree, close enough together to share cells.
            let at = (-300i32..300, -300i32..300);
            let row = (
                at,
                proptest::option::weighted(0.9, 0i64..50),
                proptest::option::weighted(0.8, -100i32..100),
            );
            proptest::collection::vec(row, 1..60)
        }

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(48))]

            /// Every zoom is the group-by of the input on its cells'
            /// ancestors, whatever the system, resolution and weights.
            #[test]
            fn rollups_match_a_group_by_on_ancestors(
                system in system(), rows in rows(), res in 5u8..12, lon0 in -170i32..170,
            ) {
                let dir = tempfile::tempdir().unwrap();
                let src = dir.path().join("cells.parquet");
                let ids: Vec<u64> = rows.iter().map(|((x, y), ..)| {
                    let lon = f64::from(lon0) + f64::from(*x) / 100.0;
                    system.cell(lon, f64::from(*y) / 100.0, res).unwrap()
                }).collect();
                let tokens = ids.iter().map(|&id| system.token(id, res));
                let values: ArrayRef = Arc::new(arrow_array::Float64Array::from_iter(
                    rows.iter().map(|r| r.2.map(f64::from)),
                ));
                let ops = [
                    ("sum_x", AccumulateOp::Sum), ("avg_x", AccumulateOp::Mean),
                    ("min_x", AccumulateOp::Min), ("max_x", AccumulateOp::Max),
                ];
                let mut columns: Vec<(&str, ArrayRef)> = vec![
                    ("h3_cell", Arc::new(StringArray::from_iter_values(tokens))),
                    ("count", Arc::new(Int64Array::from_iter(rows.iter().map(|r| r.1)))),
                ];
                columns.extend(ops.iter().map(|(name, _)| (*name, values.clone())));
                write_table_of(&src, columns);
                let accumulate = ops.map(|(name, op)| spec(name, op));
                let rollup = CellRollup { accumulate: &accumulate, ..BY_ID };
                let (got, _) = roll(&src, system, (0, 9), rollup).unwrap();
                for (z, got) in (0u8..).zip(&got) {
                    let to = system.resolution(z).min(res);
                    let mut groups = std::collections::BTreeMap::<String, Vec<&Row>>::new();
                    for (&id, row) in ids.iter().zip(&rows) {
                        groups.entry(ancestor(system, id, res, to)).or_default().push(row);
                    }
                    // Small integers: every sum is exact in any order.
                    let want: Table = groups.into_iter().map(|(id, rows)| {
                        let of = || rows.iter().filter_map(|r| Some((r.1.unwrap_or(0), r.2?)));
                        let weight: i64 = of().map(|(w, _)| w).sum();
                        let total: i64 = of().map(|(w, v)| w * i64::from(v)).sum();
                        let sum = of().map(|(_, v)| i64::from(v)).reduce(|a, b| a + b);
                        (id, (rows.iter().map(|r| r.1.unwrap_or(0)).sum(), vec![
                            sum.map(|v| v as f64),
                            (weight > 0).then_some(total as f64 / weight as f64),
                            of().map(|(_, v)| f64::from(v)).reduce(f64::min),
                            of().map(|(_, v)| f64::from(v)).reduce(f64::max),
                        ]))
                    }).collect();
                    prop_assert_eq!(got, &want, "{:?} z{}", system, z);
                }
            }

            /// A token reads back as the cell it was written from.
            #[test]
            fn tokens_read_back(
                system in system(), lon in -180.0..180.0, lat in -85.0..85.0, res in 0u8..=30,
            ) {
                let res = res.min(system.resolution(30));
                let id = system.cell(lon, lat, res).unwrap();
                prop_assert_eq!(system.parse_token(&system.token(id, res)), Some((id, res)));
            }

            /// No text makes an id reader panic.
            #[test]
            fn any_token_is_read_or_refused(system in system(), token in "[0-9a-f/]{0,18}|.{0,8}") {
                if let Some((id, res)) = system.parse_token(&token) {
                    prop_assert_eq!(system.parse_token(&system.token(id, res)), Some((id, res)));
                }
            }

            /// Where cells nest, counting points into fine cells and rolling
            /// those up is counting the points into coarse cells.
            #[test]
            fn aggregating_twice_is_aggregating_once(
                system in proptest::sample::select(vec![CellSystem::Grid, CellSystem::S2]),
                points in proptest::collection::vec((-300i32..300, -300i32..300), 1..60),
            ) {
                let dir = tempfile::tempdir().unwrap();
                let (raw, fine) = (dir.path().join("raw.parquet"), dir.path().join("fine.parquet"));
                let geoms: Vec<_> = points.iter().map(|&(x, y)| {
                    let p = geo::Point::new(f64::from(x) / 100.0, f64::from(y) / 100.0);
                    Some(Geometry::Point(p))
                }).collect();
                let values: Vec<f64> = (0..geoms.len()).map(|i| i as f64).collect();
                crate::overview::testutil::write_input_with_f64(&raw, &geoms, "v", &values);
                let accumulate = [spec("v", AccumulateOp::Sum)];
                let of_points = CellRollup { accumulate: &accumulate, ..Default::default() };
                write_cell_tables(
                    &ConvertSource::resolve_path(&raw).unwrap(), None, system, (8, 8), of_points,
                    &[&fine], &ConvertOptions::default(), &Default::default(),
                ).unwrap();
                let of_cells = CellRollup {
                    cell_column: Some(CELL_COLUMN),
                    weight_column: Some(POINT_COUNT_COLUMN),
                    ..of_points
                };
                prop_assert_eq!(
                    roll(&fine, system, (0, 8), of_cells).unwrap().0,
                    roll(&raw, system, (0, 8), of_points).unwrap().0
                );
            }
        }
    }
}
