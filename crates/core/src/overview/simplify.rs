//! World-space, GSD-driven geometry simplification for overview levels.
//!
//! # Why this module exists (vs. `crate::simplify`)
//!
//! The crate-level `crate::simplify` module simplifies in **tile-local
//! pixel space**: every entry point transforms geometry into a
//! `TileCoord` + `extent` (0–4096) pixel frame, runs Ramer–Douglas–Peucker
//! (RDP), and transforms back. That is correct for MVT tile generation but
//! meaningless for overview *levels*, which have no tile seams, no pixel
//! extent, and no per-tile context.
//!
//! Overview simplification runs RDP **directly on the Web Mercator geometry**
//! with a world-space tolerance derived from the level's GSD (ground sample
//! distance, meters). This module therefore *extracts and adapts* the
//! algorithms from `crate::simplify` (the RDP call itself — originally
//! `geo`'s [`geo::Simplify`], now the output-identical iterative
//! `rdp_coords`, #575 — plus the ring-validity/degenerate guards) but
//! couples to none of its tile-space entry points.
//!
//! # Tolerance model
//!
//! Simplification tolerance is a **world-space distance** derived from the
//! level GSD:
//!
//! ```text
//! tolerance = factor * gsd_meters
//! ```
//!
//! - `gsd_meters` is the level's GSD in Web Mercator meters (spec §5.2 GSD
//!   table), the units of the geometry.
//! - `factor` is a multiplier (default [`DEFAULT_SIMPLIFY_FACTOR`] = `1.0`
//!   for lines and other types, [`DEFAULT_POLYGON_SIMPLIFY_FACTOR`] = `0.5`
//!   for polygons). An explicit factor applies to every type.
//!   One GSD is the smallest ground distance independently meaningful at a
//!   level, so sub-GSD vertex wobble is exactly the detail an overview should
//!   shed. `factor = 1.0` matches that "collapse anything finer than one
//!   ground sample" intent; callers may set it lower to preserve more detail
//!   or higher to thin harder.
//! - Convert decodes every input to Web Mercator meters (#870), so the
//!   tolerance is in the geometry's units as it stands.
//!
//! # Visibility gate
//!
//! Beyond vertex reduction, a line or polygon whose **bounding-box diagonal**
//! is smaller than the world-space tolerance is not independently meaningful
//! at this level and is dropped (spec §3.5 `visibility_gate_m`, "min
//! bbox-diagonal kept"; P1 "bbox-diagonal visibility gates"). The caller
//! receives [`Simplified::Dropped`] and decides how to handle the hole.
//!
//! # Canonical level (identity path)
//!
//! The canonical (finest) level draws the source geometry: only the grid
//! moves its coordinates (spec §2.3). Passing `gsd_meters == 0.0` (or any
//! `factor * gsd_meters <= 0`) yields a **bit-identical** clone via
//! [`simplify_for_level`] with no simplification, gating, or dropping — an
//! explicit, tested identity path rather than an emergent one.

use std::sync::Arc;

use geo::{
    Area, BoundingRect, Centroid, Geometry, LineString, MultiLineString, MultiPolygon, Point,
    Polygon, Rect,
};

use super::junction::JunctionNodes;
use super::level::{zoom_for_gsd, WEBMERC_CIRCUMFERENCE_M};
use crate::mvt::{DEFAULT_EXTENT, MIN_SURVIVING_SQUARE_SIDE};

/// Default simplification factor of lines: `tolerance = factor * gsd`.
///
/// `1.0` means "simplify away detail finer than one ground sample". One GSD is
/// the smallest ground distance that is independently meaningful at a level
/// (spec §1.2), so this is the natural default; see the module docs.
pub const DEFAULT_SIMPLIFY_FACTOR: f64 = 1.0;

/// Default simplification factor of polygons (#964). Lines keep
/// [`DEFAULT_SIMPLIFY_FACTOR`]: at half of it, dense contours carry so many
/// more vertices that full tiles lose lines.
pub const DEFAULT_POLYGON_SIMPLIFY_FACTOR: f64 = 0.5;

/// Minimum number of coordinates for a closed polygon ring to be valid
/// (3 distinct vertices + the closing vertex). Mirrors
/// `crate::validate::MIN_POLYGON_RING_POINTS`; duplicated here to keep this
/// module free of tile-space dependencies.
const MIN_POLYGON_RING_POINTS: usize = 4;

/// Minimum number of coordinates for a non-degenerate line.
const MIN_LINESTRING_POINTS: usize = 2;

/// Disposition of a polygon / multipolygon that collapses below the level
/// tolerance (visibility gate, exterior collapse, or sub-tolerance area).
///
/// Collapse modes:
/// - [`Auto`](CollapseMode::Auto) (default): acts as [`Square`](CollapseMode::Square).
/// - [`Drop`](CollapseMode::Drop): the feature is omitted.
/// - [`Point`](CollapseMode::Point) (`--collapse`, spec §7.5): replaced
///   by a representative [`Point`]. Changes the geometry type.
/// - [`Square`](CollapseMode::Square) (`--collapse-square`): replaced by a
///   ~1×tolerance placeholder **square** anchored at the representative
///   point, area-dithered so aggregate area stays truthful (tippecanoe's
///   tiny-polygon reduction). Type-preserving — `geometry_types` stays
///   `["Polygon"]`, so fill-styled renderers need no style changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[non_exhaustive]
pub enum CollapseMode {
    /// Omit the collapsed feature (the default before #745).
    Drop,
    /// Replace with a representative point (centroid; spec §7.5).
    Point,
    /// Replace with an area-dithered ~1×tolerance placeholder square
    /// (tippecanoe tiny-polygon reduction, #279).
    Square,
    /// The default (#745): [`Square`](Self::Square), so a polygon coverage
    /// keeps drawing the area of polygons too small for a level instead of
    /// showing holes there; but [`Point`](Self::Point) under an entry-zoom
    /// ladder (#364), whose promoted features the square's area dither
    /// would otherwise delete. An explicit `Square` is never switched.
    #[default]
    Auto,
}

impl CollapseMode {
    /// The disposition that applies when no ladder has resolved
    /// [`Auto`](Self::Auto): `Auto` acts as `Square`.
    #[doc(hidden)]
    pub fn resolved(self) -> Self {
        match self {
            Self::Auto => Self::Square,
            mode => mode,
        }
    }

    /// Whether collapsed polygons become placeholder squares.
    #[doc(hidden)]
    pub fn is_square(self) -> bool {
        self.resolved() == Self::Square
    }
}

/// Options controlling per-level simplification.
#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize)]
#[cfg_attr(feature = "cli", derive(clap::Args))]
#[serde(default, deny_unknown_fields)]
#[non_exhaustive]
pub struct SimplifyOptions {
    /// Tolerance multiplier: `tolerance = factor * gsd`, for every geometry
    /// type. `None` (default) is [`DEFAULT_SIMPLIFY_FACTOR`] for lines and
    /// [`DEFAULT_POLYGON_SIMPLIFY_FACTOR`] for polygons.
    #[serde(rename = "simplify_factor")]
    #[cfg_attr(
        feature = "cli",
        arg(
            long = "simplify-factor",
            id = "simplify_factor",
            help_heading = "Generalization"
        )
    )]
    #[cfg_attr(feature = "cli", arg(help = format!("Simplification tolerance in multiples of each level's GSD. Lower values keep more vertices. Unset, lines get {DEFAULT_SIMPLIFY_FACTOR} and polygons {DEFAULT_POLYGON_SIMPLIFY_FACTOR}"), long_help = None))]
    #[cfg_attr(feature = "cli", arg(value_name = "SIMPLIFY_FACTOR"))]
    pub factor: Option<f64>,
    /// Disposition of polygons that collapse below the visibility gate
    /// (default [`CollapseMode::Auto`]; see [`CollapseMode`]).
    #[serde(rename = "collapse_mode")]
    #[cfg_attr(feature = "cli", arg(skip = Self::default().collapse))]
    pub collapse: CollapseMode,
    /// Cascading simplification (#218, default **on**). When `true`:
    ///
    /// - conversion paths derive each coarser level from the next-finer
    ///   level's already-simplified output via [`simplify_cascade`] instead
    ///   of re-simplifying canonical geometry per level, and
    /// - a polygon whose RDP candidate self-intersects is repaired into its
    ///   valid even-odd interpretation
    ///   ([`crate::ioverlay_clip::repair_polygon_ioverlay`]) instead of
    ///   being epsilon-retried and ultimately kept at full resolution — a
    ///   full-resolution fallback would poison every coarser cascade step
    ///   for that feature.
    ///
    /// Output-changing: coarse-level geometry differs from the non-cascaded
    /// pipeline. `false` reproduces the pre-#218 output byte-for-byte.
    #[cfg_attr(feature = "cli", arg(default_value_t = Self::default().cascade, action = clap::ArgAction::SetFalse, long = "no-cascade", help_heading = "Generalization"))]
    #[cfg_attr(feature = "cli", arg(help = "Simplify each level from the source instead of from the next finer level. Slower, but each level stays within its own tolerance of the source", long_help = None))]
    pub cascade: bool,
    /// Shared-border pins (#802, default **off**): pass 1 collects the
    /// dataset's junction vertices and every level cuts each polygon ring at
    /// them, simplifying each stretch between two in one canonical
    /// direction, so a border two polygons share comes out the same in both.
    /// Only with a factor above 0. tippecanoe's `-pn`
    /// (`--no-simplification-of-shared-nodes`), also opt-in there.
    #[serde(rename = "no_simplification_of_shared_nodes")]
    #[cfg_attr(
        feature = "cli",
        arg(
            long = "no-simplification-of-shared-nodes",
            help_heading = "Generalization"
        )
    )]
    #[cfg_attr(feature = "cli", arg(help = "Keep the vertices where shared polygon borders meet, end, or branch, and simplify every shared stretch between them the same way in each polygon, so neighbours share their simplified borders instead of opening slivers. Costs time, memory and archive bytes on dense coverages. Like tippecanoe's -pn", long_help = None))]
    pub shared_nodes: bool,
}

with_setters!(SimplifyOptions {
    with_factor => factor: Option<f64>,
    with_collapse => collapse: CollapseMode,
    with_cascade => cascade: bool,
    with_shared_nodes => shared_nodes: bool,
});

impl Default for SimplifyOptions {
    fn default() -> Self {
        Self {
            factor: None,
            collapse: CollapseMode::Auto,
            cascade: true,
            shared_nodes: false,
        }
    }
}

impl SimplifyOptions {
    /// The factor that applies to polygons, or to everything else.
    pub(crate) fn factor_for(&self, polygonal: bool) -> f64 {
        self.factor.unwrap_or(if polygonal {
            DEFAULT_POLYGON_SIMPLIFY_FACTOR
        } else {
            DEFAULT_SIMPLIFY_FACTOR
        })
    }
}

fn is_polygonal(geom: &Geometry<f64>) -> bool {
    matches!(geom, Geometry::Polygon(_) | Geometry::MultiPolygon(_))
}

/// Result of simplifying one feature's geometry for a level.
///
/// The caller decides what a [`Dropped`](Simplified::Dropped) feature means
/// (skip the row, aggregate its attributes into a neighbor, etc.); this module
/// never makes that policy choice.
#[derive(Debug, Clone, PartialEq)]
pub enum Simplified {
    /// Geometry survives at this level (possibly simplified or collapsed).
    Keep(Geometry<f64>),
    /// Geometry is not meaningful at this level and should be omitted.
    Dropped,
}

/// The world-space RDP tolerance for a level, in Web Mercator meters, for
/// polygons or for everything else.
///
/// Returns `0.0` for the canonical/identity case (`gsd_meters <= 0` or
/// `factor <= 0`), which callers and [`simplify_for_level`] treat as "no
/// simplification".
pub fn world_tolerance(gsd_meters: f64, opts: &SimplifyOptions, polygonal: bool) -> f64 {
    level_tolerance(gsd_meters, opts.factor_for(polygonal))
}

/// `factor × gsd`, in the unit `gsd_meters` is in: the one tolerance
/// formula behind [`world_tolerance`] and [`placeholder_side`] (#407).
///
/// `0.0` when `factor × gsd_meters <= 0` (the canonical/identity case).
pub(crate) fn level_tolerance(gsd_meters: f64, factor: f64) -> f64 {
    let tolerance = factor * gsd_meters;
    if tolerance <= 0.0 {
        return 0.0;
    }
    tolerance
}

/// The Web Mercator zoom the exporter renders a level at: the level's
/// recorded `zoom` when it has one (a `--min-zoom/--max-zoom` plan), else the
/// §5.2 inverse of its GSD rounded to the nearest zoom and floored at 0 (an
/// explicit `--gsd` plan). The same rule as `export::zoom_for_level`.
pub(crate) fn export_zoom(gsd_meters: f64, zoom: Option<u8>) -> f64 {
    match zoom {
        Some(z) => f64::from(z),
        None => zoom_for_gsd(gsd_meters).round().max(0.0),
    }
}

/// Length in meters of one MVT tile unit at the zoom a level renders at
/// ([`export_zoom`]), for the default extent [`DEFAULT_EXTENT`]:
/// `circumference / 2^z / 4096`. With a zoom-range plan that is
/// `gsd × gsd_base / 4096`, so a quarter of the GSD at the default
/// `--gsd-base` 1024.
///
/// The overview is written before any export extent is chosen, so the unit
/// assumes the default, which is the only extent the CLI exports at. An
/// export at a larger extent (the Python `export(extent=…)`) draws a floored
/// placeholder over more than one unit, which is still visible; one at a
/// smaller extent draws it under one unit, where the cleaner keeps it with
/// probability `side²` as it did before the floor.
pub(crate) fn tile_unit_meters(gsd_meters: f64, zoom: Option<u8>) -> f64 {
    WEBMERC_CIRCUMFERENCE_M / libm::exp2(export_zoom(gsd_meters, zoom)) / f64::from(DEFAULT_EXTENT)
}

/// Side of a level's placeholder square in coordinate units: one GSD (a
/// pixel at the level), floored at [`MIN_SURVIVING_SQUARE_SIDE`] tile units
/// at the level's export zoom ([`tile_unit_meters`]). One value serves the
/// `--collapse-square` dither ([`squarify_polygon`]), the accumulator
/// threshold (`side²`) and [`carrier_square`], so the three stay
/// interchangeable (#407). The floor binds only when a level's GSD is
/// under one tile unit, as at a large `--gsd-base`.
///
/// `--simplify-factor` does not size it (#745). It used to (`factor ×
/// gsd`): a quarter-size square at 0.25 stood in for a quarter of the
/// area, and at 0 there was no square at all, so lowering the factor to
/// close slivers emptied dense areas at middle zooms.
///
/// `0.0` only for a non-positive GSD.
///
/// DIVERGENCE FROM TIPPECANOE: tippecanoe's placeholder is a fixed
/// `tiny_polygon_size` in tile units (clip.cpp, `reduce_tiny_poly`); ours is
/// a fixed one GSD with this one-unit floor. Both ignore the simplification
/// setting.
pub(crate) fn placeholder_side(gsd_meters: f64, zoom: Option<u8>) -> f64 {
    let gsd = level_tolerance(gsd_meters, 1.0);
    if gsd <= 0.0 {
        return 0.0;
    }
    let floor = MIN_SURVIVING_SQUARE_SIDE * tile_unit_meters(gsd_meters, zoom);
    gsd.max(floor)
}

/// Simplify one feature's geometry for a level of the given GSD.
///
/// See the module documentation for the full tolerance / gate / identity
/// model. Summary of per-kind rules (spec §7.5):
///
/// - **Point / MultiPoint**: passed through untouched.
/// - **LineString**: simplified; dropped if degenerate (`< 2` distinct
///   points) or below the visibility gate.
/// - **Polygon**: rings simplified preserving validity (exterior stays a valid
///   `>= 4`-point ring; interior rings that collapse are dropped). If the
///   polygon collapses: dropped by default, or collapsed to a representative
///   point when `opts.collapse` is set.
/// - **MultiLineString / MultiPolygon**: simplified per part; empty/collapsed
///   parts dropped; the whole feature dropped (or, for polygons with
///   `opts.collapse`, collapsed to a point) if no part survives.
/// - **GeometryCollection / other**: passed through untouched.
///
/// Canonical/identity path: when the derived tolerance is `0` the input is
/// returned as a bit-identical clone.
pub fn simplify_for_level(
    geom: &Geometry<f64>,
    gsd_meters: f64,
    opts: &SimplifyOptions,
    diagnostics: &crate::diagnostics::Diagnostics,
) -> Simplified {
    simplify_for_level_checked(geom, gsd_meters, None, opts, diagnostics, geom, None, None).0
}

/// Like [`simplify_for_level`], but also reports whether the returned
/// geometry is value-identical to `geom` (#499, the compute side of the
/// ladder amplification issue): `unchanged == true` means the output is a
/// value-identical clone of the input — no vertex was dropped, no ring
/// collapsed, no disposition changed. The checked line and polygon owners
/// use counts as a prefilter, then verify value equality before authorizing
/// allocation sharing ([`polygon_unchanged`], [`simplify_linestring_checked`]).
///
/// Callers that fold a geometry through several levels (the cascade fold,
/// [`CascadeFold`]) use `unchanged == true` to skip
/// retaining a fresh allocation and instead share (`Arc::clone`) the input
/// they fed in — for FTW-like small polygons at minimum vertex count,
/// adjacent ladder levels often produce identical output, so this turns an
/// O(levels) chain of deep clones into O(1) allocations plus refcount bumps.
///
/// `part_sources`, when supplied by the fold, maps each working
/// MultiPolygon part to its canonical part and is updated with the result.
/// `None` is for direct simplification, where working and source parts have
/// the same order. Repair fragments inherit their parent's index.
#[expect(
    clippy::too_many_arguments,
    reason = "#749: carry canonical geometry and multipart provenance through the cascade"
)]
pub(super) fn simplify_for_level_checked(
    geom: &Geometry<f64>,
    gsd_meters: f64,
    zoom: Option<u8>,
    opts: &SimplifyOptions,
    diagnostics: &crate::diagnostics::Diagnostics,
    source: &Geometry<f64>,
    mut part_sources: Option<&mut Vec<usize>>,
    pins: Option<&JunctionNodes>,
) -> (Simplified, bool) {
    let tol = world_tolerance(gsd_meters, opts, is_polygonal(geom));
    // The placeholder side only matters to the square disposition; skip the
    // zoom arithmetic otherwise.
    let side = if opts.collapse.is_square() {
        placeholder_side(gsd_meters, zoom)
    } else {
        tol
    };

    // Canonical / identity path (spec §2.3): a zero tolerance means "this
    // is the canonical level" — return the geometry bit-identical, with no
    // simplification, gating, or dropping.
    if tol <= 0.0 {
        return (Simplified::Keep(geom.clone()), true);
    }

    match geom {
        // Points carry no reducible vertices and are never gated.
        Geometry::Point(_) | Geometry::MultiPoint(_) => (Simplified::Keep(geom.clone()), true),

        Geometry::LineString(ls) => match simplify_linestring_checked(ls, tol) {
            Some((out, unchanged)) => (Simplified::Keep(Geometry::LineString(out)), unchanged),
            None => (Simplified::Dropped, false),
        },

        Geometry::MultiLineString(mls) => {
            let mut kept: Vec<LineString<f64>> = Vec::with_capacity(mls.0.len());
            let mut unchanged = true;
            for ls in &mls.0 {
                match simplify_linestring_checked(ls, tol) {
                    Some((out, part_unchanged)) => {
                        unchanged &= part_unchanged;
                        kept.push(out);
                    }
                    None => unchanged = false,
                }
            }
            if kept.is_empty() {
                (Simplified::Dropped, false)
            } else {
                // defensive: already implied by the arms above
                unchanged &= kept.len() == mls.0.len();
                (
                    Simplified::Keep(Geometry::MultiLineString(MultiLineString::new(kept))),
                    unchanged,
                )
            }
        }

        Geometry::Polygon(poly) => {
            let original = match source {
                Geometry::Polygon(p) => p,
                _ => poly,
            };
            simplify_polygon_impl_checked(
                poly,
                tol,
                side,
                opts.collapse,
                opts.cascade,
                diagnostics,
                original,
                pins,
            )
        }

        Geometry::MultiPolygon(mp) => {
            // Parts retain their canonical identity through drops and repair
            // splits. Tippecanoe reduces tiny outer rings individually
            // (clip.cpp, reduce_tiny_poly), rather than on the whole feature.
            if let Some(indices) = part_sources.as_deref_mut() {
                if indices.len() != mp.0.len() {
                    *indices = (0..mp.0.len()).collect();
                }
            }
            let source_index = |i: usize| part_sources.as_deref().map_or(i, |indices| indices[i]);
            let split_source = match source {
                Geometry::Polygon(src) => Some(src),
                _ => None,
            };
            let mut kept = Vec::with_capacity(mp.0.len());
            let mut next_sources = part_sources
                .as_ref()
                .map(|_| Vec::with_capacity(mp.0.len()));
            let mut unchanged = true;
            let mut first = 0;
            while first < mp.0.len() {
                let index = if split_source.is_some() {
                    0
                } else {
                    source_index(first)
                };
                let mut end = first + 1;
                while end < mp.0.len() && (split_source.is_some() || source_index(end) == index) {
                    end += 1;
                }
                let original = match source {
                    Geometry::Polygon(src) => src,
                    Geometry::MultiPolygon(parts) => parts.0.get(index).unwrap_or(&mp.0[first]),
                    _ => &mp.0[first],
                };
                // A repaired source part can have several working fragments.
                // Drop collapsed fragments, then dither their source once if
                // none survive. An earlier square must never feed the dither.
                let split = split_source.is_some() || end - first > 1;
                let part_mode = match opts.collapse.resolved() {
                    CollapseMode::Square if !split => CollapseMode::Square,
                    _ => CollapseMode::Drop,
                };
                let before = kept.len();
                for p in &mp.0[first..end] {
                    match simplify_polygon_impl_checked(
                        p,
                        tol,
                        side,
                        part_mode,
                        opts.cascade,
                        diagnostics,
                        original,
                        pins,
                    ) {
                        (Simplified::Keep(Geometry::Polygon(poly)), part_unchanged) => {
                            unchanged &= part_unchanged;
                            kept.push(poly);
                        }
                        (Simplified::Keep(Geometry::MultiPolygon(parts)), _) => {
                            unchanged = false;
                            kept.extend(parts.0);
                        }
                        (Simplified::Keep(_) | Simplified::Dropped, _) => unchanged = false,
                    }
                }
                if split && kept.len() == before && opts.collapse.is_square() {
                    let square = squarify_polygon(original, side);
                    if split_source.is_some() {
                        return (square, false);
                    }
                    if let Simplified::Keep(Geometry::Polygon(poly)) = square {
                        kept.push(poly);
                    }
                }
                if let Some(indices) = &mut next_sources {
                    indices.extend(std::iter::repeat_n(index, kept.len() - before));
                }
                first = end;
            }
            if let (Some(indices), Some(next_sources)) = (part_sources, next_sources) {
                *indices = next_sources;
            }
            if !kept.is_empty() {
                unchanged &= kept.len() == mp.0.len();
                (
                    Simplified::Keep(Geometry::MultiPolygon(MultiPolygon::new(kept))),
                    unchanged,
                )
            } else {
                match opts.collapse.resolved() {
                    CollapseMode::Drop | CollapseMode::Square | CollapseMode::Auto => {
                        (Simplified::Dropped, false)
                    }
                    CollapseMode::Point => match mp.centroid() {
                        Some(pt) => (Simplified::Keep(Geometry::Point(pt)), false),
                        None => (Simplified::Dropped, false),
                    },
                }
            }
        }

        // GeometryCollection / Line / Rect / Triangle: out of scope for v0.1;
        // pass through untouched.
        other => (Simplified::Keep(other.clone()), true),
    }
}

/// Per-level feature representation (zoom-band representation selector,
/// #317 / #279).
///
/// Kept an enum (never a boolean) in options, contexts, and cascade steps so
/// further dispositions slot in without another plumbing change.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[non_exhaustive]
pub enum Representation {
    /// Full (simplified) geometry — the normal path. Below-tolerance
    /// polygons follow the global [`CollapseMode`].
    #[default]
    Geometry,
    /// Polygonal features are replaced by their representative point
    /// (centroid; see [`simplify_step`]) — unconditionally, whatever their
    /// size. Lines and points are unaffected.
    Point,
    /// Normal simplification, but below-tolerance polygons emit an
    /// area-dithered ~1×GSD placeholder square instead of dropping
    /// ([`CollapseMode::Square`], tippecanoe tiny-polygon reduction, #279).
    /// Type-preserving; above-tolerance polygons are unaffected.
    Square,
}

impl Representation {
    /// The spec / CLI keyword for this representation.
    pub fn as_str(self) -> &'static str {
        match self {
            Representation::Geometry => "geom",
            Representation::Point => "point",
            Representation::Square => "square",
        }
    }
}

/// One step of a cascading fine→coarse simplification chain (#218, #317).
///
/// A step is a level's GSD plus its [`Representation`]: a
/// [`Representation::Point`] step marks a zoom-band point level (#317) at
/// which polygonal features are replaced by their representative point
/// instead of being simplified.
///
/// `#[non_exhaustive]` since #407 added [`zoom`](Self::zoom): build steps
/// with [`geom`](Self::geom) / [`point`](Self::point) /
/// [`square`](Self::square) and [`with_zoom`](Self::with_zoom).
#[derive(Debug, Clone, Copy, PartialEq)]
#[non_exhaustive]
pub struct CascadeStep {
    /// The step level's GSD in meters.
    pub gsd_meters: f64,
    /// The step level's feature representation (#317).
    pub repr: Representation,
    /// The step level's recorded Web Mercator zoom, `None` when the plan has
    /// none (an explicit `--gsd` plan). Sets the tile unit the placeholder
    /// square is floored at (#407); `None` derives the zoom from the GSD the
    /// way the exporter does.
    pub zoom: Option<u8>,
    /// Remove vertices only ([`simplify_vertices_only`]): set for levels from
    /// the one thinning counts from down. A point or square band still
    /// represents polygons its own way.
    pub(crate) keep_all: bool,
}

impl CascadeStep {
    /// A normal (full-geometry) cascade step.
    pub fn geom(gsd_meters: f64) -> Self {
        Self {
            gsd_meters,
            repr: Representation::Geometry,
            zoom: None,
            keep_all: false,
        }
    }

    /// A zoom-band point-representation step (#317).
    pub fn point(gsd_meters: f64) -> Self {
        Self {
            gsd_meters,
            repr: Representation::Point,
            zoom: None,
            keep_all: false,
        }
    }

    /// A zoom-band placeholder-square step (#279).
    pub fn square(gsd_meters: f64) -> Self {
        Self {
            gsd_meters,
            repr: Representation::Square,
            zoom: None,
            keep_all: false,
        }
    }

    /// This step with the level's recorded zoom (#407).
    #[must_use]
    pub fn with_zoom(self, zoom: Option<u8>) -> Self {
        Self { zoom, ..self }
    }
}

/// Representative point for a *polygonal* geometry (zoom-band point
/// representation, #317). Returns `None` for non-polygonal input — points
/// pass through and lines keep their normal simplification path, so the
/// caller falls back to [`simplify_for_level`].
///
/// Point flavor: **centroid**, falling back to the bbox center and then the
/// first vertex for degenerate (zero-area) rings — the same flavor as the
/// `--collapse` path ([`collapse_polygon`]; `assign.rs` notes centroid is the
/// closest to cartographic convention). Unlike `--collapse` the fallback
/// chain is applied to `MultiPolygons` too: a point-band level must never
/// silently lose a feature to a degenerate centroid. `Dropped` only when the
/// geometry has no coordinates at all.
///
/// DIVERGENCE FROM TIPPECANOE: tippecanoe's
/// `--convert-polygons-to-label-points` emits one label point *per
/// intersecting tile* and applies at every zoom; per-zoom representation
/// switching there requires building two tilesets and merging with
/// `tile-join`. Overview levels are tile-free (a level is a parquet row
/// band), so a per-tile point is not representable here — we emit one
/// deterministic per-feature centroid, and the zoom band replaces the
/// two-archive merge. Planetiler exposes centroid / point-on-surface /
/// innermost-point per layer; centroid is its cheapest default and matches
/// our existing collapse flavor.
fn polygonal_representative_point(geom: &Geometry<f64>) -> Option<Simplified> {
    match geom {
        Geometry::Polygon(poly) => Some(collapse_polygon(poly, CollapseMode::Point, 0.0)),
        Geometry::MultiPolygon(mp) => {
            let pt = mp
                .centroid()
                .or_else(|| mp.bounding_rect().map(|r| r.center().into()))
                .or_else(|| {
                    mp.0.first()
                        .and_then(|p| p.exterior().0.first())
                        .map(|c| Point::new(c.x, c.y))
                });
            Some(match pt {
                Some(p) => Simplified::Keep(Geometry::Point(p)),
                None => Simplified::Dropped,
            })
        }
        _ => None,
    }
}

/// Simplify one feature's geometry for a level, honoring the level's
/// [`Representation`] (#317).
///
/// [`Representation::Geometry`] is exactly [`simplify_for_level`]. On a
/// [`Representation::Point`] level (a zoom-band point level), polygonal
/// geometry is replaced by its representative point
/// (`polygonal_representative_point`) — unconditionally, with no
/// visibility gating (a dot is always visible) — while points pass through
/// and lines keep the normal simplification path. On a
/// [`Representation::Square`] level (#279), simplification is normal but
/// below-tolerance polygons emit area-dithered placeholder squares
/// (`squarify_polygon`) instead of following the global [`CollapseMode`].
pub fn simplify_step(
    geom: &Geometry<f64>,
    gsd_meters: f64,
    opts: &SimplifyOptions,
    repr: Representation,
    diagnostics: &crate::diagnostics::Diagnostics,
) -> Simplified {
    simplify_step_at(geom, gsd_meters, None, opts, repr, diagnostics, None)
}

/// [`simplify_step`] for a level whose recorded zoom is known: the engines'
/// entry point, so the placeholder square is floored at the tile unit of
/// the zoom the level is exported at (#407).
pub(crate) fn simplify_step_at(
    geom: &Geometry<f64>,
    gsd_meters: f64,
    zoom: Option<u8>,
    opts: &SimplifyOptions,
    repr: Representation,
    diagnostics: &crate::diagnostics::Diagnostics,
    pins: Option<&JunctionNodes>,
) -> Simplified {
    simplify_step_checked(
        geom,
        gsd_meters,
        zoom,
        opts,
        repr,
        diagnostics,
        geom,
        None,
        pins,
    )
    .0
}

/// Like [`simplify_step`], but also reports whether the output is
/// value-identical to `geom` (`unchanged == true`) — see
/// [`simplify_for_level_checked`] (#499). A [`Representation::Point`] step's
/// polygon-to-point conversion always counts as changed (the geometry type
/// differs from the input); a *point* revisited by a later `Point` step
/// correctly reports `unchanged == true`, since
/// [`polygonal_representative_point`] only matches polygonal input and
/// points fall through to [`simplify_for_level_checked`], which passes them
/// through untouched — matching the "coarser steps pass the point through
/// untouched" cascade semantics documented on [`simplify_cascade`].
#[expect(
    clippy::too_many_arguments,
    reason = "#749: the cascade must carry the source geometry for square dithering"
)]
pub(super) fn simplify_step_checked(
    geom: &Geometry<f64>,
    gsd_meters: f64,
    zoom: Option<u8>,
    opts: &SimplifyOptions,
    repr: Representation,
    diagnostics: &crate::diagnostics::Diagnostics,
    source: &Geometry<f64>,
    part_sources: Option<&mut Vec<usize>>,
    pins: Option<&JunctionNodes>,
) -> (Simplified, bool) {
    match repr {
        Representation::Geometry => simplify_for_level_checked(
            geom,
            gsd_meters,
            zoom,
            opts,
            diagnostics,
            source,
            part_sources,
            pins,
        ),
        Representation::Point => {
            if let Some(out) = polygonal_representative_point(geom) {
                return (out, false);
            }
            simplify_for_level_checked(
                geom,
                gsd_meters,
                zoom,
                opts,
                diagnostics,
                source,
                part_sources,
                pins,
            )
        }
        // Square (#279): normal simplification with the below-tolerance
        // disposition forced to area-dithered placeholder squares at this
        // level — above-tolerance polygons are unaffected (type-preserving).
        Representation::Square => {
            let opts = SimplifyOptions {
                collapse: CollapseMode::Square,
                ..*opts
            };
            simplify_for_level_checked(
                geom,
                gsd_meters,
                zoom,
                &opts,
                diagnostics,
                source,
                part_sources,
                pins,
            )
        }
    }
}

/// Cascading simplification (#218): fold a geometry through a fine→coarse chain of level steps.
///
/// The fold feeds each coarser level the previous level's
/// already-simplified output instead of re-simplifying canonical geometry.
///
/// `steps_fine_to_coarse` lists every non-canonical level from the finest
/// (first) down to the target level (last), each with its GSD and
/// representation ([`CascadeStep`]). The fold is a pure function of
/// `(geom, chain, opts)` — independent of engine, batch boundaries, and
/// neighboring features — so every conversion path (in-memory, serial
/// streaming, pipelined) computes identical results for identical inputs.
///
/// Zoom-band representation (#317 / #279): at the first `Point` step (the
/// band's finest level) a polygonal feature collapses to its representative
/// point; coarser steps then pass the point through untouched, so every
/// point-band level shares the same point. `Square` steps turn the
/// below-tolerance survivors of the previous step into placeholder squares,
/// dithered on the canonical polygon part's area and anchor (#749).
/// Repair fragments of one source part collapse together: a single source
/// dither replaces them only when none survive.
///
/// Along a pure-geometry chain, dropping is monotone: tolerances grow while
/// the working geometry's extent can only shrink (RDP keeps a vertex
/// subset), so a feature dropped at a fine [`Representation::Geometry`] step
/// stays dropped at every coarser geometry step. `Point` and `Square` steps,
/// however, **revive from canonical geometry**: a feature whose geometry
/// cascade died at a finer level is still a *member* of the coarser band
/// level, and the band's whole purpose is to represent exactly those
/// too-small-for-geometry features — so a `Point` step emits the canonical
/// geometry's representative point, and a `Square` step dithers the
/// canonical geometry's area. (Without this, cascading would silently empty
/// the band: a 20 m building drops at the first coarse geometry step long
/// before the fold reaches z0–7.) Revival stays deterministic and
/// engine-independent — it is a pure function of the canonical geometry and
/// the step.
///
/// An empty chain is the identity (bit-identical clone), matching
/// [`simplify_for_level`]'s canonical path at zero tolerance.
///
/// The step rules live in `CascadeFold`, which pass 2 drives a
/// step at a time.
pub fn simplify_cascade(
    geom: &Geometry<f64>,
    steps_fine_to_coarse: &[CascadeStep],
    opts: &SimplifyOptions,
    diagnostics: &crate::diagnostics::Diagnostics,
) -> Simplified {
    simplify_cascade_pinned(geom, steps_fine_to_coarse, opts, diagnostics, None)
}

/// [`simplify_cascade`] that keeps the dataset's junction pins (#802).
pub(crate) fn simplify_cascade_pinned(
    geom: &Geometry<f64>,
    steps_fine_to_coarse: &[CascadeStep],
    opts: &SimplifyOptions,
    diagnostics: &crate::diagnostics::Diagnostics,
    pins: Option<&JunctionNodes>,
) -> Simplified {
    if steps_fine_to_coarse.is_empty() {
        return Simplified::Keep(geom.clone());
    }
    let canonical = Arc::new(geom.clone());
    let mut fold = CascadeFold::new(pins);
    let mut last = FoldStep::Dropped;
    for step in steps_fine_to_coarse {
        last = fold.step(&canonical, step, opts, diagnostics);
    }
    // Release every other handle first, so the common case (the result is a
    // fresh step output, uniquely owned) unwraps without a copy.
    drop(fold);
    drop(canonical);
    match last {
        FoldStep::Keep { geom, .. } => {
            Simplified::Keep(Arc::try_unwrap(geom).unwrap_or_else(|shared| (*shared).clone()))
        }
        FoldStep::Dropped => Simplified::Dropped,
    }
}

/// The cascade's per-feature state machine (#218), shared by every fold in
/// the crate (#541 review): [`simplify_cascade`] (the Serial and in-memory
/// engines), the pipelined engine's incremental fold, and its #541 prefix
/// over unmaterialized fine levels. Keeping ONE copy of the step rules is
/// what keeps those paths byte-identical; they used to be three hand-synced
/// loops.
///
/// Rules, per [`step`](Self::step):
/// - a [`Representation::Geometry`] step after a drop stays dropped (dropping
///   is monotone along geometry steps);
/// - otherwise the step folds from the working geometry while alive, or
///   **revives from canonical** geometry at a `Point` / `Square` step;
/// - a kept result that the step left value-identical to its input
///   (`unchanged`, #499) shares the input's allocation instead of the fresh
///   copy — same value, one fewer geometry resident.
pub(crate) struct CascadeFold<'p> {
    current: Option<Arc<Geometry<f64>>>,
    /// The dataset's junction pins (#802), kept at every step.
    pins: Option<&'p JunctionNodes>,
    alive: bool,
    /// Canonical part index for each working MultiPolygon part. Repair
    /// duplicates an index; dropping a part removes it, never renumbers it.
    part_sources: Vec<usize>,
}

/// One [`CascadeFold::step`]'s result.
pub(crate) enum FoldStep {
    /// Kept. `shared` is `true` when `geom` is the step's input allocation,
    /// reused because the step changed nothing (#499's profile counter).
    Keep {
        /// The level's geometry.
        geom: Arc<Geometry<f64>>,
        /// Whether `geom` is shared with the step's input.
        shared: bool,
    },
    /// Not meaningful at this level.
    Dropped,
}

impl<'p> CascadeFold<'p> {
    /// A fresh fold: alive, working geometry = canonical.
    pub(crate) fn new(pins: Option<&'p JunctionNodes>) -> Self {
        Self {
            current: None,
            pins,
            alive: true,
            part_sources: Vec::new(),
        }
    }

    /// Apply one fine→coarse step. `canonical` is both the starting geometry
    /// and the revival source; it must be the same value on every call.
    pub(crate) fn step(
        &mut self,
        canonical: &Arc<Geometry<f64>>,
        step: &CascadeStep,
        opts: &SimplifyOptions,
        diagnostics: &crate::diagnostics::Diagnostics,
    ) -> FoldStep {
        if !self.alive && step.repr == Representation::Geometry {
            // Monotone along geometry steps: once dropped, stays dropped.
            return FoldStep::Dropped;
        }
        // Alive: cascade the previous step's output. Not alive (Point /
        // Square step): revive from canonical geometry.
        let base: &Arc<Geometry<f64>> = if self.alive {
            self.current.as_ref().unwrap_or(canonical)
        } else {
            canonical
        };
        if self.current.is_none() || !self.alive {
            if let Geometry::MultiPolygon(parts) = canonical.as_ref() {
                self.part_sources = (0..parts.0.len()).collect();
            }
        }
        let polygonal = is_polygonal(canonical);
        // Bands represent polygons only: lines keep all in any of them.
        if step.keep_all && (step.repr == Representation::Geometry || !polygonal) {
            let tol = world_tolerance(step.gsd_meters, opts, polygonal);
            // A polygon of a few tile units is drawn from the source: its few
            // simplified vertices can all round into a line.
            // shortcut: a hole it fills keeps its simplified border, even
            // under pins, so a gap under one GSD² can open below the finest
            // zoom; restore matching rings together if that ever shows.
            let gsd = level_tolerance(step.gsd_meters, 1.0);
            if polygonal && canonical.unsigned_area() < gsd * gsd {
                self.current = Some(Arc::clone(canonical));
                return FoldStep::Keep {
                    geom: Arc::clone(canonical),
                    shared: true,
                };
            }
            let thinned = simplify_vertices_only(base, tol, self.pins, diagnostics);
            let (geom, shared) = match thinned.filter(|g| g != base.as_ref()) {
                Some(g) => (Arc::new(g), false),
                None => (Arc::clone(base), true),
            };
            self.current = Some(Arc::clone(&geom));
            return FoldStep::Keep { geom, shared };
        }
        let (out, unchanged) = simplify_step_checked(
            base.as_ref(),
            step.gsd_meters,
            step.zoom,
            opts,
            step.repr,
            diagnostics,
            // A collapsing square dithers on the canonical area and anchor
            // (#749): the previous level's square would reset `p` to 1/4
            // against an unchanged `u`, so it would never thin.
            canonical.as_ref(),
            Some(&mut self.part_sources),
            self.pins,
        );
        match out {
            Simplified::Keep(s) => {
                let geom = if unchanged {
                    Arc::clone(base)
                } else {
                    Arc::new(s)
                };
                self.current = Some(Arc::clone(&geom));
                self.alive = true;
                FoldStep::Keep {
                    geom,
                    shared: unchanged,
                }
            }
            Simplified::Dropped => {
                self.alive = false;
                FoldStep::Dropped
            }
        }
    }
}

// ============================================================================
// Internal helpers (world-space, tile-free).
//
// These adapt the algorithms from `crate::simplify` — the RDP call itself
// (`rdp_coords`, output-identical to `geo`'s `Simplify` but iterative,
// #575), the ring-closure/degenerate guards, and the multi
// dispatch — but run directly on Web Mercator coordinates with a world-space
// tolerance instead of transforming into tile-local pixel space.
// ============================================================================

/// Bounding-box diagonal of a `Rect` in coordinate units.
#[inline]
fn rect_diag(r: Rect<f64>) -> f64 {
    libm::hypot(r.width(), r.height())
}

/// Minimum retained vertices RDP will not cull below, for an open LineString
/// (`geo`'s `LINE_STRING_INITIAL_MIN`).
const RDP_MIN_LINE: usize = 2;

/// Minimum retained vertices RDP will not cull below, for a Polygon ring
/// (`geo`'s `POLYGON_INITIAL_MIN`).
const RDP_MIN_RING: usize = 4;

/// Distances within one step of `epsilon / 1024` tie. Outlines traced from a
/// raster are full of equal distances, which the last bit of a projected
/// coordinate would otherwise order.
const RDP_TIE_STEPS: f64 = 1024.0;

#[cfg(test)]
thread_local! {
    // Distance evaluations and stack pushes, local to each test worker.
    static RDP_WORK: std::cell::Cell<(u64, u64)> = const { std::cell::Cell::new((0, 0)) };
}

/// Ramer–Douglas–Peucker, with the recursion on the heap (#575).
///
/// # Why this is not `geo::Simplify`
///
/// `geo`'s `compute_rdp` recurses, and RDP's split depth is **O(n)** in the
/// worst case, not O(log n): when the farthest vertex is always next to a
/// subproblem's end, every frame peels off one vertex. A regular zigzag whose
/// amplitude is just above the epsilon does exactly that — coalescing a road
/// row into one 12,000-vertex stroke and simplifying it blew a rayon worker's
/// stack (`fatal runtime error: stack overflow`, #575). Coalescing makes long
/// chains routine, so the depth has to come off the stack. The explicit stack
/// grows on the heap and is bounded by the same O(n), which is now fine.
///
/// It also removes geo's per-frame `Vec<RdpIndex<T>>` (allocated, popped and
/// `extend_from_slice`d at every level, i.e. O(n²) *copying* on top of the
/// O(n²) distance scans in the pathological case): this keeps one `keep` mask
/// and writes the survivors out once.
///
/// # Output identity
///
/// `geo`'s result but for ties:
///
/// - the farthest-vertex scan runs over the same half-open interior range and
///   keeps the LAST maximum (`>=`), seeded at distance `0.0`, but compares
///   distances in steps of [`RDP_TIE_STEPS`] (#870);
/// - distances are `geo`'s point-to-segment `Euclidean.distance`
///   ([`segment_distance`]);
/// - the `> epsilon` split test is strict, as there;
/// - `initial_min` reproduces geo's `INITIAL_MIN` floor, including that it is
///   threaded through a single running length in depth-first, left-to-right
///   leaf order — hence `stack.push(right)` before `stack.push(left)` below,
///   which makes the pop order a pre-order DFS and visits leaves left to
///   right, exactly as the recursion did.
///
/// A differential test (`rdp_matches_the_recursion_*`) pins all of this against
/// `geo`'s recursion over random and adversarial shapes.
//
// DIVERGENCE FROM TIPPECANOE: tippecanoe's `douglas_peucker` (clip.cpp) is
// itself iterative (an explicit `std::stack`), so running on the heap
// matches it. Its split rules differ, and this keeps `geo`'s. Tippecanoe measures distance
// on integer tile coordinates rounded to 1/16 (`distance_from_line`), breaks
// distance ties toward the lexicographically smallest vertex, scanning from
// the smaller endpoint so the result does not depend on winding, and keeps a
// minimum through its `retain` count rather than `geo`'s `INITIAL_MIN` floor.
// We keep the last maximum in index order and the `INITIAL_MIN` floor. Both
// use a strict `> epsilon` split test. Recorded in context/ARCHITECTURE.md
// (Known Divergences, Simplification row).
fn rdp_coords(
    coords: &[geo::Coord<f64>],
    epsilon: f64,
    initial_min: usize,
) -> Vec<geo::Coord<f64>> {
    // `geo` returns the input untouched for a non-positive epsilon, and its
    // base cases (0, 1 or 2 coordinates) retain everything.
    if epsilon <= 0.0 || coords.len() < 3 {
        return coords.to_vec();
    }

    #[cfg(test)]
    RDP_WORK.with(|work| {
        let (visits, pushes) = work.get();
        work.set((visits, pushes + 1));
    });
    let steps = RDP_TIE_STEPS / epsilon;
    let mut keep = vec![true; coords.len()];
    let mut retained = coords.len();
    let mut stack: Vec<(usize, usize)> = vec![(0, coords.len() - 1)];
    while let Some((a, b)) = stack.pop() {
        if b <= a + 1 {
            continue; // nothing between the endpoints: geo's 2-element base case
        }
        #[cfg(test)]
        RDP_WORK.with(|work| {
            let (visits, pushes) = work.get();
            work.set((visits + (b - a - 1) as u64, pushes));
        });
        let distance = segment_distance(coords[a], coords[b]);
        // Seeded as geo's fold: index `a` ("local 0"), distance 0.
        let mut farthest = a;
        let mut farthest_dist = 0.0_f64;
        let mut farthest_step = 0_i64;
        // `take(b).skip(a + 1)`: geo's own interior range, ascending.
        for (i, c) in coords.iter().enumerate().take(b).skip(a + 1) {
            let d = distance(*c);
            let step = (d * steps) as i64;
            if step >= farthest_step {
                farthest = i;
                farthest_dist = farthest_dist.max(d);
                farthest_step = step;
            }
        }
        debug_assert_ne!(farthest, a, "an interior vertex is always the farthest");
        if farthest_dist > epsilon {
            // Right first so the left subproblem pops (and culls) first.
            #[cfg(test)]
            RDP_WORK.with(|work| {
                let (visits, pushes) = work.get();
                work.set((visits, pushes + 2));
            });
            stack.push((farthest, b));
            stack.push((a, farthest));
            continue;
        }
        // Cull the interior — unless that would take the whole geometry below
        // the floor, in which case geo keeps this subproblem's input as-is.
        let culled = b - a - 1;
        if retained - culled < initial_min {
            continue;
        }
        retained -= culled;
        for k in &mut keep[(a + 1)..b] {
            *k = false;
        }
    }
    debug_assert_eq!(
        keep.iter().filter(|k| **k).count(),
        retained,
        "the keep mask and geo's running retained length must agree"
    );

    let mut out = Vec::with_capacity(retained);
    out.extend(
        coords
            .iter()
            .zip(&keep)
            .filter(|(_, &k)| k)
            .map(|(c, _)| *c),
    );
    out
}

/// `geo`'s `Euclidean.distance` from a point to the segment `start`-`end`, the
/// same operations in the same order, but for a square root in place of
/// `hypot`, whose last bit depends on the platform. PERF: the segment's
/// length is taken once and not for every point.
fn segment_distance(
    start: geo::Coord<f64>,
    end: geo::Coord<f64>,
) -> impl Fn(geo::Coord<f64>) -> f64 {
    let (dx, dy) = (end.x - start.x, end.y - start.y);
    let d_squared = dx * dx + dy * dy;
    let length = d_squared.sqrt();
    let to = |p: geo::Coord<f64>, q: geo::Coord<f64>| {
        let (dx, dy) = (q.x - p.x, q.y - p.y);
        (dx * dx + dy * dy).sqrt()
    };
    move |p| {
        if start == end {
            return to(p, start);
        }
        let r = ((p.x - start.x) * dx + (p.y - start.y) * dy) / d_squared;
        if r <= 0.0 {
            return to(p, start);
        }
        if r >= 1.0 {
            return to(p, end);
        }
        let s = ((start.y - p.y) * dx - (start.x - p.x) * dy) / d_squared;
        s.abs() * length
    }
}

/// [`rdp_coords`] over a LineString — the drop-in for `geo`'s
/// `LineString::simplify`.
#[inline]
fn rdp_linestring(ls: &LineString<f64>, epsilon: f64) -> LineString<f64> {
    LineString::new(rdp_coords(&ls.0, epsilon, RDP_MIN_LINE))
}

/// [`rdp_coords`] over every ring — the drop-in for `geo`'s
/// `Polygon::simplify` (which uses the ring floor, not the line one) —
/// or, under `pins`, [`rdp_ring_pinned`].
fn rdp_polygon(poly: &Polygon<f64>, epsilon: f64, pins: Option<&JunctionNodes>) -> Polygon<f64> {
    let ring = |r: &LineString<f64>| {
        LineString::new(match pins {
            Some(pins) => rdp_ring_pinned(&r.0, epsilon, pins),
            None => rdp_coords(&r.0, epsilon, RDP_MIN_RING),
        })
    };
    Polygon::new(
        ring(poly.exterior()),
        poly.interiors().iter().map(ring).collect(),
    )
}

/// RDP over an open span whose endpoints are kept, run in the span's
/// canonical direction (#802): the one whose coordinate sequence is
/// lexicographically smaller. A span two rings share in opposite windings
/// is then the same input, so it comes out bit-identical in both.
///
/// Tippecanoe's `douglas_peucker` (clip.cpp) orients each subproblem from
/// its smaller endpoint and breaks distance ties toward the smaller vertex.
/// Orienting the whole span once gives the same symmetry: every subproblem
/// is then the same in both rings.
///
/// DIVERGENCE FROM TIPPECANOE: tippecanoe rounds each distance to 1/16 of a
/// tile unit so that both directions agree; one orientation runs the same
/// f64 arithmetic in both rings, so exact distances already agree.
fn rdp_span_canonical(span: &[geo::Coord<f64>], epsilon: f64) -> Vec<geo::Coord<f64>> {
    let n = span.len();
    let reversed_smaller = (0..n / 2)
        .map(|i| {
            let (a, b) = (span[i], span[n - 1 - i]);
            a.x.partial_cmp(&b.x)
                .and_then(|o| Some(o.then(a.y.partial_cmp(&b.y)?)))
                .unwrap_or(std::cmp::Ordering::Equal)
        })
        .find(|o| o.is_ne())
        .is_some_and(|o| o.is_gt());
    if !reversed_smaller {
        return rdp_coords(span, epsilon, RDP_MIN_LINE);
    }
    let reversed: Vec<_> = span.iter().rev().copied().collect();
    let mut out = rdp_coords(&reversed, epsilon, RDP_MIN_LINE);
    out.reverse();
    out
}

/// A closed ring simplified span by span between its pins (#802), each span
/// by [`rdp_span_canonical`]. The pins are kept, so the ring's floor is the
/// pins pass 1 forced (start and two far points), not [`RDP_MIN_RING`]. A
/// ring with no pin (none of its vertices reached pass 1) falls back to
/// [`rdp_coords`].
fn rdp_ring_pinned(
    ring: &[geo::Coord<f64>],
    epsilon: f64,
    pins: &JunctionNodes,
) -> Vec<geo::Coord<f64>> {
    let n = ring.len().saturating_sub(1); // distinct vertices of the closed ring
    let pinned: Vec<usize> = (0..n).filter(|&i| pins.contains(ring[i])).collect();
    if epsilon <= 0.0 || n < 3 || pinned.is_empty() {
        return rdp_coords(ring, epsilon, RDP_MIN_RING);
    }
    let mut out = Vec::with_capacity(ring.len());
    let mut span = Vec::new();
    for (w, &a) in pinned.iter().enumerate() {
        let b = pinned.get(w + 1).copied().unwrap_or(pinned[0] + n);
        span.clear();
        span.extend((a..=b).map(|i| ring[i % n]));
        let kept = rdp_span_canonical(&span, epsilon);
        out.extend_from_slice(&kept[..kept.len() - 1]);
    }
    out.push(out[0]);
    out
}

/// Bounding-box diagonal of a LineString (`0.0` if empty / a single point).
#[inline]
fn linestring_diag(ls: &LineString<f64>) -> f64 {
    ls.bounding_rect().map(rect_diag).unwrap_or(0.0)
}

/// Bounding-box diagonal of a Polygon (`0.0` if degenerate).
#[inline]
fn polygon_diag(poly: &Polygon<f64>) -> f64 {
    poly.bounding_rect().map(rect_diag).unwrap_or(0.0)
}

/// Simplify a single LineString, returning `None` when it should be dropped:
/// degenerate (`< 2` points or all coincident) or below the visibility gate.
/// Also reports whether the result is value-identical to the input. Vertex
/// counts prefilter the comparison; equality is checked in release builds
/// before the cascade is allowed to share the input's allocation (#556).
///
/// Adapted from `crate::simplify`'s degenerate-linestring guard (which returns
/// the input unchanged for `< 2` points to avoid a `geo::Simplify` panic);
/// here the level path instead *drops* sub-visible lines and reports it.
fn simplify_linestring_checked(ls: &LineString<f64>, tol: f64) -> Option<(LineString<f64>, bool)> {
    if ls.0.len() < MIN_LINESTRING_POINTS {
        return None;
    }
    let diag = linestring_diag(ls);
    // All points coincide (diag == 0 ⇒ < 2 distinct points) or the whole
    // feature is finer than the level tolerance.
    if diag < tol {
        return None;
    }
    let simplified = rdp_linestring(ls, tol);
    if simplified.0.len() < MIN_LINESTRING_POINTS || linestring_diag(&simplified) <= 0.0 {
        return None;
    }
    let unchanged = simplified.0.len() == ls.0.len() && simplified == *ls;
    Some((simplified, unchanged))
}

/// Number of epsilon halvings tried when RDP produces an invalid
/// (self-intersecting) candidate before giving up and keeping the original
/// geometry. Attempts run at `tol, tol/2, tol/4, tol/8`.
const INVALID_RETRY_HALVINGS: u32 = 3;

/// Vertex cap above which the RDP candidate skips `geo`'s validity check and
/// is assumed valid.
///
/// # Why (issue #242)
///
/// `geo::algorithm::validation`'s per-ring simplicity test is **O(V²)** in
/// ring vertex count. A fine-GSD cascade step over a continental admin
/// polygon hands it a candidate with hundreds of thousands of vertices —
/// gdb sampling showed a single rayon worker pinned inside
/// `linestring_has_self_intersection` for the entire "convert wall" (~450 s
/// per level per feature at 300 K vertices, × every fine level), which is
/// exactly the export-side pathology capped in `clip.rs`
/// (`MAX_SELF_INTERSECT_VERTS`, issue #237).
///
/// [`polygon_is_valid`] no longer pays O(V²) on ordinary rings, but the cap
/// stays: lifting it would change which candidates are kept, so the output.
///
/// # Why assuming valid is the right default above the cap
///
/// A candidate only stays huge when the epsilon was small relative to the
/// ring's detail, i.e. RDP removed few, near-collinear vertices from input
/// we already assume valid — the *least* likely candidate to have acquired a
/// crossing. The expensive-to-check case and the low-risk case coincide.
/// A giant candidate that *did* acquire a crossing is stored in the level
/// as is, which the overviews spec explicitly permits (geometry validity is
/// not a conformance requirement, `OVERVIEWS_SPEC` § "validity") and matches
/// tippecanoe, which never validates simplification output. It does not
/// reach a tile invalid: every polygon is checked and repaired again in
/// tile space after quantization (`mvt::tile_polygon`, #748), so this check
/// is only a fast path that picks a tolerance needing no repair. Everything
/// at or below the cap is validated exactly as before.
const MAX_VALIDATION_VERTS: usize = 2_048;

/// Total vertices across the polygon's exterior and interior rings.
fn polygon_vertex_count(poly: &Polygon<f64>) -> usize {
    poly.exterior().0.len() + poly.interiors().iter().map(|r| r.0.len()).sum::<usize>()
}

/// `is_valid`, capped: candidates above [`MAX_VALIDATION_VERTS`] total
/// vertices are assumed valid without running the O(V²) scan (#242).
fn capped_is_valid(
    candidate: &Polygon<f64>,
    diagnostics: &crate::diagnostics::Diagnostics,
) -> bool {
    let verts = polygon_vertex_count(candidate);
    if verts > MAX_VALIDATION_VERTS {
        diagnostics.record(crate::diagnostics::Diagnostic::ValidationSkipped { count: 1 });
        log::trace!(
            "overview simplify: skipping O(V²) validity check on {verts}-vertex \
             candidate (cap {MAX_VALIDATION_VERTS}); assuming valid"
        );
        return true;
    }
    polygon_is_valid(candidate)
}

#[cfg(test)]
thread_local! {
    /// Edge pairs handed to the exact segment test, and `relate` calls, made
    /// by [`polygon_is_valid`] on this thread, for the work-count tests.
    static VALIDITY_WORK: std::cell::Cell<(u64, u64)> = const { std::cell::Cell::new((0, 0)) };
}

/// Counts one unit of [`VALIDITY_WORK`] (`relate` selects the second slot).
#[inline]
fn count_validity_work(relate: bool) {
    #[cfg(test)]
    VALIDITY_WORK.with(|w| {
        let (e, r) = w.get();
        w.set(if relate { (e, r + 1) } else { (e + 1, r) });
    });
    #[cfg(not(test))]
    let _ = relate;
}

/// `p.is_valid()` (geo 0.33 `Validation for Polygon`), verdict for verdict.
///
/// geo runs its exact segment predicate on every ordered pair of edges in a
/// ring (O(V²), 22% of convert cycles on FTW Mato Grosso) and a `relate` for
/// each hole against the exterior and against every other hole. Here only
/// edge pairs whose bounding boxes overlap reach the same predicate, and
/// `relate` runs only for a hole whose boundary touches the other ring's (see
/// `holes_valid`). Proven against geo by the differential tests below and
/// `hostile_geometry_eval::overview_polygon_is_valid_matches_geo_on_corpus`.
pub fn polygon_is_valid(p: &Polygon<f64>) -> bool {
    use geo::Intersects;
    if p.exterior().0.is_empty() {
        return true;
    }
    for ring in std::iter::once(p.exterior()).chain(p.interiors()) {
        let c = &ring.0;
        if c.is_empty() {
            continue;
        }
        // geo's three ring checks; their order is moot, any failure is invalid.
        if c.iter().any(|q| !q.x.is_finite() || !q.y.is_finite())
            || 1 + c.windows(2).filter(|w| w[0] != w[1]).count() < 4
        {
            return false;
        }
        // geo tests both orders of every pair of distinct edges and skips a
        // pair that chains end to start. Closed segments that meet have
        // overlapping boxes, so no other pair can intersect.
        if crate::clip::any_edge_pair(c, |a, b| {
            count_validity_work(false);
            a.start != b.end && a.end != b.start && (a.intersects(&b) || b.intersects(&a))
        }) {
            return false;
        }
    }
    holes_valid(p)
}

/// How two rings with area that passed the ring checks lie, for
/// [`holes_valid`].
#[derive(Clone, Copy, PartialEq)]
enum Meet {
    /// No edge meets one of the other ring.
    Apart,
    /// They touch at points, each as a hole may.
    Touch,
    /// They cross, share a length, or touch from the wrong side.
    Invalid,
    /// They touch where a ring repeats a vertex.
    Unknown,
}

/// A ring's neighbours of `p`, a point on its edge `k`: the edge's own ends
/// when `p` is inside it. `None` where a vertex repeats.
fn around(ring: &[geo::Coord<f64>], k: usize, p: geo::Coord<f64>) -> Option<[geo::Coord<f64>; 2]> {
    let n = ring.len() - 1;
    let [prev, next] = if p == ring[k] {
        [ring[(k + n - 1) % n], ring[k + 1]]
    } else if p == ring[k + 1] {
        [ring[k], ring[(k + 2) % n]]
    } else {
        [ring[k], ring[k + 1]]
    };
    (prev != p && next != p).then_some([prev, next])
}

/// Whether a ring's inside at `p`, between its neighbours `prev` and `next`
/// there, holds the direction to `d`, which is along neither. Exact.
fn inside_at(
    ccw: bool,
    [prev, next]: [geo::Coord<f64>; 2],
    p: geo::Coord<f64>,
    d: geo::Coord<f64>,
) -> bool {
    use geo::kernels::{Kernel, Orientation, RobustKernel};
    let (prev, next) = if ccw { (prev, next) } else { (next, prev) };
    let left = |a, b, c| RobustKernel::orient2d(a, b, c) == Orientation::CounterClockwise;
    let (first, second) = (left(prev, p, d), left(p, next, d));
    if left(prev, p, next) {
        first && second
    } else {
        first || second
    }
}

/// How the hole `b`, whose box is `b_box`, lies to `a`: the exterior if
/// `within`, else another hole. `b_box` limits the edges of `a` paired.
///
/// Two simple rings that share no length and cross at no point, neither
/// between vertices nor at one, lie on one side of each other. Where they
/// touch, the neighbours of the touching point say which.
fn meet(a: &LineString<f64>, b: &LineString<f64>, b_box: geo::Rect<f64>, within: bool) -> Meet {
    use geo::Intersects;
    let mut lines: Vec<(usize, geo::Line<f64>)> = a
        .lines()
        .enumerate()
        .filter(|(_, l)| l.bounding_rect().intersects(&b_box))
        .collect();
    let from_a = lines.len();
    if from_a == 0 {
        return Meet::Apart;
    }
    lines.extend(b.lines().enumerate());
    let boxes: Vec<_> = lines
        .iter()
        .map(|(_, l)| {
            let r = l.bounding_rect();
            (r.min().x, r.min().y, r.max().x, r.max().y)
        })
        .collect();
    let mut found = Meet::Apart;
    let mut ccw: Option<[bool; 2]> = None;
    let invalid = crate::box_pairs::any_box_pair(&boxes, |i, j| {
        if (i < from_a) == (j < from_a) {
            return false;
        }
        let ((ka, l), (kb, m)) = (lines[i.min(j)], lines[i.max(j)]);
        count_validity_work(false);
        if !l.intersects(&m) {
            return false;
        }
        let ends = [(l.start, &m), (l.end, &m), (m.start, &l), (m.end, &l)];
        let mut at = ends
            .into_iter()
            .filter_map(|(p, other)| other.intersects(&p).then_some(p));
        // No end on the other edge: they cross.
        let Some(p) = at.next() else {
            return true;
        };
        if at.any(|q| q != p) {
            return true;
        }
        let (Some(near_a), Some(near_b)) = (around(&a.0, ka, p), around(&b.0, kb, p)) else {
            found = Meet::Unknown;
            return false;
        };
        if found == Meet::Apart {
            found = Meet::Touch;
        }
        let [a_ccw, b_ccw] = *ccw.get_or_insert_with(|| {
            use geo::winding_order::{Winding, WindingOrder};
            [a, b].map(|r| r.winding_order() == Some(WindingOrder::CounterClockwise))
        });
        let in_a = near_b.map(|d| inside_at(a_ccw, near_a, p, d));
        if within {
            in_a != [true, true]
        } else {
            in_a != [false, false] || near_a.iter().any(|&d| inside_at(b_ccw, near_b, p, d))
        }
    });
    if invalid {
        Meet::Invalid
    } else {
        found
    }
}

/// geo 0.33's hole checks for a polygon whose rings passed: each hole lies
/// inside the exterior touching it at points only, and no two holes overlap
/// in an area or touch along a line.
///
/// When two rings with area have disjoint boundaries (no pair of their
/// edges meets, by the exact predicate), the `relate` matrix is decided by
/// whether one ring's vertex lies inside the other: a hole inside the
/// exterior is contained with no shared boundary, and two holes neither of
/// which holds the other's vertex are disjoint. Rings that cross, share a
/// length or touch at points are decided by [`meet`]. Every other case runs
/// geo's `relate` exactly as geo does.
fn holes_valid(p: &Polygon<f64>) -> bool {
    use geo::coordinate_position::{coord_pos_relative_to_ring, CoordPos};
    use geo::dimensions::Dimensions;
    use geo::kernels::{Kernel, Orientation, RobustKernel};
    use geo::{Intersects, PreparedGeometry, Relate};
    if p.interiors().iter().all(|r| r.0.is_empty()) {
        return true;
    }
    // Some vertex off the line through the first two: the ring has area.
    let has_area = |r: &LineString<f64>| {
        let c = &r.0;
        let next = c.iter().find(|&&q| q != c[0]);
        next.is_some_and(|&next| {
            c.iter()
                .any(|&q| RobustKernel::orient2d(c[0], next, q) != Orientation::Collinear)
        })
    };
    let boxes: Vec<Option<Rect<f64>>> = p.interiors().iter().map(|r| r.bounding_rect()).collect();
    let exterior = Polygon::new(p.exterior().clone(), vec![]);
    let exterior_area = has_area(p.exterior());
    let mut prepared_exterior = None;
    for (i, hole) in p.interiors().iter().enumerate() {
        // `None` exactly for an empty ring, which geo skips.
        let Some(hole_box) = boxes[i] else {
            continue;
        };
        let hole_area = has_area(hole);
        let met = if exterior_area && hole_area {
            meet(p.exterior(), hole, hole_box, true)
        } else {
            Meet::Unknown
        };
        if met == Meet::Invalid {
            return false;
        }
        if met == Meet::Apart {
            if coord_pos_relative_to_ring(hole.0[0], p.exterior()) != CoordPos::Inside {
                return false;
            }
        } else if met == Meet::Unknown {
            count_validity_work(true);
            let prepared =
                prepared_exterior.get_or_insert_with(|| PreparedGeometry::from(&exterior));
            let hole = Polygon::new(hole.clone(), vec![]);
            let m = prepared.relate(&PreparedGeometry::from(&hole));
            if !m.is_contains()
                || m.get(CoordPos::OnBoundary, CoordPos::OnBoundary) == Dimensions::OneDimensional
            {
                return false;
            }
        }
        let hole_polygon = Polygon::new(hole.clone(), vec![]);
        let mut prepared_hole = None;
        for (other, other_box) in p.interiors().iter().zip(&boxes).skip(i + 1) {
            let Some(other_box) = *other_box else {
                continue;
            };
            if !hole_box.intersects(&other_box) {
                continue;
            }
            let met = if hole_area && has_area(other) {
                meet(hole, other, other_box, false)
            } else {
                Meet::Unknown
            };
            if met == Meet::Invalid {
                return false;
            }
            if met == Meet::Touch {
                continue;
            }
            if met == Meet::Apart {
                // Apart, or one inside the other.
                if coord_pos_relative_to_ring(hole.0[0], other) == CoordPos::Outside
                    && coord_pos_relative_to_ring(other.0[0], hole) == CoordPos::Outside
                {
                    continue;
                }
                return false;
            }
            count_validity_work(true);
            let other = Polygon::new(other.clone(), vec![]);
            let m = prepared_hole
                .get_or_insert_with(|| PreparedGeometry::from(&hole_polygon))
                .relate(&other);
            if m.get(CoordPos::Inside, CoordPos::Inside) == Dimensions::TwoDimensional
                || m.get(CoordPos::OnBoundary, CoordPos::OnBoundary) == Dimensions::OneDimensional
            {
                return false;
            }
        }
    }
    true
}

/// Whether the candidate is value-identical to the original. Ring and
/// vertex counts reject changed shapes cheaply; value equality then guards
/// both the redundant-validation shortcut and cascade allocation sharing
/// in release builds (#556). The comparison is computed once and reused by
/// the caller and [`CascadeFold::step`].
fn polygon_unchanged(candidate: &Polygon<f64>, original: &Polygon<f64>) -> bool {
    candidate.exterior().0.len() == original.exterior().0.len()
        && candidate.interiors().len() == original.interiors().len()
        && candidate
            .interiors()
            .iter()
            .zip(original.interiors())
            .all(|(a, b)| a.0.len() == b.0.len())
        && candidate == original
}

/// Simplify a Polygon in world space with ring-validity guards.
///
/// - Below the visibility gate ⇒ collapse (drop, or representative point when
///   `collapse` is set).
/// - Rings are simplified via [`rdp_polygon`] (geo-identical RDP, which keeps each ring at
///   `>= 4` points, matching `MIN_POLYGON_RING_POINTS`); interior rings that
///   fall below the gate are dropped.
/// - If the exterior collapses (too few points or sub-tolerance area) ⇒
///   collapse.
/// - If RDP introduces an invalid (self-intersecting) polygon:
///   - `repair` **off** (pre-#218 behavior): retry with a progressively
///     halved epsilon ([`INVALID_RETRY_HALVINGS`] retries): a smaller
///     tolerance keeps more vertices and usually restores validity while
///     still shedding sub-tolerance detail. Only when every retry fails is
///     the original geometry kept verbatim (boundary-preserving last resort,
///     counted in [`crate::diagnostics::Diagnostic::FullResolutionFallback`]).
///   - `repair` **on** (cascade path, #218): no retries — the candidate's
///     self-crossings are resolved into their valid even-odd interpretation
///     ([`repair_polygon_ioverlay`]), with repaired parts re-gated. A
///     full-resolution fallback here would poison every coarser cascade step
///     for the feature, and the epsilon retries were the profiled waste
///     (4× RDP + `is_valid` on near-full-resolution rings).
///
/// Validation-cost notes (H3(c) profile, lever 3): the candidate skips
/// `is_valid()` entirely when RDP removed no vertices (identical to the
/// assumed-valid input), and the original is **never** re-validated — the old
/// code ran a full-resolution `is_valid()` on the fallback path, which was
/// ~96% of coarse-level simplification cost. A consequence: an *invalid
/// source* polygon whose candidates all fail validation is now kept verbatim
/// (like the canonical level does) instead of being collapsed/dropped.
///
/// Only [`simplify_polygon_impl_checked`] is used outside tests now (#499);
/// this thin wrapper is kept for the tests below that don't care about the
/// `unchanged` flag.
#[cfg(test)]
fn simplify_polygon_impl(
    poly: &Polygon<f64>,
    tol: f64,
    mode: CollapseMode,
    repair: bool,
) -> Simplified {
    simplify_polygon_impl_checked(
        poly,
        tol,
        tol,
        mode,
        repair,
        &crate::diagnostics::Diagnostics::default(),
        poly,
        None,
    )
    .0
}

/// Like `simplify_polygon_impl`, but also reports whether the kept
/// geometry is value-identical to `poly` (#499): `true` for the
/// RDP-removed-nothing candidate ([`polygon_unchanged`]) and the
/// full-resolution fallback (both literally the same rings as `poly`);
/// `false` for every collapse, repair, or vertex-removing candidate. Feeds
/// the cascade fold's Arc-sharing decision ([`CascadeFold`]).
///
/// `side` is the placeholder side a collapse under
/// [`CollapseMode::Square`] emits ([`placeholder_side`]); the RDP epsilon and
/// the gates stay at `tol`.
#[expect(
    clippy::too_many_arguments,
    reason = "#802: the junction pins ride with the level parameters"
)]
fn simplify_polygon_impl_checked(
    poly: &Polygon<f64>,
    tol: f64,
    side: f64,
    mode: CollapseMode,
    repair: bool,
    diagnostics: &crate::diagnostics::Diagnostics,
    source: &Polygon<f64>,
    pins: Option<&JunctionNodes>,
) -> (Simplified, bool) {
    if polygon_diag(poly) < tol {
        return (
            collapse_polygon(if mode.is_square() { source } else { poly }, mode, side),
            false,
        );
    }

    // Gates are level properties, so they stay at `tol` even when the RDP
    // epsilon backs off below it.
    let min_area = tol * tol;

    let attempts = if repair {
        1
    } else {
        INVALID_RETRY_HALVINGS + 1
    };
    let mut eps = tol;
    let mut invalid_candidate: Option<Polygon<f64>> = None;
    for _ in 0..attempts {
        let simplified = rdp_polygon(poly, eps, pins);

        // Drop interior rings that collapsed below the gate.
        let interiors: Vec<LineString<f64>> = simplified
            .interiors()
            .iter()
            .filter(|ring| linestring_diag(ring) >= tol)
            .cloned()
            .collect();

        let exterior = simplified.exterior().clone();
        let candidate = Polygon::new(exterior, interiors);

        // Exterior collapse: too few points, or area smaller than a
        // tolerance-sized cell (catches slivers / zero-area rings).
        if candidate.exterior().0.len() < MIN_POLYGON_RING_POINTS
            || candidate.unsigned_area() < min_area
        {
            return (
                collapse_polygon(if mode.is_square() { source } else { poly }, mode, side),
                false,
            );
        }

        let unchanged = polygon_unchanged(&candidate, poly);
        // #802: under pins the candidate is kept as is. A retry at a smaller
        // epsilon or an even-odd repair would move this polygon's side of a
        // shared border and not its neighbour's; the tile-space repair
        // (`mvt::tile_polygon`) resolves any crossing after quantization.
        if unchanged || pins.is_some() || capped_is_valid(&candidate, diagnostics) {
            return (Simplified::Keep(Geometry::Polygon(candidate)), unchanged);
        }
        diagnostics.record(crate::diagnostics::Diagnostic::InvalidAfterSimplify { count: 1 });
        invalid_candidate = Some(candidate);
        eps *= 0.5;
    }

    if repair {
        let candidate = invalid_candidate.expect("loop ran at least once");
        if let Some(repaired) = repair_candidate(&candidate, tol, min_area, diagnostics) {
            log::trace!(
                "overview simplify: repaired self-intersecting RDP candidate \
                 instead of keeping full resolution"
            );
            return (Simplified::Keep(repaired), false);
        }
        // Repair left nothing above the gates (self-canceling sliver).
        return (
            collapse_polygon(if mode.is_square() { source } else { poly }, mode, side),
            false,
        );
    }

    // Every retry self-intersected: keep the original geometry rather than
    // emit an invalid ring.
    diagnostics.record(crate::diagnostics::Diagnostic::FullResolutionFallback { count: 1 });
    log::trace!(
        "overview simplify: RDP candidate invalid after {} epsilon retries; \
         keeping full-resolution geometry",
        INVALID_RETRY_HALVINGS + 1
    );
    (Simplified::Keep(Geometry::Polygon(poly.clone())), true)
}

/// Remove vertices and nothing else, part by part and ring by ring: a part or
/// ring under `tol` keeps its own geometry, since it can still span tile
/// units. `None` when there is nothing to simplify: a zero tolerance, points,
/// or a collection, which keeps its members.
pub(crate) fn simplify_vertices_only(
    geom: &Geometry<f64>,
    tol: f64,
    pins: Option<&JunctionNodes>,
    diagnostics: &crate::diagnostics::Diagnostics,
) -> Option<Geometry<f64>> {
    if tol <= 0.0 {
        return None;
    }
    let line = |ls| simplify_line_vertices_only(ls, tol);
    let polygon = |p| simplify_polygon_vertices_only(p, tol, pins, diagnostics);
    match geom {
        Geometry::LineString(ls) => Some(Geometry::LineString(line(ls))),
        Geometry::MultiLineString(m) => Some(Geometry::MultiLineString(MultiLineString::new(
            m.0.iter().map(line).collect(),
        ))),
        Geometry::Polygon(p) => Some(Geometry::Polygon(polygon(p))),
        Geometry::MultiPolygon(m) => Some(Geometry::MultiPolygon(MultiPolygon::new(
            m.0.iter().map(polygon).collect(),
        ))),
        _ => None,
    }
}

/// The finest level's line simplification (#814): RDP, keeping the original
/// line where [`simplify_for_level`] would drop it as under the tolerance or
/// degenerate.
pub(crate) fn simplify_line_vertices_only(ls: &LineString<f64>, tol: f64) -> LineString<f64> {
    simplify_linestring_checked(ls, tol).map_or_else(|| ls.clone(), |(out, _)| out)
}

/// The finest level's simplification (#814, `--max-zoom-simplify-factor`):
/// removes vertices and nothing else. A ring whose simplified form would
/// collapse (too few points, or under `tol²` of area) keeps its original
/// ring, where
/// [`simplify_for_level`] would drop it or collapse the polygon. A candidate
/// still invalid after the epsilon retries (a ring crossing, a hole the
/// simplified shell no longer holds) keeps the original polygon, where the
/// cascade would repair it and could drop a lobe. Coarser levels keep
/// [`simplify_for_level`]'s rules. Under `pins` (#802) the rings are cut at
/// them; a polygon that falls back keeps its own border, not its
/// neighbours'.
pub(crate) fn simplify_polygon_vertices_only(
    poly: &Polygon<f64>,
    tol: f64,
    pins: Option<&JunctionNodes>,
    diagnostics: &crate::diagnostics::Diagnostics,
) -> Polygon<f64> {
    // Shells keep their source ring under `tol²` of area. Under pins holes
    // share that gate, so an island and the hole it fills (the same ring)
    // keep or thin it alike; without pins a hole keeps main's diagonal gate.
    let thinned = |ring: &LineString<f64>, original: &LineString<f64>, hole: bool| {
        let collapsed = if hole && pins.is_none() {
            linestring_diag(ring) < tol
        } else {
            Polygon::new(ring.clone(), vec![]).unsigned_area() < tol * tol
        };
        if ring.0.len() < MIN_POLYGON_RING_POINTS || collapsed {
            original.clone()
        } else {
            ring.clone()
        }
    };
    let mut eps = tol;
    for _ in 0..=INVALID_RETRY_HALVINGS {
        let simplified = rdp_polygon(poly, eps, pins);
        let exterior = thinned(simplified.exterior(), poly.exterior(), false);
        let interiors = simplified
            .interiors()
            .iter()
            .zip(poly.interiors())
            .map(|(ring, original)| thinned(ring, original, true))
            .collect();
        let candidate = Polygon::new(exterior, interiors);
        if polygon_unchanged(&candidate, poly) || capped_is_valid(&candidate, diagnostics) {
            return candidate;
        }
        diagnostics.record(crate::diagnostics::Diagnostic::InvalidAfterSimplify { count: 1 });
        eps *= 0.5;
    }
    diagnostics.record(crate::diagnostics::Diagnostic::FullResolutionFallback { count: 1 });
    poly.clone()
}

/// Resolve an invalid RDP candidate's self-crossings into their valid
/// even-odd interpretation, re-applying the level gates per repaired part
/// (a bowtie lobe can fall below the visibility gate its parent passed).
/// Returns `None` when no part survives.
fn repair_candidate(
    candidate: &Polygon<f64>,
    tol: f64,
    min_area: f64,
    diagnostics: &crate::diagnostics::Diagnostics,
) -> Option<Geometry<f64>> {
    let kept: Vec<Polygon<f64>> =
        match crate::ioverlay_clip::repair_polygon_ioverlay(candidate, diagnostics)? {
            Geometry::Polygon(p) => vec![p],
            Geometry::MultiPolygon(mp) => mp.0,
            _ => return None,
        }
        .into_iter()
        .filter(|p| polygon_diag(p) >= tol && p.unsigned_area() >= min_area)
        .collect();
    match kept.len() {
        0 => None,
        1 => Some(Geometry::Polygon(kept.into_iter().next().expect("len 1"))),
        _ => Some(Geometry::MultiPolygon(MultiPolygon::new(kept))),
    }
}

/// Representative point of a polygon: the centroid, falling back to the bbox
/// center, then the first vertex, for degenerate (zero-area) rings whose
/// centroid is undefined. `None` only when the ring has no coordinates.
fn polygon_anchor(poly: &Polygon<f64>) -> Option<Point<f64>> {
    poly.centroid()
        .or_else(|| poly.bounding_rect().map(|r| r.center().into()))
        .or_else(|| poly.exterior().0.first().map(|c| Point::new(c.x, c.y)))
}

/// Deterministic per-feature dither value, uniform in `[0, 1)`, keyed on the
/// world cell of the anchor, in meters (splitmix64 finalizer): hashing the
/// coordinate's bits would re-roll on a flipped last bit.
///
/// # Why a per-feature hash instead of tippecanoe's accumulator
///
/// (Since #384 the write-time dither below is only half the story: polygons
/// a level does not carry at all go through a deterministic per-patch
/// accumulator in `overview::accumulate`, run once on the pass-1 feature
/// table. The dither remains for members that collapse under the tolerance
/// at write time, where the reasoning below still holds.)
///
/// DIVERGENCE FROM TIPPECANOE: tippecanoe's tiny-polygon reduction
/// (clip.cpp, `tiny_polygon` handling; the legacy per-tile pipeline's #85
/// port did the same) walks the features of a tile **serially**,
/// accumulating sub-threshold area and emitting a placeholder square each
/// time the accumulator crosses the threshold. That is exact but
/// order-dependent — unusable here, where three engines (in-memory, serial
/// streaming, pipelined) with different batch boundaries and rayon schedules
/// must produce byte-identical output, and levels have no tile scope to
/// accumulate over. We instead dither **per feature**: a polygon of area `a`
/// below the threshold `T = tol²` survives as a `tol × tol` square with
/// probability `a / T`, decided by this deterministic hash of its anchor
/// coordinates. Expected emitted area equals the true area (`(a/T)·T = a`),
/// so aggregate density stays truthful exactly like tippecanoe's
/// accumulator in expectation — dense blocks emit many squares, isolated
/// barns mostly none — while the decision is a pure function of the feature,
/// independent of engine, ordering, and parallelism. The cascade dithers a
/// collapsing polygon on its canonical part's area and anchor at every step
/// (#749), grouping repair fragments by their source part,
/// so `u` stays fixed while `a/T` shrinks 4× per zoom — survival is
/// monotone fine→coarse, matching the cascade's drop monotonicity.
pub(super) fn dither_u01(x: f64, y: f64) -> f64 {
    let at = crate::world::from_metres(x, y);
    let mut z = (at.x.floor() as i64 ^ (at.y.floor() as i64).rotate_left(32)) as u64;
    z = z.wrapping_add(0x9E37_79B9_7F4A_7C15);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^= z >> 31;
    // Top 53 bits → exact f64 in [0, 1).
    (z >> 11) as f64 / (1u64 << 53) as f64
}

/// A `tol × tol` placeholder square (closed 5-coordinate ring, CCW) centered
/// at `anchor` — the #279 tiny-polygon placeholder.
fn placeholder_square(anchor: Point<f64>, tol: f64) -> Polygon<f64> {
    let h = tol * 0.5;
    let (cx, cy) = (anchor.x(), anchor.y());
    Polygon::new(
        LineString::new(vec![
            geo::Coord {
                x: cx - h,
                y: cy - h,
            },
            geo::Coord {
                x: cx + h,
                y: cy - h,
            },
            geo::Coord {
                x: cx + h,
                y: cy + h,
            },
            geo::Coord {
                x: cx - h,
                y: cy + h,
            },
            geo::Coord {
                x: cx - h,
                y: cy - h,
            },
        ]),
        vec![],
    )
}

/// Area-dithered placeholder square for a below-tolerance polygon (#279):
/// survives as a `side × side` square at the polygon's representative point
/// with probability `min(1, area / side²)` (see [`dither_u01`]). `side` is
/// the level's [`placeholder_side`]: one GSD, floored at one tile unit
/// (#407, #745).
fn squarify_polygon(poly: &Polygon<f64>, side: f64) -> Simplified {
    let Some(anchor) = polygon_anchor(poly) else {
        return Simplified::Dropped;
    };
    let threshold = side * side;
    let p = if threshold > 0.0 {
        (poly.unsigned_area() / threshold).min(1.0)
    } else {
        0.0
    };
    if dither_u01(anchor.x(), anchor.y()) < p {
        Simplified::Keep(Geometry::Polygon(placeholder_square(anchor, side)))
    } else {
        Simplified::Dropped
    }
}

/// Placeholder square for a tiny-polygon accumulator carrier (#384): a
/// square of the level's [`placeholder_side`] at the polygon's
/// representative point — the same square the [`CollapseMode::Square`]
/// dither emits, so the two placeholders are interchangeable to a renderer.
/// `zoom` is the level's recorded zoom (#407). `None` for non-polygonal
/// input.
pub(super) fn carrier_square(
    geom: &Geometry<f64>,
    gsd_meters: f64,
    zoom: Option<u8>,
) -> Option<Geometry<f64>> {
    let anchor = match geom {
        Geometry::Polygon(p) => polygon_anchor(p),
        Geometry::MultiPolygon(mp) => {
            mp.0.iter()
                .max_by(|a, b| a.unsigned_area().total_cmp(&b.unsigned_area()))
                .and_then(polygon_anchor)
        }
        _ => None,
    }?;
    Some(Geometry::Polygon(placeholder_square(
        anchor,
        placeholder_side(gsd_meters, zoom),
    )))
}

/// Resolve a collapsed polygon per the [`CollapseMode`] (#279): drop by
/// default, a representative [`Point`] at the polygon centroid (spec §7.5,
/// `--collapse`), or an area-dithered placeholder square
/// (`--collapse-square`, [`squarify_polygon`] with the placeholder `side`).
fn collapse_polygon(poly: &Polygon<f64>, mode: CollapseMode, side: f64) -> Simplified {
    match mode {
        CollapseMode::Drop => Simplified::Dropped,
        CollapseMode::Point => match polygon_anchor(poly) {
            Some(p) => Simplified::Keep(Geometry::Point(p)),
            None => Simplified::Dropped,
        },
        CollapseMode::Square | CollapseMode::Auto => squarify_polygon(poly, side),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use geo::Validation;
    use geo::{Coord, MultiPoint, Simplify};

    /// #814: the max-zoom simplification only removes vertices. A hole in a
    /// spike the tolerance would cut off keeps its ring, and the shell backs
    /// off until it holds the hole again; a polygon under the tolerance keeps
    /// its exterior instead of collapsing.
    #[test]
    fn vertices_only_never_drops_a_ring() {
        let diagnostics = crate::diagnostics::Diagnostics::default();
        let mut shell: Vec<(f64, f64)> = (0..=10)
            .map(|k| (f64::from(k), if k % 2 == 0 { 0.0 } else { 0.1 }))
            .collect();
        shell.extend([
            (10.0, 10.0),
            (4.4, 10.0),
            (4.2, 10.4),
            (4.0, 10.0),
            (0.0, 10.0),
            (0.0, 0.0),
        ]);
        let hole = LineString::from(vec![
            (4.15, 10.05),
            (4.25, 10.05),
            (4.2, 10.2),
            (4.15, 10.05),
        ]);
        let poly = Polygon::new(LineString::from(shell), vec![hole.clone()]);
        assert!(poly.is_valid());
        let out = simplify_polygon_vertices_only(&poly, 1.0, None, &diagnostics);
        assert!(out.is_valid(), "{out:?}");
        assert_eq!(out.interiors(), std::slice::from_ref(&hole));
        assert!(out.exterior().0.len() < poly.exterior().0.len());
        // The level rule drops that hole.
        let level = simplify_polygon_impl(&poly, 1.0, CollapseMode::Drop, true);
        assert!(
            matches!(&level, Simplified::Keep(Geometry::Polygon(p)) if p.interiors().is_empty()),
            "{level:?}"
        );

        let tiny = Polygon::new(
            LineString::from(vec![
                (0.0, 0.0),
                (0.3, 0.0),
                (0.3, 0.3),
                (0.15, 0.31),
                (0.0, 0.3),
                (0.0, 0.0),
            ]),
            vec![],
        );
        assert_eq!(
            simplify_polygon_vertices_only(&tiny, 1.0, None, &diagnostics),
            tiny
        );
    }

    /// A keep-all step draws a polygon of a few tile units from its source:
    /// its few simplified vertices can round to nothing in the tile.
    #[test]
    fn keep_all_draws_tiny_polygons_from_the_source() {
        let zigzag = |size: f64| {
            let edge = (0..=20).map(|k| {
                let k = f64::from(k);
                (k * size / 20.0, (k % 2.0) * size / 100.0)
            });
            Arc::new(Geometry::Polygon(Polygon::new(
                edge.chain([(size, size), (0.0, size), (0.0, 0.0)])
                    .collect(),
                vec![],
            )))
        };
        let step = |gsd_meters| CascadeStep {
            keep_all: true,
            ..CascadeStep::geom(gsd_meters)
        };
        let run = |source: &Arc<Geometry<f64>>| {
            let mut fold = CascadeFold::new(None);
            let diagnostics = crate::diagnostics::Diagnostics::default();
            let opts = SimplifyOptions::default();
            [5.0, 10.0].map(
                |gsd| match fold.step(source, &step(gsd), &opts, &diagnostics) {
                    FoldStep::Keep { geom, .. } => geom,
                    FoldStep::Dropped => panic!("dropped at {gsd}"),
                },
            )
        };
        let tiny = zigzag(9.0);
        let [fine, coarse] = run(&tiny);
        assert_ne!(fine, tiny, "above one GSD squared: simplified");
        assert_eq!(coarse, tiny, "under it: the source, not the finer level");
    }

    // ---- helpers -----------------------------------------------------------

    /// A long, gently wiggling line in a projected (meter-like) frame.
    fn wiggly_line(n: usize, wobble: f64) -> LineString<f64> {
        LineString::new(
            (0..n)
                .map(|i| Coord {
                    x: i as f64 * 100.0,
                    y: (i as f64 * 0.7).sin() * wobble,
                })
                .collect(),
        )
    }

    fn line_len(g: &Simplified) -> usize {
        match g {
            Simplified::Keep(Geometry::LineString(ls)) => ls.0.len(),
            other => panic!("expected Keep(LineString), got {other:?}"),
        }
    }

    fn square(cx: f64, cy: f64, half: f64) -> Polygon<f64> {
        Polygon::new(
            LineString::new(vec![
                Coord {
                    x: cx - half,
                    y: cy - half,
                },
                Coord {
                    x: cx + half,
                    y: cy - half,
                },
                Coord {
                    x: cx + half,
                    y: cy + half,
                },
                Coord {
                    x: cx - half,
                    y: cy + half,
                },
                Coord {
                    x: cx - half,
                    y: cy - half,
                },
            ]),
            vec![],
        )
    }

    /// #964: without a factor, polygons keep detail down to half a GSD, while
    /// lines keep today's one: at half, dense contours fill up their tiles.
    #[test]
    fn the_default_factor_halves_the_tolerance_for_polygons_only() {
        use geo::CoordsIter;
        let keeps_bump = |polygonal, opts: &SimplifyOptions| {
            // One bump, 700 m off a 100 km edge, at a 1000 m GSD.
            let mut path = vec![(0.0, 0.0), (50_000.0, 700.0), (100_000.0, 0.0)];
            let geom: Geometry<f64> = if polygonal {
                path.extend([(100_000.0, 90_000.0), (0.0, 90_000.0), (0.0, 0.0)]);
                Polygon::new(path.into(), vec![]).into()
            } else {
                LineString::from(path).into()
            };
            let before = geom.coords_count();
            let diagnostics = crate::diagnostics::Diagnostics::silent();
            let out = simplify_for_level(&geom, 1000.0, opts, &diagnostics);
            let Simplified::Keep(out) = out else {
                panic!("kept")
            };
            let mut fold = CascadeFold::new(None);
            let step = CascadeStep {
                gsd_meters: 1000.0,
                zoom: None,
                repr: Representation::Geometry,
                keep_all: true,
            };
            let step = fold.step(&Arc::new(geom), &step, opts, &diagnostics);
            let FoldStep::Keep { geom: thinned, .. } = step else {
                panic!("kept")
            };
            assert_eq!(out.coords_count(), thinned.coords_count(), "both paths");
            out.coords_count() == before
        };
        let defaults = SimplifyOptions::default();
        assert!(keeps_bump(true, &defaults), "a polygon keeps the bump");
        assert!(!keeps_bump(false, &defaults), "a line drops it");
        let one = defaults.with_factor(Some(1.0));
        assert!(
            !keeps_bump(true, &one),
            "an explicit factor is every type's"
        );
        let half = defaults.with_factor(Some(0.5));
        assert!(
            keeps_bump(false, &half),
            "an explicit factor is every type's"
        );
    }

    #[test]
    fn test_tolerance_zero_is_canonical() {
        let opts = SimplifyOptions::default();
        assert_eq!(world_tolerance(0.0, &opts, false), 0.0);
        let zero_factor = SimplifyOptions {
            factor: Some(0.0),
            ..opts
        };
        assert_eq!(world_tolerance(500.0, &zero_factor, false), 0.0);
    }

    // ---- #407: placeholder side floored at one tile unit -------------------

    /// The tile unit follows the zoom the exporter renders the level at: the
    /// recorded zoom when there is one, else the §5.2 inverse of the GSD
    /// rounded to the nearest zoom (`export::zoom_for_level`).
    #[test]
    fn tile_unit_follows_the_export_zoom() {
        use super::super::level::gsd;
        let extent = f64::from(DEFAULT_EXTENT);
        let want = WEBMERC_CIRCUMFERENCE_M / 128.0 / extent;
        assert!((tile_unit_meters(gsd(7), None) - want).abs() < 1e-9);
        // The recorded zoom wins over the GSD (a non-default `--gsd-base`).
        assert!((tile_unit_meters(123.0, Some(7)) - want).abs() < 1e-9);
        // Default base and extent: a unit is a quarter of a GSD.
        assert!((tile_unit_meters(gsd(9), Some(9)) - gsd(9) / 4.0).abs() < 1e-9);
        assert_eq!(export_zoom(1e9, None), 0.0, "floored at z0");
    }

    /// The dither reads the anchor's world cell, not its bits (#870).
    #[test]
    fn a_last_bit_does_not_reroll_the_dither() {
        let (x, y) = (3_211_987.123, 5_912_345.678);
        let u = dither_u01(x, y);
        assert_eq!(dither_u01(x.next_up(), y.next_down()), u);
        assert_ne!(dither_u01(x, y + 1.0), u);
    }

    /// The `--collapse-square` dither emits one-GSD squares whatever the
    /// factor (#745): at factor 0.1 on a z5 level (GSD 1000 m) a collapsing
    /// 50 m field survives as a 1000 m square with probability
    /// 2,500 / 1000², so the expected area is unchanged. On a level whose
    /// GSD is under one tile unit the side is floored at the unit.
    #[test]
    fn square_dither_uses_the_one_gsd_side() {
        let opts = SimplifyOptions {
            factor: Some(0.1),
            collapse: CollapseMode::Square,
            ..SimplifyOptions::default()
        };
        let n = 40_000;
        let mut kept = 0usize;
        for i in 0..n {
            let (cx, cy) = (i as f64 * 1_117.3, (i % 97) as f64 * 733.1);
            let poly = Geometry::Polygon(square(cx, cy, 25.0));
            if let Simplified::Keep(g) = simplify_step_at(
                &poly,
                1000.0,
                None,
                &opts,
                Representation::Geometry,
                &crate::diagnostics::Diagnostics::default(),
                None,
            ) {
                let r = g.bounding_rect().unwrap();
                assert!(
                    (r.width() - 1000.0).abs() < 1e-6,
                    "width {} vs one GSD",
                    r.width()
                );
                kept += 1;
            }
        }
        let p = 2_500.0 / (1000.0 * 1000.0);
        let expected = p * n as f64;
        let sd = (n as f64 * p * (1.0 - p)).sqrt();
        assert!(
            (kept as f64 - expected).abs() < 4.0 * sd,
            "kept {kept} of {n}, expected {expected:.1} ± {sd:.1}"
        );
        // The same GSD recorded at z2 (a `--gsd-base` near 10,000): one unit
        // there is ~2,446 m, wider than the GSD, so that is the side.
        let poly = Geometry::Polygon(square(0.0, 0.0, 25.0));
        let side = placeholder_side(1000.0, Some(2));
        assert!((side - WEBMERC_CIRCUMFERENCE_M / 4.0 / 4096.0).abs() < 1e-9);
        if let Simplified::Keep(g) = simplify_step_at(
            &poly,
            1000.0,
            Some(2),
            &opts,
            Representation::Geometry,
            &crate::diagnostics::Diagnostics::default(),
            None,
        ) {
            assert!((g.bounding_rect().unwrap().width() - side).abs() < 1e-6);
        }
    }

    // ---- tolerance scaling / monotonicity ---------------------------------

    #[test]
    fn test_coarser_gsd_fewer_vertices_monotone() {
        let line = Geometry::LineString(wiggly_line(200, 50.0));
        let opts = SimplifyOptions::default();
        let gsds = [10.0, 50.0, 100.0, 500.0, 2000.0];
        let counts: Vec<usize> = gsds
            .iter()
            .map(|g| {
                line_len(&simplify_for_level(
                    &line,
                    *g,
                    &opts,
                    &crate::diagnostics::Diagnostics::default(),
                ))
            })
            .collect();
        // Monotonically non-increasing as GSD coarsens.
        for w in counts.windows(2) {
            assert!(
                w[0] >= w[1],
                "vertex count should not increase with coarser GSD: {counts:?}"
            );
        }
        // And it should actually reduce somewhere.
        assert!(
            counts.first() > counts.last(),
            "coarsest GSD should reduce vertices vs finest: {counts:?}"
        );
    }

    // ---- points pass through ----------------------------------------------

    #[test]
    fn test_points_pass_through() {
        let opts = SimplifyOptions::default();
        let p = Geometry::Point(Point::new(3.0, 4.0));
        assert_eq!(
            simplify_for_level(
                &p,
                5000.0,
                &opts,
                &crate::diagnostics::Diagnostics::default()
            ),
            Simplified::Keep(p.clone())
        );
        let mp = Geometry::MultiPoint(MultiPoint::new(vec![
            Point::new(1.0, 1.0),
            Point::new(2.0, 2.0),
        ]));
        assert_eq!(
            simplify_for_level(
                &mp,
                5000.0,
                &opts,
                &crate::diagnostics::Diagnostics::default()
            ),
            Simplified::Keep(mp.clone())
        );
    }

    // ---- canonical identity (bit-equal) -----------------------------------

    #[test]
    fn test_canonical_identity_bit_equal() {
        let opts = SimplifyOptions::default();
        let line = Geometry::LineString(wiggly_line(50, 30.0));
        // gsd == 0 => canonical => bit-identical clone.
        match simplify_for_level(
            &line,
            0.0,
            &opts,
            &crate::diagnostics::Diagnostics::default(),
        ) {
            Simplified::Keep(g) => assert_eq!(g, line),
            Simplified::Dropped => panic!("canonical level must not drop"),
        }
        let poly = Geometry::Polygon(square(0.0, 0.0, 1000.0));
        match simplify_for_level(
            &poly,
            0.0,
            &opts,
            &crate::diagnostics::Diagnostics::default(),
        ) {
            Simplified::Keep(g) => assert_eq!(g, poly),
            Simplified::Dropped => panic!("canonical level must not drop"),
        }
    }

    // ---- line drop below visibility ---------------------------------------

    #[test]
    fn test_line_dropped_below_visibility() {
        let opts = SimplifyOptions::default();
        // A 10m-long line at a 1000m GSD is sub-visible => dropped.
        let tiny = Geometry::LineString(LineString::new(vec![
            Coord { x: 0.0, y: 0.0 },
            Coord { x: 10.0, y: 0.0 },
        ]));
        assert_eq!(
            simplify_for_level(
                &tiny,
                1000.0,
                &opts,
                &crate::diagnostics::Diagnostics::default()
            ),
            Simplified::Dropped
        );
        // The same line at a fine 1m GSD survives.
        assert!(matches!(
            simplify_for_level(
                &tiny,
                1.0,
                &opts,
                &crate::diagnostics::Diagnostics::default()
            ),
            Simplified::Keep(_)
        ));
    }

    #[test]
    fn test_single_point_line_dropped() {
        let opts = SimplifyOptions::default();
        let degen = Geometry::LineString(LineString::new(vec![Coord { x: 5.0, y: 5.0 }]));
        assert_eq!(
            simplify_for_level(
                &degen,
                1.0,
                &opts,
                &crate::diagnostics::Diagnostics::default()
            ),
            Simplified::Dropped
        );
        // Two identical points (< 2 distinct) also degenerate.
        let dup = Geometry::LineString(LineString::new(vec![
            Coord { x: 5.0, y: 5.0 },
            Coord { x: 5.0, y: 5.0 },
        ]));
        assert_eq!(
            simplify_for_level(
                &dup,
                1.0,
                &opts,
                &crate::diagnostics::Diagnostics::default()
            ),
            Simplified::Dropped
        );
    }

    #[test]
    fn test_empty_line_dropped() {
        let opts = SimplifyOptions::default();
        let empty = Geometry::LineString(LineString::new(vec![]));
        assert_eq!(
            simplify_for_level(
                &empty,
                1.0,
                &opts,
                &crate::diagnostics::Diagnostics::default()
            ),
            Simplified::Dropped
        );
    }

    // ---- polygon ring validity --------------------------------------------

    #[test]
    fn test_polygon_ring_valid_after_simplify() {
        let opts = SimplifyOptions::default();
        // A many-vertex circle-ish polygon, big enough to survive the gate.
        let coords: Vec<Coord<f64>> = (0..=64)
            .map(|i| {
                let a = i as f64 * std::f64::consts::TAU / 64.0;
                Coord {
                    x: a.cos() * 5000.0,
                    y: a.sin() * 5000.0,
                }
            })
            .collect();
        let poly = Geometry::Polygon(Polygon::new(LineString::new(coords), vec![]));
        match simplify_for_level(
            &poly,
            500.0,
            &opts,
            &crate::diagnostics::Diagnostics::default(),
        ) {
            Simplified::Keep(Geometry::Polygon(p)) => {
                assert!(p.exterior().0.len() >= MIN_POLYGON_RING_POINTS);
                assert_eq!(
                    p.exterior().0.first(),
                    p.exterior().0.last(),
                    "exterior ring must stay closed"
                );
                assert!(p.is_valid(), "simplified polygon must be valid");
                assert!(
                    p.exterior().0.len() < 65,
                    "polygon should actually be simplified"
                );
            }
            other => panic!("expected Keep(Polygon), got {other:?}"),
        }
    }

    #[test]
    fn test_interior_ring_collapse_dropped() {
        let opts = SimplifyOptions::default();
        // Large exterior, tiny hole. At a coarse GSD the hole collapses and
        // must be dropped while the exterior survives.
        let exterior = LineString::new(vec![
            Coord { x: 0.0, y: 0.0 },
            Coord { x: 10000.0, y: 0.0 },
            Coord {
                x: 10000.0,
                y: 10000.0,
            },
            Coord { x: 0.0, y: 10000.0 },
            Coord { x: 0.0, y: 0.0 },
        ]);
        let tiny_hole = LineString::new(vec![
            Coord { x: 100.0, y: 100.0 },
            Coord { x: 105.0, y: 100.0 },
            Coord { x: 105.0, y: 105.0 },
            Coord { x: 100.0, y: 105.0 },
            Coord { x: 100.0, y: 100.0 },
        ]);
        let poly = Geometry::Polygon(Polygon::new(exterior, vec![tiny_hole]));
        match simplify_for_level(
            &poly,
            1000.0,
            &opts,
            &crate::diagnostics::Diagnostics::default(),
        ) {
            Simplified::Keep(Geometry::Polygon(p)) => {
                assert_eq!(p.interiors().len(), 0, "collapsed hole must be dropped");
                assert!(p.is_valid());
            }
            other => panic!("expected Keep(Polygon) with no interiors, got {other:?}"),
        }
    }

    #[test]
    fn test_polygon_collapse_default_drop_vs_optin_point() {
        // A 20m square at a 5000m GSD collapses.
        let poly = Geometry::Polygon(square(1000.0, 2000.0, 10.0));

        // Default: dropped.
        let drop_opts = SimplifyOptions::default();
        assert_eq!(
            simplify_for_level(
                &poly,
                5000.0,
                &drop_opts,
                &crate::diagnostics::Diagnostics::default()
            ),
            Simplified::Dropped
        );

        // Opt-in collapse: representative point near the square's center.
        let collapse_opts = SimplifyOptions {
            collapse: CollapseMode::Point,
            ..Default::default()
        };
        match simplify_for_level(
            &poly,
            5000.0,
            &collapse_opts,
            &crate::diagnostics::Diagnostics::default(),
        ) {
            Simplified::Keep(Geometry::Point(pt)) => {
                assert!((pt.x() - 1000.0).abs() < 1.0);
                assert!((pt.y() - 2000.0).abs() < 1.0);
            }
            other => panic!("expected Keep(Point), got {other:?}"),
        }
    }

    #[test]
    fn test_sliver_polygon_collapses() {
        let opts = SimplifyOptions::default();
        // Degenerate zero-width sliver (all points collinear).
        let sliver = Polygon::new(
            LineString::new(vec![
                Coord { x: 0.0, y: 0.0 },
                Coord { x: 1000.0, y: 0.0 },
                Coord { x: 2000.0, y: 0.0 },
                Coord { x: 0.0, y: 0.0 },
            ]),
            vec![],
        );
        assert_eq!(
            simplify_for_level(
                &Geometry::Polygon(sliver),
                100.0,
                &opts,
                &crate::diagnostics::Diagnostics::default()
            ),
            Simplified::Dropped
        );
    }

    // ---- invalid-candidate progressive retry -------------------------------

    /// A polygon whose RDP output at `tol = 4` self-intersects: a square with
    /// a shallow downward notch in the bottom edge and a thin finger from the
    /// top descending into the notch pocket. RDP at 4 removes the sub-tolerance
    /// notch, leaving the finger tip below the straightened bottom edge (the
    /// finger edges then cross it). At `tol = 2` the notch survives and the
    /// ring is valid again. The sub-tolerance wobble vertices on the right and
    /// left edges are removed at *both* tolerances, so the epsilon-backoff
    /// retry still yields a genuinely simplified (not full-resolution) result.
    fn notch_finger_polygon() -> Polygon<f64> {
        let c = |x: f64, y: f64| Coord { x, y };
        Polygon::new(
            LineString::new(vec![
                c(0.0, 0.0),
                c(45.0, 0.0),
                c(50.0, -3.0),
                c(55.0, 0.0),
                c(100.0, 0.0),
                c(100.1, 30.0), // sub-tolerance wobble (removed at tol >= ~0.1)
                c(100.0, 60.0),
                c(99.9, 80.0), // sub-tolerance wobble
                c(100.0, 100.0),
                c(52.0, 100.0),
                c(50.0, -1.0),
                c(48.0, 100.0),
                c(0.0, 100.0),
                c(0.1, 50.0), // sub-tolerance wobble
                c(0.0, 0.0),
            ]),
            vec![],
        )
    }

    #[test]
    fn test_invalid_rdp_candidate_retries_to_simplified_valid() {
        let poly = notch_finger_polygon();
        let orig_len = poly.exterior().0.len();
        assert!(poly.is_valid(), "fixture must start valid");
        assert!(
            !poly.simplify(4.0).is_valid(),
            "fixture must self-intersect at the full tolerance (precondition)"
        );

        // gsd 4 m in EPSG:3857 (meters) with factor 1.0 => tol = 4.0.
        // cascade off pins the pre-#218 epsilon-retry behavior.
        let opts = SimplifyOptions {
            cascade: false,
            ..SimplifyOptions::default()
        };
        match simplify_for_level(
            &Geometry::Polygon(poly),
            4.0,
            &opts,
            &crate::diagnostics::Diagnostics::default(),
        ) {
            Simplified::Keep(Geometry::Polygon(p)) => {
                assert!(
                    p.is_valid(),
                    "retry output must be valid, got {:?}",
                    p.exterior()
                );
                assert!(
                    p.exterior().0.len() < orig_len,
                    "retry output must be simplified, not the full-resolution \
                     fallback ({} !< {orig_len})",
                    p.exterior().0.len()
                );
            }
            other => panic!("expected Keep(Polygon), got {other:?}"),
        }
    }

    #[test]
    fn test_invalid_rdp_candidate_repaired_when_cascade() {
        let diagnostics = crate::diagnostics::Diagnostics::default();

        let poly = notch_finger_polygon();
        let orig_len = poly.exterior().0.len();
        assert!(
            !poly.simplify(4.0).is_valid(),
            "fixture must self-intersect at the full tolerance (precondition)"
        );

        // cascade on (default): the invalid candidate is repaired in one
        // pass instead of epsilon-retried or kept at full resolution.
        let opts = SimplifyOptions::default();
        let fallbacks_before =
            diagnostics.count(&crate::diagnostics::Diagnostic::FullResolutionFallback { count: 0 });
        match simplify_for_level(&Geometry::Polygon(poly), 4.0, &opts, &diagnostics) {
            Simplified::Keep(g) => {
                assert!(g.is_valid(), "repaired output must be valid, got {g:?}");
                let out_len: usize = match &g {
                    Geometry::Polygon(p) => p.exterior().0.len(),
                    Geometry::MultiPolygon(mp) => mp.0.iter().map(|p| p.exterior().0.len()).sum(),
                    other => panic!("expected (Multi)Polygon, got {other:?}"),
                };
                assert!(
                    out_len < orig_len,
                    "repaired output must be simplified, not the \
                     full-resolution fallback ({out_len} !< {orig_len})"
                );
            }
            other => panic!("expected Keep, got {other:?}"),
        }
        assert_eq!(
            diagnostics.count(&crate::diagnostics::Diagnostic::FullResolutionFallback { count: 0 }),
            fallbacks_before,
            "repair path must never count a full-resolution fallback"
        );
    }

    // ---- cascading simplification (#218) -----------------------------------

    #[test]
    fn test_cascade_default_on() {
        assert!(SimplifyOptions::default().cascade);
    }

    /// Full-geometry cascade steps from plain GSDs (test shorthand).
    fn geom_steps(gsds: &[f64]) -> Vec<CascadeStep> {
        gsds.iter().map(|&g| CascadeStep::geom(g)).collect()
    }

    #[test]
    fn test_cascade_empty_chain_is_identity() {
        let g = Geometry::LineString(wiggly_line(50, 10.0));
        assert_eq!(
            simplify_cascade(
                &g,
                &[],
                &SimplifyOptions::default(),
                &crate::diagnostics::Diagnostics::default()
            ),
            Simplified::Keep(g.clone())
        );
    }

    #[test]
    fn test_cascade_single_step_matches_direct() {
        let g = Geometry::LineString(wiggly_line(200, 30.0));
        let opts = SimplifyOptions::default();
        assert_eq!(
            simplify_cascade(
                &g,
                &geom_steps(&[100.0]),
                &opts,
                &crate::diagnostics::Diagnostics::default()
            ),
            simplify_for_level(
                &g,
                100.0,
                &opts,
                &crate::diagnostics::Diagnostics::default()
            )
        );
    }

    #[test]
    fn test_cascade_vertices_subset_of_canonical() {
        // RDP keeps a vertex subset; the fold composes subsets, so every
        // cascaded vertex must be a canonical vertex.
        let canonical = wiggly_line(400, 60.0);
        let canonical_set: Vec<Coord<f64>> = canonical.0.clone();
        let g = Geometry::LineString(canonical);
        let opts = SimplifyOptions::default();
        match simplify_cascade(
            &g,
            &geom_steps(&[25.0, 50.0, 100.0]),
            &opts,
            &crate::diagnostics::Diagnostics::default(),
        ) {
            Simplified::Keep(Geometry::LineString(out)) => {
                assert!(out.0.len() < canonical_set.len(), "chain must simplify");
                for c in &out.0 {
                    assert!(
                        canonical_set.contains(c),
                        "cascaded vertex {c:?} not in canonical geometry"
                    );
                }
            }
            other => panic!("expected Keep(LineString), got {other:?}"),
        }
    }

    #[test]
    fn test_cascade_drop_short_circuits() {
        // A feature below the gate at the *finest* chain step is dropped for
        // the coarser target too (monotone drops).
        let tiny = Geometry::LineString(LineString::new(vec![
            Coord { x: 0.0, y: 0.0 },
            Coord { x: 10.0, y: 0.0 },
        ]));
        let opts = SimplifyOptions::default();
        assert_eq!(
            simplify_cascade(
                &tiny,
                &geom_steps(&[1000.0, 5000.0]),
                &opts,
                &crate::diagnostics::Diagnostics::default()
            ),
            Simplified::Dropped
        );
    }

    // ---- zoom-band point representation (#317) ------------------------------

    #[test]
    fn test_simplify_step_point_repr_polygon_to_centroid() {
        let opts = SimplifyOptions::default();
        // A LARGE polygon (well above every gate) still becomes a point on a
        // point-representation step — the band is unconditional, not tied to
        // the visibility gate like --collapse.
        let poly = Geometry::Polygon(square(1000.0, 2000.0, 5000.0));
        match simplify_step(
            &poly,
            100.0,
            &opts,
            Representation::Point,
            &crate::diagnostics::Diagnostics::default(),
        ) {
            Simplified::Keep(Geometry::Point(pt)) => {
                assert!((pt.x() - 1000.0).abs() < 1e-9);
                assert!((pt.y() - 2000.0).abs() < 1e-9);
            }
            other => panic!("expected Keep(Point), got {other:?}"),
        }
        // point_repr = false is exactly simplify_for_level.
        assert_eq!(
            simplify_step(
                &poly,
                100.0,
                &opts,
                Representation::Geometry,
                &crate::diagnostics::Diagnostics::default()
            ),
            simplify_for_level(
                &poly,
                100.0,
                &opts,
                &crate::diagnostics::Diagnostics::default()
            )
        );
    }

    #[test]
    fn test_simplify_step_point_repr_multipolygon_to_centroid() {
        let opts = SimplifyOptions::default();
        let mp = Geometry::MultiPolygon(MultiPolygon::new(vec![
            square(0.0, 0.0, 1000.0),
            square(4000.0, 0.0, 1000.0),
        ]));
        match simplify_step(
            &mp,
            100.0,
            &opts,
            Representation::Point,
            &crate::diagnostics::Diagnostics::default(),
        ) {
            Simplified::Keep(Geometry::Point(pt)) => {
                assert!((pt.x() - 2000.0).abs() < 1e-9, "centroid x, got {}", pt.x());
                assert!(pt.y().abs() < 1e-9);
            }
            other => panic!("expected Keep(Point), got {other:?}"),
        }
    }

    #[test]
    fn test_simplify_step_point_repr_sub_gate_polygon_kept_as_point() {
        // A polygon far below the visibility gate is DROPPED by normal
        // simplification but KEPT as a point on a point step: a dot is
        // always visible.
        let opts = SimplifyOptions::default();
        let tiny = Geometry::Polygon(square(50.0, 50.0, 10.0));
        assert_eq!(
            simplify_for_level(
                &tiny,
                5000.0,
                &opts,
                &crate::diagnostics::Diagnostics::default()
            ),
            Simplified::Dropped
        );
        assert!(matches!(
            simplify_step(
                &tiny,
                5000.0,
                &opts,
                Representation::Point,
                &crate::diagnostics::Diagnostics::default()
            ),
            Simplified::Keep(Geometry::Point(_))
        ));
    }

    #[test]
    fn test_simplify_step_point_repr_lines_and_points_unaffected() {
        let opts = SimplifyOptions::default();
        // Lines keep the normal simplification path (the band selects the
        // POLYGON representation only).
        let line = Geometry::LineString(wiggly_line(200, 50.0));
        assert_eq!(
            simplify_step(
                &line,
                100.0,
                &opts,
                Representation::Point,
                &crate::diagnostics::Diagnostics::default()
            ),
            simplify_for_level(
                &line,
                100.0,
                &opts,
                &crate::diagnostics::Diagnostics::default()
            )
        );
        // Points pass through untouched.
        let p = Geometry::Point(Point::new(3.0, 4.0));
        assert_eq!(
            simplify_step(
                &p,
                5000.0,
                &opts,
                Representation::Point,
                &crate::diagnostics::Diagnostics::default()
            ),
            Simplified::Keep(p.clone())
        );
    }

    #[test]
    fn test_cascade_point_band_shares_one_point_across_coarser_steps() {
        let opts = SimplifyOptions::default();
        // Chain fine→coarse: two geometry steps, then the band boundary
        // (point step), then a coarser point step. The polygon collapses at
        // the boundary and the SAME point flows through the coarser step.
        let poly = Geometry::Polygon(square(500.0, -300.0, 5000.0));
        let steps = [
            CascadeStep::geom(50.0),
            CascadeStep::geom(100.0),
            CascadeStep::point(200.0),
            CascadeStep::point(400.0),
        ];
        let at_boundary = simplify_cascade(
            &poly,
            &steps[..3],
            &opts,
            &crate::diagnostics::Diagnostics::default(),
        );
        let at_coarser = simplify_cascade(
            &poly,
            &steps,
            &opts,
            &crate::diagnostics::Diagnostics::default(),
        );
        match (&at_boundary, &at_coarser) {
            (Simplified::Keep(Geometry::Point(a)), Simplified::Keep(Geometry::Point(b))) => {
                assert_eq!(a, b, "band levels must share the boundary point");
            }
            other => panic!("expected two Keep(Point), got {other:?}"),
        }
    }

    /// THE cascade-revival anchor (#317): a polygon too small to survive the
    /// fine geometry steps must still appear at the coarse point-band step,
    /// derived from canonical geometry — otherwise cascading silently
    /// empties the band (the open-buildings failure mode).
    #[test]
    fn test_cascade_point_step_revives_dropped_geometry() {
        let opts = SimplifyOptions::default();
        // 20 m square at (500, 700): dropped by the 5 km geometry step.
        let poly = Geometry::Polygon(square(500.0, 700.0, 10.0));
        let steps = [
            CascadeStep::geom(5_000.0),
            CascadeStep::point(10_000.0),
            CascadeStep::point(20_000.0),
        ];
        assert_eq!(
            simplify_cascade(
                &poly,
                &steps[..1],
                &opts,
                &crate::diagnostics::Diagnostics::default()
            ),
            Simplified::Dropped,
            "precondition: geometry step drops the tiny polygon"
        );
        for chain in [&steps[..2], &steps[..3]] {
            match simplify_cascade(
                &poly,
                chain,
                &opts,
                &crate::diagnostics::Diagnostics::default(),
            ) {
                Simplified::Keep(Geometry::Point(pt)) => {
                    assert!((pt.x() - 500.0).abs() < 1e-9);
                    assert!((pt.y() - 700.0).abs() < 1e-9);
                }
                other => panic!("point step must revive from canonical, got {other:?}"),
            }
        }
    }

    /// Same revival for square steps: the dither sees the canonical
    /// geometry's area even when the geometry cascade died earlier.
    #[test]
    fn test_cascade_square_step_revives_dropped_geometry() {
        // The geometry step must drop, so not the square default (#745).
        let opts = SimplifyOptions {
            collapse: CollapseMode::Drop,
            ..SimplifyOptions::default().with_factor(Some(1.0))
        };
        // Scan anchors for one the dither keeps (deterministic per anchor).
        let mut revived = 0;
        for i in 0..300 {
            let (cx, cy) = (i as f64 * 7_919.0, i as f64 * 3_571.0);
            let poly = Geometry::Polygon(square(cx, cy, 2_000.0));
            let steps = [CascadeStep::geom(5_000.0), CascadeStep::square(8_000.0)];
            assert_eq!(
                simplify_cascade(
                    &poly,
                    &steps[..1],
                    &opts,
                    &crate::diagnostics::Diagnostics::default()
                ),
                Simplified::Dropped,
                "precondition: geometry step drops it"
            );
            match simplify_cascade(
                &poly,
                &steps,
                &opts,
                &crate::diagnostics::Diagnostics::default(),
            ) {
                Simplified::Keep(Geometry::Polygon(sq)) => {
                    let r = sq.bounding_rect().unwrap();
                    assert!((r.width() - 8_000.0).abs() < 1e-6, "side = step tol");
                    revived += 1;
                }
                Simplified::Dropped => {}
                other => panic!("expected Keep(Polygon) or Dropped, got {other:?}"),
            }
        }
        assert!(revived > 0, "some anchors must dither through");
        assert!(revived < 300, "not all (p = 16e6/64e6 = 0.25 per anchor)");
    }

    // ---- tiny-polygon placeholder squares (#279) ---------------------------

    /// Survivors of a Square-mode collapse must be `tol × tol` squares
    /// centered at the source polygon's centroid.
    #[test]
    fn test_square_collapse_emits_gsd_square_at_anchor() {
        let tol = 5000.0; // gsd 5000 m, factor 1.0, EPSG:3857
        let opts = SimplifyOptions {
            collapse: CollapseMode::Square,
            ..Default::default()
        };
        // Scan candidate anchors until the dither keeps one (deterministic
        // per anchor, so this loop is stable run-to-run).
        let mut checked = 0;
        for i in 0..200 {
            let (cx, cy) = (1000.0 + i as f64 * 3137.0, -2000.0 + i as f64 * 911.0);
            // Area = (2·1000)² = 4e6; threshold = tol² = 2.5e7 → p ≈ 0.16.
            let poly = Geometry::Polygon(square(cx, cy, 1000.0));
            match simplify_for_level(
                &poly,
                tol,
                &opts,
                &crate::diagnostics::Diagnostics::default(),
            ) {
                Simplified::Keep(Geometry::Polygon(sq)) => {
                    let ring = &sq.exterior().0;
                    assert_eq!(ring.len(), 5, "closed 5-coordinate square ring");
                    let r = sq.bounding_rect().unwrap();
                    assert!((r.width() - tol).abs() < 1e-6, "side = tol");
                    assert!((r.height() - tol).abs() < 1e-6, "side = tol");
                    let c = r.center();
                    assert!((c.x - cx).abs() < 1e-6 && (c.y - cy).abs() < 1e-6);
                    assert!((sq.unsigned_area() - tol * tol).abs() < 1e-3);
                    checked += 1;
                }
                Simplified::Dropped => {}
                other => panic!("expected Keep(Polygon) or Dropped, got {other:?}"),
            }
        }
        assert!(checked > 0, "at least one anchor must survive the dither");
        assert!(checked < 200, "not every anchor may survive (p ≈ 0.16)");
    }

    /// Deterministic: the same feature always gets the same dither decision.
    #[test]
    fn test_square_collapse_deterministic() {
        let opts = SimplifyOptions {
            collapse: CollapseMode::Square,
            ..Default::default()
        };
        for i in 0..50 {
            let poly = Geometry::Polygon(square(i as f64 * 731.0, i as f64 * 197.0, 500.0));
            let a = simplify_for_level(
                &poly,
                5000.0,
                &opts,
                &crate::diagnostics::Diagnostics::default(),
            );
            let b = simplify_for_level(
                &poly,
                5000.0,
                &opts,
                &crate::diagnostics::Diagnostics::default(),
            );
            assert_eq!(a, b);
        }
    }

    /// Expected emitted area equals true area: over many features of area
    /// `p·tol²`, about `p·N` survive, each contributing `tol²` — so total
    /// emitted area ≈ total true area (tippecanoe's accumulator invariant,
    /// in expectation).
    #[test]
    fn test_square_collapse_preserves_aggregate_area_statistically() {
        let tol = 5000.0;
        let opts = SimplifyOptions {
            collapse: CollapseMode::Square,
            ..Default::default()
        };
        let n = 4000;
        let half = 1250.0; // area (2·1250)² = 6.25e6, p = 0.25
        let mut true_area = 0.0;
        let mut emitted_area = 0.0;
        for i in 0..n {
            let (cx, cy) = (i as f64 * 17_077.0, (i % 613) as f64 * 12_923.0);
            let poly = square(cx, cy, half);
            true_area += poly.unsigned_area();
            if let Simplified::Keep(Geometry::Polygon(sq)) = simplify_for_level(
                &Geometry::Polygon(poly),
                tol,
                &opts,
                &crate::diagnostics::Diagnostics::default(),
            ) {
                emitted_area += sq.unsigned_area();
            }
        }
        let ratio = emitted_area / true_area;
        assert!(
            (0.85..1.15).contains(&ratio),
            "aggregate area must be preserved in expectation, ratio = {ratio}"
        );
    }

    /// Above-tolerance polygons are untouched by Square mode.
    #[test]
    fn test_square_collapse_leaves_visible_polygons_alone() {
        let big = Geometry::Polygon(square(0.0, 0.0, 50_000.0));
        let drop_opts = SimplifyOptions::default();
        let square_opts = SimplifyOptions {
            collapse: CollapseMode::Square,
            ..Default::default()
        };
        assert_eq!(
            simplify_for_level(
                &big,
                1000.0,
                &square_opts,
                &crate::diagnostics::Diagnostics::default()
            ),
            simplify_for_level(
                &big,
                1000.0,
                &drop_opts,
                &crate::diagnostics::Diagnostics::default()
            )
        );
    }

    /// Under Square mode, each collapsed MultiPolygon part dithers its own
    /// square (per-part density), and every emitted part is a Polygon —
    /// the geometry type never changes.
    #[test]
    fn test_square_collapse_multipolygon_per_part() {
        let tol = 5000.0;
        let opts = SimplifyOptions {
            collapse: CollapseMode::Square,
            ..SimplifyOptions::default().with_factor(Some(1.0))
        };
        // 40 tiny parts of p ≈ 0.64 each: expect several survivors.
        let parts: Vec<Polygon<f64>> = (0..40)
            .map(|i| square(i as f64 * 40_000.0, i as f64 * 23_000.0, 2000.0))
            .collect();
        let mp = Geometry::MultiPolygon(MultiPolygon::new(parts));
        match simplify_for_level(&mp, tol, &opts, &crate::diagnostics::Diagnostics::default()) {
            Simplified::Keep(Geometry::MultiPolygon(out)) => {
                assert!(out.0.len() > 1, "several parts should dither through");
                assert!(out.0.len() < 40, "some parts should dither out");
                for p in &out.0 {
                    let r = p.bounding_rect().unwrap();
                    assert!((r.width() - tol).abs() < 1e-6);
                }
            }
            other => panic!("expected Keep(MultiPolygon), got {other:?}"),
        }
    }

    /// `Representation::Square` in a cascade: every step dithers the
    /// collapsing polygon on its canonical area and anchor (#749), so `u` is
    /// fixed while `p` shrinks, and survival is monotone and
    /// engine-independent.
    #[test]
    fn test_square_step_and_cascade_consistency() {
        let opts = SimplifyOptions::default();
        let poly = Geometry::Polygon(square(731.0, -1911.0, 800.0));
        // Direct step vs single-step cascade must agree.
        let direct = simplify_step(
            &poly,
            5000.0,
            &opts,
            Representation::Square,
            &crate::diagnostics::Diagnostics::default(),
        );
        let steps = [CascadeStep::square(5000.0)];
        assert_eq!(
            direct,
            simplify_cascade(
                &poly,
                &steps,
                &opts,
                &crate::diagnostics::Diagnostics::default()
            )
        );
        // Monotone: if dropped at the fine square step, a longer chain
        // through a coarser square step is dropped too.
        let chain = [CascadeStep::square(5000.0), CascadeStep::square(10_000.0)];
        let coarser = simplify_cascade(
            &poly,
            &chain,
            &opts,
            &crate::diagnostics::Diagnostics::default(),
        );
        if matches!(direct, Simplified::Dropped) {
            assert_eq!(coarser, Simplified::Dropped, "drops are monotone");
        }
    }

    // ---- multi-geometry part dropping -------------------------------------

    #[test]
    fn test_multipolygon_part_dropping() {
        let opts = SimplifyOptions::default();
        // One large part survives, one tiny part collapses.
        let big = square(0.0, 0.0, 5000.0);
        let tiny = square(20000.0, 20000.0, 10.0);
        let mp = Geometry::MultiPolygon(MultiPolygon::new(vec![big, tiny]));
        match simplify_for_level(
            &mp,
            1000.0,
            &opts,
            &crate::diagnostics::Diagnostics::default(),
        ) {
            Simplified::Keep(Geometry::MultiPolygon(m)) => {
                assert_eq!(m.0.len(), 1, "tiny part should be dropped");
                assert!(m.0[0].is_valid());
            }
            other => panic!("expected Keep(MultiPolygon) with 1 part, got {other:?}"),
        }
    }

    #[test]
    fn test_multipolygon_all_parts_gone_dropped() {
        let opts = SimplifyOptions::default();
        let mp = Geometry::MultiPolygon(MultiPolygon::new(vec![
            square(0.0, 0.0, 10.0),
            square(100.0, 100.0, 8.0),
        ]));
        assert_eq!(
            simplify_for_level(
                &mp,
                5000.0,
                &opts,
                &crate::diagnostics::Diagnostics::default()
            ),
            Simplified::Dropped
        );
    }

    #[test]
    fn test_multilinestring_part_dropping() {
        let opts = SimplifyOptions::default();
        let long = LineString::new(vec![Coord { x: 0.0, y: 0.0 }, Coord { x: 10000.0, y: 0.0 }]);
        let short = LineString::new(vec![Coord { x: 0.0, y: 0.0 }, Coord { x: 5.0, y: 0.0 }]);
        let mls = Geometry::MultiLineString(MultiLineString::new(vec![long, short]));
        match simplify_for_level(
            &mls,
            1000.0,
            &opts,
            &crate::diagnostics::Diagnostics::default(),
        ) {
            Simplified::Keep(Geometry::MultiLineString(m)) => {
                assert_eq!(m.0.len(), 1, "short part should be dropped");
            }
            other => panic!("expected Keep(MultiLineString) with 1 part, got {other:?}"),
        }
    }

    #[test]
    fn test_multilinestring_all_gone_dropped() {
        let opts = SimplifyOptions::default();
        let mls = Geometry::MultiLineString(MultiLineString::new(vec![
            LineString::new(vec![Coord { x: 0.0, y: 0.0 }, Coord { x: 5.0, y: 0.0 }]),
            LineString::new(vec![Coord { x: 0.0, y: 0.0 }, Coord { x: 3.0, y: 0.0 }]),
        ]));
        assert_eq!(
            simplify_for_level(
                &mls,
                1000.0,
                &opts,
                &crate::diagnostics::Diagnostics::default()
            ),
            Simplified::Dropped
        );
    }

    // ---- validation vertex cap (#242) --------------------------------------

    /// A bowtie (self-crossing) quad whose left edge is padded with a fine
    /// staircase (per period: four corners with a 0.05 x-excursion, which RDP
    /// at epsilon 0.01 always keeps, plus one filler vertex offset 0.001 from
    /// the middle of a straight run, which RDP always removes). The removed
    /// fillers defeat the `polygon_unchanged` short-circuit so the candidate
    /// reaches validation; the surviving corners keep it big. The staircase
    /// lives at x ∈ [0, 0.051], y ∈ [1, 9] — far from the diagonals'
    /// crossing at (5, 5) — so the candidate stays a genuine bowtie.
    fn padded_bowtie(periods: usize) -> Polygon<f64> {
        let mut v = vec![
            Coord { x: 0.0, y: 0.0 },
            Coord { x: 10.0, y: 10.0 },
            Coord { x: 10.0, y: 0.0 },
            Coord { x: 0.0, y: 10.0 },
        ];
        // Descend the left edge from y=9 toward y=1.
        let h = 8.0 / periods as f64;
        for i in 0..periods {
            let y = 9.0 - i as f64 * h;
            v.push(Coord { x: 0.0, y });
            v.push(Coord { x: 0.05, y });
            // Filler on the vertical run at x=0.05: deviates only 0.001 from
            // the run's chord, so RDP (eps 0.01) removes it.
            v.push(Coord {
                x: 0.051,
                y: y - h / 2.0,
            });
            v.push(Coord { x: 0.05, y: y - h });
            v.push(Coord { x: 0.0, y: y - h });
        }
        v.push(v[0]);
        Polygon::new(LineString::new(v), vec![])
    }

    #[test]
    fn validation_skipped_above_vertex_cap_keeps_candidate() {
        // geo's recursive RDP degenerates to O(n) recursion depth on the
        // uniform-amplitude zigzag (every split is a tie), which overflows
        // the default test stack in debug builds — run on a roomy stack.
        std::thread::Builder::new()
            .stack_size(64 * 1024 * 1024)
            .spawn(validation_skipped_above_vertex_cap_impl)
            .unwrap()
            .join()
            .unwrap();
    }

    /// The bowtie's two diagonals cross at exactly (5, 5). Even-odd repair
    /// materializes that crossing as an explicit vertex; the raw RDP
    /// candidate has no vertex anywhere near it (corners sit on x ∈ {0, 10},
    /// padding on x ≈ 0). Presence of the vertex is therefore a race-free
    /// witness that repair ran.
    fn has_crossing_vertex(g: &Geometry<f64>) -> bool {
        use geo::coords_iter::CoordsIter;
        g.coords_iter()
            .any(|c| (c.x - 5.0).abs() < 1e-6 && (c.y - 5.0).abs() < 1e-6)
    }

    fn validation_skipped_above_vertex_cap_impl() {
        // Above MAX_VALIDATION_VERTS the O(V²) `is_valid` scan is skipped and
        // the RDP candidate is assumed valid (#242): the bowtie is kept
        // verbatim, crossing and all, instead of being even-odd repaired.
        // 1200 periods: RDP keeps at least the two x-extreme corners per
        // period (their 0.05 horizontal deviation is epsilon-independent),
        // so the candidate stays comfortably above the cap.
        let poly = padded_bowtie(1_200);
        assert!(poly.exterior().0.len() > MAX_VALIDATION_VERTS);
        match simplify_polygon_impl(&poly, 0.01, CollapseMode::Drop, true) {
            Simplified::Keep(g @ Geometry::Polygon(_)) => {
                let Geometry::Polygon(ref out) = g else {
                    unreachable!()
                };
                assert!(
                    out.exterior().0.len() > MAX_VALIDATION_VERTS,
                    "RDP should keep the zigzag padding (got {} verts)",
                    out.exterior().0.len()
                );
                assert!(
                    out.exterior().0.len() < poly.exterior().0.len(),
                    "RDP should remove the sub-epsilon padding vertices"
                );
                assert!(
                    !has_crossing_vertex(&g),
                    "candidate must be kept verbatim, not repaired"
                );
            }
            other => panic!("expected Keep(Polygon) above the cap, got {other:?}"),
        }
    }

    #[test]
    fn validation_exact_below_vertex_cap_still_repairs() {
        // Below the cap nothing changes: the invalid candidate is detected
        // and even-odd repaired, materializing the (5,5) crossing vertex.
        let poly = padded_bowtie(40);
        assert!(poly.exterior().0.len() <= MAX_VALIDATION_VERTS);
        match simplify_polygon_impl(&poly, 0.01, CollapseMode::Drop, true) {
            Simplified::Keep(g) => {
                assert!(
                    has_crossing_vertex(&g),
                    "below the cap the bowtie must be repaired, got {g:?}"
                );
            }
            other => panic!("expected Keep(repaired geometry), got {other:?}"),
        }
    }

    // ---- `simplify_step_checked` (#499 compute-side: cascade Arc-sharing) --
    //
    // `unchanged == true` means the returned geometry is value-identical to
    // the input — the cascade fold's sharing decision.

    #[test]
    fn simplify_step_checked_reports_no_removal_for_minimal_geometry() {
        // A 4-point square (the minimum valid ring) can't lose any more
        // vertices to RDP without collapsing entirely, so a tolerance that
        // keeps it alive must report `unchanged == true`.
        let poly = Geometry::Polygon(square(0.0, 0.0, 50.0));
        let opts = SimplifyOptions::default();
        let (out, unchanged) = simplify_step_checked(
            &poly,
            10.0,
            None,
            &opts,
            Representation::Geometry,
            &crate::diagnostics::Diagnostics::default(),
            &poly,
            None,
            None,
        );
        assert!(unchanged, "minimal ring should report no removal");
        match out {
            Simplified::Keep(Geometry::Polygon(p)) => {
                assert_eq!(p.exterior().0.len(), 5, "ring should be untouched");
            }
            other => panic!("expected Keep(Polygon), got {other:?}"),
        }
    }

    #[test]
    fn simplify_step_checked_reports_removal_when_rdp_drops_vertices() {
        let line = Geometry::LineString(wiggly_line(200, 50.0));
        let opts = SimplifyOptions::default();
        let (out, unchanged) = simplify_step_checked(
            &line,
            500.0,
            None,
            &opts,
            Representation::Geometry,
            &crate::diagnostics::Diagnostics::default(),
            &line,
            None,
            None,
        );
        assert!(!unchanged, "coarse GSD should remove vertices");
        assert!(line_len(&out) < 200);
    }

    #[test]
    fn simplify_step_checked_canonical_level_reports_no_removal() {
        // gsd == 0 is the canonical/identity path: always a bit-identical
        // clone, so always "no removal" regardless of geometry.
        let line = Geometry::LineString(wiggly_line(200, 50.0));
        let opts = SimplifyOptions::default();
        let (out, unchanged) = simplify_step_checked(
            &line,
            0.0,
            None,
            &opts,
            Representation::Geometry,
            &crate::diagnostics::Diagnostics::default(),
            &line,
            None,
            None,
        );
        assert!(unchanged);
        assert_eq!(line_len(&out), 200);
    }

    #[test]
    fn simplify_step_checked_point_revival_step_is_unchanged() {
        // A polygon on a `Point` step is a representation change (not
        // unchanged); but a *second* `Point` step over the resulting Point
        // (the "coarser steps pass the point through untouched" cascade
        // semantics) must report `unchanged == true`, since points are never
        // touched by `simplify_for_level`.
        let poly = Geometry::Polygon(square(0.0, 0.0, 5.0));
        let opts = SimplifyOptions::default();
        let (first, first_unchanged) = simplify_step_checked(
            &poly,
            100.0,
            None,
            &opts,
            Representation::Point,
            &crate::diagnostics::Diagnostics::default(),
            &poly,
            None,
            None,
        );
        assert!(
            !first_unchanged,
            "polygon -> point is a representation change"
        );
        let Simplified::Keep(point_geom) = first else {
            panic!("expected the polygon to revive to a point");
        };
        let (second, second_unchanged) = simplify_step_checked(
            &point_geom,
            200.0,
            None,
            &opts,
            Representation::Point,
            &crate::diagnostics::Diagnostics::default(),
            &point_geom,
            None,
            None,
        );
        assert!(
            second_unchanged,
            "a point passed through a coarser Point step is untouched"
        );
        assert_eq!(second, Simplified::Keep(point_geom));
    }
}

#[cfg(test)]
mod rdp_tests {
    use super::*;
    use geo::{Coord, Simplify};
    use std::time::Instant;

    /// The #575 shape: a regular zigzag of amplitude `amp`, the worst case for
    /// RDP's split depth (the farthest vertex is always next to an end, so
    /// every split peels off one vertex — O(n) deep, O(n²) work).
    /// `geo`'s recursive RDP with [`rdp_coords`]' distance and tie rule.
    fn recursive_rdp(coords: &[Coord<f64>], epsilon: f64, min: usize) -> Vec<Coord<f64>> {
        fn split(c: &[Coord<f64>], epsilon: f64, min: usize, len: &mut usize) -> Vec<Coord<f64>> {
            if c.len() < 3 {
                return c.to_vec();
            }
            let last = c.len() - 1;
            let distance = segment_distance(c[0], c[last]);
            let step = |i: usize| (distance(c[i]) * (RDP_TIE_STEPS / epsilon)) as i64;
            let far = (1..last).max_by_key(|&i| step(i)).unwrap();
            if (1..last).any(|i| distance(c[i]) > epsilon) {
                let mut out = split(&c[..=far], epsilon, min, len);
                out.pop();
                out.extend(split(&c[far..], epsilon, min, len));
                return out;
            }
            if *len - (last - 1) < min {
                return c.to_vec();
            }
            *len -= last - 1;
            vec![c[0], c[last]]
        }
        if epsilon <= 0.0 {
            return coords.to_vec();
        }
        split(coords, epsilon, min, &mut coords.len())
    }

    fn recursive_polygon(poly: &Polygon<f64>, epsilon: f64) -> Polygon<f64> {
        let ring =
            |r: &LineString<f64>| LineString::new(recursive_rdp(&r.0, epsilon, RDP_MIN_RING));
        Polygon::new(
            ring(poly.exterior()),
            poly.interiors().iter().map(ring).collect(),
        )
    }

    /// Vertices whose distances differ by less than a projected coordinate's
    /// last bit give one result, whichever of them that bit favours (#870).
    #[test]
    fn a_last_bit_does_not_choose_the_farthest_vertex() {
        let run = |a: f64, b: f64| {
            let ys = [0.0, a, 0.0, b, 0.0];
            let line = (0..5).map(|i| Coord {
                x: f64::from(i) * 10.0,
                y: 5.0e6 + ys[i as usize],
            });
            let kept = rdp_coords(&line.collect::<Vec<_>>(), 6.0, RDP_MIN_LINE);
            kept.iter().map(|c| c.x).collect::<Vec<_>>()
        };
        let bit = 5.0e6f64.next_up() - 5.0e6;
        assert_eq!(run(8.0, 8.0), [0.0, 30.0, 40.0]);
        assert_eq!(run(8.0 + bit, 8.0), run(8.0, 8.0));
        assert_eq!(run(8.0, 8.0 + bit), run(8.0, 8.0));
    }

    fn zigzag(n: usize, amp: f64, step: f64) -> LineString<f64> {
        LineString::new(
            (0..n)
                .map(|i| Coord {
                    x: i as f64 * step,
                    y: if i % 2 == 1 { amp } else { 0.0 },
                })
                .collect(),
        )
    }

    /// Deterministic pseudo-random walk (no dev-dependency on a RNG).
    fn noisy_line(n: usize, seed: u64, scale: f64) -> LineString<f64> {
        let mut s = seed | 1;
        let mut next = || {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            ((s >> 11) as f64 / (1u64 << 53) as f64) - 0.5
        };
        let mut x = 0.0;
        let mut y = 0.0;
        LineString::new(
            (0..n)
                .map(|_| {
                    x += 1.0 + next() * 0.5;
                    y += next() * scale;
                    Coord { x, y }
                })
                .collect(),
        )
    }

    /// The contract [`rdp_coords`] rests on: identical output to `geo`'s
    /// recursive RDP, over shapes that exercise culling, the `INITIAL_MIN`
    /// floor, and the pathological split depth.
    #[test]
    fn rdp_matches_the_recursion_on_lines() {
        let mut cases: Vec<LineString<f64>> = vec![
            LineString::new(vec![]),
            LineString::new(vec![Coord { x: 0.0, y: 0.0 }]),
            LineString::new(vec![Coord { x: 0.0, y: 0.0 }, Coord { x: 1.0, y: 0.0 }]),
            // Collinear: everything between the ends is culled.
            LineString::new(
                (0..9)
                    .map(|i| Coord {
                        x: i as f64,
                        y: 0.0,
                    })
                    .collect(),
            ),
            // All coincident (the floor is what keeps two of them).
            LineString::new((0..7).map(|_| Coord { x: 3.0, y: 4.0 }).collect()),
            // geo's own doc example.
            LineString::new(vec![
                Coord { x: 0.0, y: 0.0 },
                Coord { x: 5.0, y: 4.0 },
                Coord { x: 11.0, y: 5.5 },
                Coord { x: 17.3, y: 3.2 },
                Coord { x: 27.8, y: 0.1 },
            ]),
        ];
        for n in [3usize, 5, 17, 101, 1001] {
            cases.push(zigzag(n, 0.0002, 0.0004));
            cases.push(zigzag(n, 1.0, 1.0));
        }
        for seed in [1u64, 42, 12345] {
            for n in [4usize, 33, 257, 2049] {
                cases.push(noisy_line(n, seed, 3.0));
            }
        }

        for (c, ls) in cases.iter().enumerate() {
            for &tol in &[
                -1.0, 0.0, 1e-9, 0.00001, 0.0001, 0.00019, 0.0002, 0.00021, 0.5, 1.0, 2.0, 1e6,
            ] {
                assert_eq!(
                    rdp_linestring(ls, tol),
                    LineString::new(recursive_rdp(&ls.0, tol, RDP_MIN_LINE)),
                    "case {c} (n={}) diverged from the recursion at tol {tol}",
                    ls.0.len()
                );
            }
        }
    }

    /// Same contract for rings, which carry geo's higher `INITIAL_MIN` floor
    /// (4, not 2) — the floor is threaded through one running length in
    /// depth-first leaf order, so this is the case an iterative rewrite is
    /// most likely to get wrong.
    #[test]
    fn rdp_matches_the_recursion_on_polygons() {
        let ring = |coords: Vec<Coord<f64>>| LineString::new(coords);
        let mut cases: Vec<Polygon<f64>> = vec![
            Polygon::new(
                ring(vec![
                    Coord { x: 0.0, y: 0.0 },
                    Coord { x: 10.0, y: 0.0 },
                    Coord { x: 10.0, y: 10.0 },
                    Coord { x: 0.0, y: 10.0 },
                    Coord { x: 0.0, y: 0.0 },
                ]),
                vec![],
            ),
            // A near-collinear ring: culling it would go under the floor.
            Polygon::new(
                ring(
                    (0..12)
                        .map(|i| Coord {
                            x: (i % 6) as f64,
                            y: 0.0,
                        })
                        .collect(),
                ),
                vec![],
            ),
        ];
        // A wobbly circle with a wobbly hole.
        for n in [8usize, 64, 512] {
            let circle = |r: f64, wob: f64| {
                ring(
                    (0..=n)
                        .map(|i| {
                            let t = i as f64 / n as f64 * std::f64::consts::TAU;
                            let rr = r + if i % 2 == 0 { wob } else { -wob };
                            Coord {
                                x: rr * t.cos(),
                                y: rr * t.sin(),
                            }
                        })
                        .collect(),
                )
            };
            cases.push(Polygon::new(circle(10.0, 0.05), vec![circle(3.0, 0.02)]));
        }

        for (c, poly) in cases.iter().enumerate() {
            for &tol in &[0.0, 1e-9, 0.01, 0.04, 0.05, 0.06, 0.5, 2.0, 100.0] {
                assert_eq!(
                    rdp_polygon(poly, tol, None),
                    recursive_polygon(poly, tol),
                    "polygon case {c} diverged from the recursion at tol {tol}"
                );
            }
        }
    }

    /// Stack budget for the #575 regression test, and the zigzag length run
    /// inside it. `geo`'s recursive RDP needs one frame per retained vertex,
    /// so this shape overflows it; the iterative one needs a constant frame
    /// and a heap `Vec`. Kept small on purpose: the shape is RDP's O(n²)
    /// worst case, so a CI-fast length matters more than a dramatic one (the
    /// real crash was a 12,001-vertex stroke on a rayon worker).
    const SMALL_STACK_BYTES: usize = 128 * 1024;
    const SMALL_STACK_ZIGZAG: usize = 4_001;

    /// #575: a coalesced stroke long enough to overflow a worker stack under
    /// the recursive RDP must simplify fine on a SMALL stack.
    ///
    /// A stack overflow aborts the process rather than panicking, so a
    /// regression here fails as a crashed test binary, not an assertion.
    #[test]
    fn long_zigzag_simplifies_on_a_small_stack() {
        let amp = 0.0002_f64;
        let ls = zigzag(SMALL_STACK_ZIGZAG, amp, 0.0004);
        let handle = std::thread::Builder::new()
            .stack_size(SMALL_STACK_BYTES)
            .spawn(move || {
                // Just below the amplitude: every vertex survives, which is
                // the deepest split tree the shape can produce.
                let out = rdp_linestring(&ls, amp * 0.99);
                (out.0.len(), ls.0.len())
            })
            .expect("spawn");
        let (kept, total) = handle.join().expect("no stack overflow, no panic");
        // Just under the amplitude, nearly every vertex is above the epsilon
        // and survives — i.e. the split tree really did go ~`total` deep,
        // which is what the recursive version could not do here.
        assert!(
            kept * 10 >= total * 9,
            "expected almost every vertex retained, kept {kept} of {total}"
        );
    }

    /// The same run through `geo`'s recursive RDP — proof that
    /// [`long_zigzag_simplifies_on_a_small_stack`] is a real regression test
    /// and not a tautology. `#[ignore]`d because it ABORTS the test process
    /// (that is the bug); run it deliberately:
    /// `cargo test --lib geo_rdp_overflows -- --ignored`.
    #[test]
    #[ignore = "#575: upstream recursive RDP aborts on stack overflow; manual negative control"]
    fn geo_rdp_overflows_the_same_small_stack() {
        let amp = 0.0002_f64;
        let ls = zigzag(SMALL_STACK_ZIGZAG, amp, 0.0004);
        let handle = std::thread::Builder::new()
            .stack_size(SMALL_STACK_BYTES)
            .spawn(move || ls.simplify(amp * 0.99).0.len())
            .expect("spawn");
        println!("geo kept {} — no overflow", handle.join().unwrap());
    }

    #[test]
    #[ignore = "#575: manual timing and scaling measurement"] // measurement, not an assertion (#575)
    fn probe_rdp_scaling() {
        // `geo`'s recursive side needs one frame per retained vertex, so at
        // n = 12,000 it overflows the default 2 MiB test thread (release
        // build included) and aborts the probe. Give the whole measurement a
        // stack large enough for the reference to finish.
        std::thread::Builder::new()
            .stack_size(1 << 30)
            .spawn(probe_rdp_scaling_body)
            .expect("spawn")
            .join()
            .expect("probe");
    }

    fn probe_rdp_scaling_body() {
        let amp = 0.0002_f64;
        let step = 0.0004_f64;
        for n in [1500usize, 3000, 6000, 12000] {
            let ls = zigzag(n, amp, step);
            for f in [0.5, 0.99, 1.01, 2.0] {
                let tol = amp * f;
                let t = Instant::now();
                let ours = rdp_linestring(&ls, tol);
                let ms_ours = t.elapsed().as_secs_f64() * 1e3;
                let t = Instant::now();
                let theirs = LineString::new(recursive_rdp(&ls.0, tol, RDP_MIN_LINE));
                let ms_geo = t.elapsed().as_secs_f64() * 1e3;
                assert_eq!(ours, theirs);
                println!(
                    "n={n} tol=amp*{f} kept={} iterative {ms_ours:.2} ms vs geo {ms_geo:.2} ms",
                    ours.0.len()
                );
            }
        }
    }

    // ---- hostile differential harness (adversarial review of #578) --------

    /// Bitwise identity of two coordinate lists (`==` on `f64` is false for
    /// NaN, which would hide or fake a divergence on NaN inputs).
    fn same_bits(a: &[Coord<f64>], b: &[Coord<f64>]) -> bool {
        a.len() == b.len()
            && a.iter()
                .zip(b)
                .all(|(p, q)| p.x.to_bits() == q.x.to_bits() && p.y.to_bits() == q.y.to_bits())
    }

    /// Run `f` and capture a panic as `None`.
    fn outcome<F: FnOnce() -> Vec<Coord<f64>>>(f: F) -> Option<Vec<Coord<f64>>> {
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)).ok()
    }

    /// Differential check of both floors: the open-line floor against
    /// [`recursive_rdp`], the ring floor against [`recursive_polygon`]
    /// (whose exterior is the same coordinates, closed by `Polygon::new` on
    /// both sides).
    fn assert_matches_recursion(coords: &[Coord<f64>], tol: f64) -> Result<(), String> {
        let ls = LineString::new(coords.to_vec());
        let ours = outcome(|| rdp_linestring(&ls, tol).0);
        let recursive = outcome(|| recursive_rdp(&ls.0, tol, RDP_MIN_LINE));
        match (&ours, &recursive) {
            (Some(a), Some(b)) if same_bits(a, b) => {}
            (None, None) => {}
            _ => {
                return Err(format!(
                    "line floor diverged at tol {tol} on {coords:?}: ours {ours:?}, recursion {recursive:?}"
                ))
            }
        }
        let poly = Polygon::new(ls.clone(), vec![]);
        let ours = outcome(|| rdp_polygon(&poly, tol, None).exterior().0.clone());
        let recursive = outcome(|| recursive_polygon(&poly, tol).exterior().0.clone());
        match (&ours, &recursive) {
            (Some(a), Some(b)) if same_bits(a, b) => Ok(()),
            (None, None) => Ok(()),
            _ => Err(format!(
                "ring floor diverged at tol {tol} on {coords:?}: ours {ours:?}, recursion {recursive:?}"
            )),
        }
    }

    fn hostile_tol() -> impl proptest::strategy::Strategy<Value = f64> {
        use proptest::prelude::*;
        prop_oneof![
            4 => 0.0f64..4.0,
            2 => (0u8..9).prop_map(|k| f64::from(k) * 0.5),
            1 => Just(0.0),
            1 => Just(-1.0),
            1 => Just(f64::NAN),
            1 => Just(f64::INFINITY),
            1 => Just(f64::MIN_POSITIVE),
        ]
    }

    proptest::proptest! {
        #![proptest_config(proptest::prelude::ProptestConfig::with_cases(2048))]

        /// Small integer grids: dense with exact distance ties, coincident
        /// and duplicate-consecutive vertices, collinear runs and closed
        /// rings — where a changed tie-break or floor order would show.
        #[test]
        fn rdp_matches_the_recursion_on_integer_grids(
            pts in proptest::collection::vec((-3i8..=3, -3i8..=3), 0..40),
            dup_every in 0usize..4,
            close in proptest::bool::ANY,
            tol in hostile_tol(),
        ) {
            let mut coords: Vec<Coord<f64>> = Vec::new();
            for (i, (x, y)) in pts.iter().enumerate() {
                let c = Coord { x: f64::from(*x), y: f64::from(*y) };
                coords.push(c);
                if dup_every > 0 && i % dup_every == 0 {
                    coords.push(c);
                }
            }
            if close {
                if let Some(first) = coords.first().copied() {
                    coords.push(first);
                }
            }
            if let Err(e) = assert_matches_recursion(&coords, tol) {
                return Err(proptest::test_runner::TestCaseError::fail(e));
            }
        }

        /// Arbitrary finite and non-finite coordinates: NaN and ±inf
        /// vertices and endpoints, huge magnitudes, signed zeros.
        #[test]
        fn rdp_matches_the_recursion_on_non_finite_coords(
            pts in proptest::collection::vec(
                (
                    proptest::prop_oneof![
                        6 => -1.0e6f64..1.0e6,
                        1 => proptest::prelude::Just(f64::NAN),
                        1 => proptest::prelude::Just(f64::INFINITY),
                        1 => proptest::prelude::Just(f64::NEG_INFINITY),
                        1 => proptest::prelude::Just(-0.0f64),
                        1 => proptest::prelude::Just(f64::MAX),
                    ],
                    -1.0e6f64..1.0e6,
                ),
                0..24,
            ),
            tol in hostile_tol(),
        ) {
            let coords: Vec<Coord<f64>> =
                pts.iter().map(|&(x, y)| Coord { x, y }).collect();
            if let Err(e) = assert_matches_recursion(&coords, tol) {
                return Err(proptest::test_runner::TestCaseError::fail(e));
            }
        }
    }

    /// Deterministic edge shapes the property tests may not land on.
    #[test]
    fn rdp_matches_the_recursion_on_edge_shapes() {
        let c = |x: f64, y: f64| Coord { x, y };
        let shapes: Vec<Vec<Coord<f64>>> = vec![
            vec![],
            vec![c(0.0, 0.0)],
            vec![c(0.0, 0.0), c(0.0, 0.0)],
            vec![c(0.0, 0.0), c(1.0, 1.0), c(0.0, 0.0)],
            vec![c(0.0, 0.0), c(1.0, 0.0), c(2.0, 0.0)],
            // Every interior vertex exactly equidistant: the last-maximum
            // tie-break decides the split.
            vec![
                c(0.0, 0.0),
                c(1.0, 1.0),
                c(2.0, 1.0),
                c(3.0, 1.0),
                c(4.0, 0.0),
            ],
            // Closed square, and a closed ring degenerate to one point.
            vec![
                c(0.0, 0.0),
                c(1.0, 0.0),
                c(1.0, 1.0),
                c(0.0, 1.0),
                c(0.0, 0.0),
            ],
            vec![c(5.0, 5.0); 6],
            // NaN endpoint (every chord distance is NaN) and NaN interior.
            vec![c(f64::NAN, 0.0), c(1.0, 1.0), c(2.0, 0.0)],
            vec![c(0.0, 0.0), c(f64::NAN, f64::NAN), c(2.0, 0.0), c(3.0, 5.0)],
            vec![c(0.0, 0.0), c(f64::INFINITY, 1.0), c(2.0, 0.0), c(3.0, 1.0)],
        ];
        for s in &shapes {
            for &tol in &[-1.0, 0.0, 0.5, 1.0, 1.5, f64::NAN, f64::INFINITY] {
                assert_matches_recursion(s, tol).unwrap();
            }
        }
    }

    /// Million-vertex strokes, compared against `geo` on a 1 GiB stack (so
    /// the reference itself survives its recursion). Shapes whose split
    /// tree is tractable at this size: a random walk (shallow splits), a
    /// zigzag at a tolerance above its amplitude (one scan culls it all),
    /// and a jittered straight line (culled everywhere but the floor).
    #[test]
    fn rdp_matches_the_recursion_on_million_vertex_strokes() {
        let big = std::thread::Builder::new()
            .stack_size(1 << 30)
            .spawn(|| {
                let n = 1_000_000;
                let walk = noisy_line(n, 7, 3.0);
                let zig = zigzag(n, 0.0002, 0.0004);
                let flat = noisy_line(n, 99, 1e-9);
                for (ls, tol) in [(&walk, 2.0), (&walk, 50.0), (&zig, 0.00021), (&flat, 1e-3)] {
                    let ours = rdp_linestring(ls, tol);
                    let theirs = LineString::new(recursive_rdp(&ls.0, tol, RDP_MIN_LINE));
                    assert!(
                        same_bits(&ours.0, &theirs.0),
                        "diverged on an n={} stroke at tol {tol}",
                        ls.0.len()
                    );
                }
            })
            .expect("spawn");
        big.join().expect("no divergence");
    }

    /// #575 end to end: the production entry point (not just the RDP
    /// kernel) must simplify a stroke that is too deep for recursion on a
    /// small stack, so reverting either call site to `geo::Simplify` fails
    /// here. Covers the line path and the polygon-ring path.
    #[test]
    fn simplify_for_level_handles_deep_strokes_on_a_small_stack() {
        let amp = 0.0002_f64;
        let ls = zigzag(SMALL_STACK_ZIGZAG, amp, 0.0004);
        let mut ring = ls.0.clone();
        // Close the zigzag into a thin ring: down, back, and home.
        let last_x = ring.last().unwrap().x;
        ring.push(Coord { x: last_x, y: -1.0 });
        ring.push(Coord { x: 0.0, y: -1.0 });
        ring.push(ring[0]);
        let line = Geometry::LineString(ls);
        let poly = Geometry::Polygon(Polygon::new(LineString::new(ring), vec![]));
        let opts = SimplifyOptions {
            cascade: false,
            ..SimplifyOptions::default()
        };
        // 3857 meters verbatim: tolerance = factor * gsd, just under `amp`.
        let gsd = amp * 0.99;
        let handle = std::thread::Builder::new()
            .stack_size(SMALL_STACK_BYTES)
            .spawn(move || {
                let l = simplify_for_level(
                    &line,
                    gsd,
                    &opts,
                    &crate::diagnostics::Diagnostics::default(),
                );
                let p = simplify_for_level(
                    &poly,
                    gsd,
                    &opts,
                    &crate::diagnostics::Diagnostics::default(),
                );
                (l, p)
            })
            .expect("spawn");
        let (line_out, poly_out) = handle.join().expect("no stack overflow, no panic");
        match line_out {
            Simplified::Keep(Geometry::LineString(out)) => assert!(
                out.0.len() * 10 >= SMALL_STACK_ZIGZAG * 9,
                "expected almost every vertex retained, kept {}",
                out.0.len()
            ),
            other => panic!("line should survive as a LineString, got {other:?}"),
        }
        match poly_out {
            Simplified::Keep(Geometry::Polygon(p)) => assert!(
                p.exterior().0.len() * 10 >= SMALL_STACK_ZIGZAG * 9,
                "expected almost every ring vertex retained, kept {}",
                p.exterior().0.len()
            ),
            other => panic!("ring should survive as a Polygon, got {other:?}"),
        }
    }
}

#[cfg(test)]
mod source_area_regression {
    use super::*;

    /// A repaired canonical part can occupy multiple working slots after an
    /// earlier part has disappeared. Collapse those fragments together, then
    /// retain the source identity for the next step too.
    #[test]
    fn multipart_repair_fragments_dither_once_on_their_source_part() {
        let diagnostics = crate::diagnostics::Diagnostics::default();
        let opts = SimplifyOptions::default();
        let mut kept = 0;
        for i in 0..2000 {
            let anchor = Point::new(i as f64 * 10.0, 0.0);
            let source = Arc::new(Geometry::MultiPolygon(MultiPolygon::new(vec![
                Polygon::empty(),
                placeholder_square(anchor, 1.0),
            ])));
            let working = Geometry::MultiPolygon(MultiPolygon::new(vec![
                placeholder_square(anchor, 4.0),
                placeholder_square(Point::new(anchor.x() + 5.0, 0.0), 4.0),
            ]));
            let mut fold = CascadeFold {
                current: Some(Arc::new(working)),
                pins: None,
                alive: true,
                part_sources: vec![1, 1],
            };
            for side in [8.0, 16.0] {
                let actual = match fold.step(&source, &CascadeStep::geom(side), &opts, &diagnostics)
                {
                    FoldStep::Keep { geom, .. } => Simplified::Keep((*geom).clone()),
                    FoldStep::Dropped => Simplified::Dropped,
                };
                let direct = simplify_for_level(&source, side, &opts, &diagnostics);
                kept += usize::from(matches!(direct, Simplified::Keep(_)));
                assert_eq!(actual, direct, "anchor {anchor:?}, side {side}");
            }
        }
        assert!((5..100).contains(&kept), "kept {kept}");
    }

    #[test]
    fn multipart_stale_source_indices_fall_back_to_working_part() {
        let diagnostics = crate::diagnostics::Diagnostics::default();
        let opts = SimplifyOptions::default();
        let working = Geometry::MultiPolygon(MultiPolygon::new(vec![
            placeholder_square(Point::new(0.0, 0.0), 20.0),
            placeholder_square(Point::new(100.0, 0.0), 20.0),
        ]));
        let source = Geometry::MultiPolygon(MultiPolygon::new(Vec::new()));
        let expected = simplify_for_level(&working, 1.0, &opts, &diagnostics);
        for (mut indices, expected_indices) in [
            (vec![], vec![0, 1]),
            (vec![1], vec![0, 1]),
            (vec![99, 100], vec![99, 100]),
        ] {
            let (actual, _) = simplify_for_level_checked(
                &working,
                1.0,
                None,
                &opts,
                &diagnostics,
                &source,
                Some(&mut indices),
                None,
            );
            assert_eq!(actual, expected);
            assert_eq!(indices, expected_indices);
        }
    }

    #[test]
    #[cfg(feature = "dhat-heap")]
    fn direct_multipart_does_not_allocate_cascade_provenance() {
        if std::env::var_os("NEXTEST_EXECUTION_MODE").as_deref()
            != Some(std::ffi::OsStr::new("process-per-test"))
        {
            eprintln!("skipped: dhat requires nextest process-per-test isolation");
            return;
        }
        const PARTS: usize = 1024;
        let source = Geometry::MultiPolygon(MultiPolygon::new(vec![Polygon::empty(); PARTS]));
        let opts = SimplifyOptions {
            collapse: CollapseMode::Drop,
            ..Default::default()
        };
        let diagnostics = crate::diagnostics::Diagnostics::default();
        let profiler = dhat::Profiler::builder().testing().build();
        let result = simplify_for_level(&source, 1.0, &opts, &diagnostics);
        let bytes = dhat::HeapStats::get().total_bytes;
        drop(profiler);
        assert_eq!(result, Simplified::Dropped);
        // Empty parts need only the output polygon buffer: no per-part
        // provenance should be allocated for a direct simplification.
        assert!(
            bytes <= (PARTS * std::mem::size_of::<Polygon<f64>>()) as u64,
            "direct multipart allocated {bytes} bytes"
        );
    }

    #[test]
    fn cascade_multipart_point_step_and_canonical_revival_retain_sources() {
        let diagnostics = crate::diagnostics::Diagnostics::default();
        let opts = SimplifyOptions {
            collapse: CollapseMode::Drop,
            ..Default::default()
        };
        let fine = CascadeStep::geom(1.0);
        let drop_all = CascadeStep::geom(4.0);
        let point = CascadeStep::point(8.0);
        let coarse = CascadeStep::square(16.0);
        for i in 0..20 {
            let source = Geometry::MultiPolygon(MultiPolygon::new(vec![
                placeholder_square(Point::new(i as f64 * 100.0, 0.0), 0.1),
                placeholder_square(Point::new(i as f64 * 100.0, 20.0), 2.0),
            ]));
            let Simplified::Keep(working) = simplify_cascade(&source, &[fine], &opts, &diagnostics)
            else {
                panic!("large part must survive")
            };
            // A live point band keeps the point of the surviving part.
            let direct = simplify_cascade(&working, &[point, coarse], &opts, &diagnostics);
            let cascaded = simplify_cascade(&source, &[fine, point, coarse], &opts, &diagnostics);
            assert_eq!(cascaded, direct);

            // After the entire working geometry dies, the point band revives
            // from canonical, including the part lost at the fine step.
            let canonical = Arc::new(source.clone());
            let mut fold = CascadeFold::new(None);
            fold.step(&canonical, &fine, &opts, &diagnostics);
            assert_eq!(fold.part_sources, vec![1]);
            assert!(matches!(
                fold.step(&canonical, &drop_all, &opts, &diagnostics),
                FoldStep::Dropped
            ));
            fold.step(&canonical, &point, &opts, &diagnostics);
            assert_eq!(
                fold.part_sources,
                vec![0, 1],
                "revival resets canonical provenance"
            );
            let direct = simplify_cascade(&source, &[point, coarse], &opts, &diagnostics);
            let cascaded = simplify_cascade(
                &source,
                &[fine, drop_all, point, coarse],
                &opts,
                &diagnostics,
            );
            assert_eq!(cascaded, direct);
        }
    }

    #[test]
    fn cascade_multipart_dither_retains_source_part_after_a_drop() {
        let diagnostics = crate::diagnostics::Diagnostics::default();
        let opts = SimplifyOptions::default();
        for repr in [Representation::Geometry, Representation::Square] {
            let fine = CascadeStep {
                repr,
                ..CascadeStep::geom(1.0)
            };
            let coarse = CascadeStep {
                repr,
                ..CascadeStep::geom(4.0)
            };
            let mut checked = 0;
            for i in 0..2000 {
                let source = Geometry::MultiPolygon(MultiPolygon::new(vec![
                    placeholder_square(Point::new(i as f64 * 100.0, 0.0), 0.1),
                    placeholder_square(Point::new(i as f64 * 100.0, 20.0), 2.0),
                ]));
                let Simplified::Keep(Geometry::MultiPolygon(out)) =
                    simplify_cascade(&source, &[fine], &opts, &diagnostics)
                else {
                    panic!("large part must survive");
                };
                if out.0.len() != 1 {
                    continue;
                }
                checked += 1;
                let direct = simplify_cascade(&source, &[coarse], &opts, &diagnostics);
                let cascaded = simplify_cascade(&source, &[fine, coarse], &opts, &diagnostics);
                assert_eq!(cascaded, direct, "{repr:?}, source {source:?}");
            }
            assert!(
                checked > 1900,
                "only {checked} cases dropped the first part"
            );
        }
    }

    /// A square kept at a fine step must be re-dithered on the source's area
    /// and anchor at the coarser one, exactly as if that level were
    /// simplified from the source (#749). Covers the zoom-band square steps
    /// and the plain geometry steps a quality-matched run
    /// (`--verbatim --simplify-factor 1`) takes.
    #[test]
    fn cascade_square_dither_uses_source_area() {
        for (repr, collapse) in [
            (Representation::Square, CollapseMode::Square),
            (
                Representation::Geometry,
                SimplifyOptions::default().collapse,
            ),
        ] {
            let opts = SimplifyOptions {
                collapse,
                ..Default::default()
            };
            let diagnostics = crate::diagnostics::Diagnostics::default();
            let fine = CascadeStep {
                repr,
                ..CascadeStep::geom(2.0)
            };
            let coarse = CascadeStep {
                repr,
                ..CascadeStep::geom(8.0)
            };
            let mut checked = 0;
            for i in 0..2000 {
                let anchor = Point::new(i as f64 * 10.0, 0.0);
                let geom = Geometry::Polygon(placeholder_square(anchor, 1.0));
                let Simplified::Keep(_) = simplify_cascade(&geom, &[fine], &opts, &diagnostics)
                else {
                    continue;
                };
                checked += 1;
                let cascaded = simplify_cascade(&geom, &[fine, coarse], &opts, &diagnostics);
                let direct = simplify_cascade(&geom, &[coarse], &opts, &diagnostics);
                assert_eq!(
                    cascaded, direct,
                    "{repr:?}: cascade must dither on the original area, anchor {anchor:?}"
                );
            }
            assert!(checked > 20, "{repr:?}: only {checked} squares kept");
        }
    }
    /// A repair can split a source Polygon into a MultiPolygon at a fine
    /// cascade step. When its parts collapse at a coarser step, the feature
    /// must be dithered once on the source polygon, as `--no-cascade` does,
    /// not each part on itself: a part that is already a square would keep
    /// `p` at 1/4 and survive to z0 (#749, `ftw-moldova-z10` with
    /// `--polygon-visibility 0`).
    #[test]
    fn split_source_polygon_dithers_on_the_source() {
        let opts = SimplifyOptions {
            collapse: CollapseMode::Square,
            ..Default::default()
        };
        let diagnostics = crate::diagnostics::Diagnostics::default();
        let mut kept = 0;
        for i in 0..2000 {
            let anchor = Point::new(i as f64 * 10.0, 0.0);
            let source = Geometry::Polygon(placeholder_square(anchor, 1.0));
            // The previous level's square, held as a one-part MultiPolygon.
            let working =
                Geometry::MultiPolygon(MultiPolygon::new(vec![placeholder_square(anchor, 4.0)]));
            let (cascaded, _) = simplify_for_level_checked(
                &working,
                8.0,
                None,
                &opts,
                &diagnostics,
                &source,
                None,
                None,
            );
            let direct = simplify_for_level(&source, 8.0, &opts, &diagnostics);
            kept += usize::from(matches!(direct, Simplified::Keep(_)));
            assert_eq!(cascaded, direct, "anchor {anchor:?}");
        }
        // About 2000 / 64 keep a square; the old per-part dither kept ~500.
        assert!((5..100).contains(&kept), "kept {kept}");
    }
}

#[cfg(test)]
mod phase1_cost_tests {
    use super::*;
    use std::hint::black_box;

    fn sawtooth_ring(n: usize) -> Vec<geo::Coord<f64>> {
        let mut coords: Vec<_> = (0..n - 3)
            .map(|i| geo::Coord {
                x: i as f64,
                y: if i % 2 == 0 { 0.0 } else { 1.0 },
            })
            .collect();
        coords.push(geo::Coord {
            x: (n - 4) as f64,
            y: -2.0,
        });
        coords.push(geo::Coord { x: 0.0, y: -2.0 });
        coords.push(coords[0]);
        coords
    }

    fn measure_ring(n: usize) -> u64 {
        let coords = sawtooth_ring(n);
        RDP_WORK.with(|w| w.set((0, 0)));
        let result = rdp_coords(black_box(&coords), black_box(0.99), RDP_MIN_RING);
        let (visits, pushes) = RDP_WORK.with(std::cell::Cell::get);
        eprintln!(
            "RDP n={n} visits={visits} pushes={pushes} retained={}",
            result.len()
        );
        visits
    }

    #[test]
    #[ignore = "#580 kept open: RDP distance scans are quadratic on sawtooth rings (exponent 2.004); the exact path-hull attempt cost +1.5% instructions on real data and was reverted (see #788 track A)"]
    fn phase1_rdp_work_growth_bound() {
        for n in [1_000, 10_000, 100_000] {
            let work = measure_ring(n);
            let bound = 8 * n as u64 * u64::from(n.ilog2() + 1);
            assert!(
                work <= bound,
                "#580 n={n}: {work} distance visits exceed {bound}"
            );
        }
    }

    #[test]
    fn phase1_unchanged_rejects_equal_count_changed_values() {
        let original = Polygon::new(
            LineString::from(vec![(0., 0.), (2., 0.), (2., 2.), (0., 0.)]),
            vec![],
        );
        let candidate = Polygon::new(
            LineString::from(vec![(0., 0.), (3., 0.), (2., 2.), (0., 0.)]),
            vec![],
        );
        assert!(
            !polygon_unchanged(&candidate, &original),
            "#556 sharing predicate must check values in release too"
        );
    }
}

#[cfg(test)]
mod validity_tests {
    use super::*;
    use geo::{Coord, Intersects, Validation};

    struct Lcg(u64);
    impl Lcg {
        fn next(&mut self, m: u64) -> f64 {
            self.0 = self
                .0
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            ((self.0 >> 33) % m) as f64
        }
        fn ring(&mut self, n: usize, m: u64, off: f64) -> LineString<f64> {
            LineString::new(
                (0..n)
                    .map(|_| Coord {
                        x: off + self.next(m),
                        y: off + self.next(m),
                    })
                    .collect(),
            )
        }
    }

    /// Random polygons on a small integer grid, so collinear edges, repeated
    /// vertices, touching and overlapping rings are common.
    fn random_polygons(seed: u64, count: usize) -> Vec<Polygon<f64>> {
        let mut r = Lcg(seed);
        let rect = |x: f64, y: f64, w: f64, h: f64| {
            LineString::from(vec![(x, y), (x + w, y), (x + w, y + h), (x, y + h), (x, y)])
        };
        (0..count)
            .map(|i| match i % 3 {
                0 => {
                    let n = r.next(40) as usize;
                    Polygon::new(r.ring(n, 19, 0.0), vec![])
                }
                1 => {
                    let holes = (0..=r.next(5) as usize)
                        .map(|_| {
                            let (x, y) = (r.next(22) - 1.0, r.next(22) - 1.0);
                            rect(x, y, r.next(8), r.next(8))
                        })
                        .collect();
                    Polygon::new(rect(0.0, 0.0, 20.0, 20.0), holes)
                }
                _ => {
                    let holes = (0..=r.next(4) as usize)
                        .map(|_| {
                            let n = 3 + r.next(6) as usize;
                            let off = r.next(14) - 1.0;
                            r.ring(n, 9, off)
                        })
                        .collect();
                    let n = 4 + r.next(8) as usize;
                    Polygon::new(r.ring(n, 21, 0.0), holes)
                }
            })
            .collect()
    }

    /// Validates `p`, returning the verdict and the (edge pairs tested,
    /// `relate`) calls it took.
    fn validate_counted(p: &Polygon<f64>) -> (bool, (u64, u64)) {
        VALIDITY_WORK.with(|w| w.set((0, 0)));
        let valid = polygon_is_valid(p);
        (valid, VALIDITY_WORK.with(std::cell::Cell::get))
    }

    fn square(x: f64, y: f64, side: f64) -> LineString<f64> {
        LineString::from(vec![
            (x, y),
            (x + side, y),
            (x + side, y + side),
            (x, y + side),
            (x, y),
        ])
    }

    /// geo runs its exact segment predicate on all n(n-1) ordered edge
    /// pairs: 3,998,000 for this ring. Only neighbours' boxes overlap, so
    /// exactly the n neighbouring pairs (the closing pair included) are
    /// tested; zero would mean the scan was bypassed.
    #[test]
    fn ring_check_runs_exact_predicate_only_on_overlapping_boxes() {
        let n: u32 = 2_000;
        let ring: Vec<_> = (0..n)
            .map(|i| {
                let t = std::f64::consts::TAU * f64::from(i) / f64::from(n);
                (100.0 * t.cos(), 100.0 * t.sin())
            })
            .collect();
        let p = Polygon::new(LineString::from(ring), vec![]);
        let (valid, (exact, relates)) = validate_counted(&p);
        assert!(valid && p.is_valid());
        assert_eq!(exact, u64::from(n), "edge pairs tested");
        assert_eq!(relates, 0);
    }

    /// geo runs one `relate` per hole against the exterior and one per
    /// pair of holes: 100 + 4,950 here. Disjoint holes need none.
    #[test]
    fn disjoint_holes_need_no_relate() {
        let holes = (0..100)
            .map(|i| {
                square(
                    f64::from(i % 10) * 10.0 + 1.0,
                    f64::from(i / 10) * 10.0 + 1.0,
                    5.0,
                )
            })
            .collect();
        let p = Polygon::new(square(0.0, 0.0, 100.0), holes);
        let (valid, (_, relates)) = validate_counted(&p);
        assert!(valid && p.is_valid());
        assert_eq!(relates, 0);

        // A hole touching the exterior along an edge is invalid as in geo.
        let touching = Polygon::new(square(0.0, 0.0, 100.0), vec![square(0.0, 10.0, 5.0)]);
        let (valid, (_, relates)) = validate_counted(&touching);
        assert_eq!(valid, touching.is_valid());
        assert!(!valid);
        assert_eq!(relates, 0);
    }

    #[test]
    fn segment_distance_is_geos_but_for_the_last_bits() {
        use geo::Distance;
        let mut r = Lcg(41);
        for i in 0..200_000 {
            // Small integers, so points on, before and past the segment and
            // segments of no length are common; then uneven ones.
            let k = if i % 2 == 0 { 1.0 } else { 1.0 / 7.3 };
            let mut c = || geo::Coord {
                x: (r.next(9) - 4.0) * k,
                y: (r.next(9) - 4.0) * k,
            };
            let (p, a, b) = (c(), c(), c());
            let want: f64 = geo::Euclidean.distance(p, &geo::Line::new(a, b));
            let got = segment_distance(a, b)(p);
            assert!((got - want).abs() <= want * 4e-16, "{got} against {want}");
        }
    }

    /// Holes that cross each other or the exterior, one with a repeated
    /// vertex, are invalid without a `relate`.
    #[test]
    fn crossing_holes_need_no_relate() {
        // Holes that touch the exterior and each other at a vertex, or at a
        // point inside an edge, are valid without one.
        let diamond = |x: f64, y: f64| {
            LineString::from(vec![(x - 5.0, y), (x, y - 5.0), (x + 5.0, y), (x, y + 5.0)])
        };
        let holes = vec![diamond(5.0, 50.0), diamond(15.0, 50.0), diamond(12.5, 57.5)];
        let mut p = Polygon::new(square(0.0, 0.0, 100.0), holes);
        // The last shares half an edge with the second.
        assert_eq!(
            validate_counted(&p),
            (p.is_valid(), (validate_counted(&p).1 .0, 0))
        );
        assert!(!p.is_valid());
        p.interiors_mut(|holes| holes[2] = square(5.0, 55.0, 5.0));
        assert_eq!(validate_counted(&p).1 .1, 0);
        assert!(polygon_is_valid(&p) && p.is_valid());

        let mut repeated = square(25.0, 25.0, 10.0);
        repeated.0.insert(1, repeated.0[0]);
        for holes in [
            vec![square(-5.0, 20.0, 10.0)],
            vec![square(20.0, 20.0, 10.0), repeated],
        ] {
            let p = Polygon::new(square(0.0, 0.0, 100.0), holes);
            let (valid, (_, relates)) = validate_counted(&p);
            assert_eq!((valid, relates), (false, 0));
            assert!(!p.is_valid());
        }
    }

    /// Concave and convex rings of either winding on a grid so small that
    /// they touch at corners of every kind, in edges and along them.
    #[test]
    fn touching_rings_are_decided_as_geo_does() {
        const SHAPES: [&[(f64, f64)]; 6] = [
            &[(0., 0.), (2., 0.), (2., 2.), (0., 2.)],
            &[(0., 0.), (4., 0.), (4., 2.), (2., 2.), (2., 4.), (0., 4.)],
            &[(0., 0.), (4., 2.), (0., 4.), (1., 2.)],
            &[(1., 0.), (2., 1.), (1., 2.), (0., 1.)],
            &[(0., 0.), (3., 0.), (0., 3.)],
            &[(0., 0.), (4., 0.), (4., 4.), (2., 1.), (0., 4.)],
        ];
        let mut r = Lcg(802);
        let mut ring = |k: f64, room: u64| {
            let shape = SHAPES[r.next(6) as usize];
            let (dx, dy, turn) = (r.next(room), r.next(room), r.next(4));
            let mut c: Vec<(f64, f64)> = shape
                .iter()
                .map(|&(x, y)| {
                    let (x, y) = (x * k, y * k);
                    let (x, y) = if turn >= 2.0 {
                        (4.0 * k - x, y)
                    } else {
                        (x, y)
                    };
                    (x + dx, y + dy)
                })
                .collect();
            if turn % 2.0 == 1.0 {
                c.reverse();
            }
            let start = r.next(c.len() as u64) as usize;
            c.rotate_left(start);
            c.push(c[0]);
            LineString::from(c)
        };
        let mut touching = [0; 2];
        for i in 0..30_000 {
            let mut holes = vec![ring(1.0, 11), ring(0.5, 13)];
            // Either may hold the other.
            holes.rotate_left(i % 2);
            let p = Polygon::new(ring(3.0, 1), holes);
            let want = p.is_valid();
            let (valid, (_, relates)) = validate_counted(&p);
            assert_eq!(valid, want, "{p:?}");
            assert_eq!(relates, 0, "{p:?}");
            let [e, a, b] = [p.exterior(), &p.interiors()[0], &p.interiors()[1]];
            if valid {
                touching[0] += usize::from(e.intersects(a) || e.intersects(b));
                touching[1] += usize::from(a.intersects(b));
            }
        }
        assert!(touching.iter().all(|&n| n > 50), "{touching:?}");
    }

    #[test]
    fn polygon_is_valid_matches_geo_on_random_polygons() {
        let mut valid = [0usize; 2];
        for p in random_polygons(127, 60_000) {
            let want = p.is_valid();
            valid[usize::from(p.interiors().is_empty())] += usize::from(want);
            assert_eq!(polygon_is_valid(&p), want, "{p:?}");
        }
        // Both verdicts occur often enough to mean something.
        assert!(valid[0] > 1_000 && valid[1] > 1_000, "{valid:?}");
    }
}

#[cfg(test)]
#[path = "simplify_shared_border_tests.rs"]
mod shared_border_tests;
