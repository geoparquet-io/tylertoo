//! Public conversion options, reports and entry points.
//!
//! Production streams: every run goes through the stages in `super::stream`
//! (preflight, pass-1 scan, assignment, carriers, writer setup, and
//! write/report), reading Parquet batches on demand. Tests can swap in the
//! test-only `super::source::MemorySource`, which retains input batches in
//! memory, via `super::source::with_eager_input`. Both readers preserve
//! input order and use the same row addresses throughout the pipeline.
//!
//! Canonical duplicating levels and all partitioning levels retain original
//! geometries. Other duplicating levels run the shared generalization stage.
//! The `streaming_matches_in_memory_*` tests pin the storage-mode equivalence.

#[cfg(test)]
use super::assign::AssignFeature;
#[cfg(test)]
use geoarrow::array::from_arrow_array;
use std::collections::HashMap;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use arrow_array::{Array, RecordBatch, UInt32Array};
use arrow_schema::{DataType, Field, Schema, SchemaRef};
use arrow_select::take::take;
use geo::BoundingRect;
use geo::Geometry;
use geo_traits::to_geo::ToGeoGeometry;
use geo_traits::{
    CoordTrait, GeometryCollectionTrait, GeometryTrait, GeometryType as TraitGeometryType,
    LineStringTrait, MultiLineStringTrait, MultiPointTrait, MultiPolygonTrait, PointTrait,
    PolygonTrait,
};
use geoarrow::array::GeometryBuilder;
use geoarrow::datatypes::GeometryType;
use geoarrow_array::capacity::GeometryCapacity;
use geoarrow_array::GeoArrowArray;

use crate::input::InputSource;
use crate::input_set::ConvertSource;
use serde::Serialize;

use crate::shard::TileRange;
use crate::tile::MAX_ZOOM;

use super::assign::{
    AssignConfig, DensityBudgetConfig, FeatureKind, FeatureTable, SUPERCELL_GSD_FACTOR,
};
use super::cluster::{
    build_cluster_tables_summing, verify_sum_invariant, AccumulateSpec, ClusterEntry, ClusterSums,
    ClusterTables, POINT_COUNT_COLUMN,
};
use super::coalesce::{
    coalesce_level_lines_with, CoalesceParams, ExactChains, BOUNDED_COALESCE_MAX_LEVEL_ROWS,
    COALESCED_COUNT_COLUMN, COALESCE_NOMINAL_BYTES_PER_LINE, DEFAULT_COALESCE_MAX_LEVEL_ROWS,
    DEFAULT_JUNCTION_ANGLE_DEG, DEFAULT_SNAP_GSD_FACTOR,
};
use super::ladder::{
    build_ladder, dense_rank_span, entry_levels, EntryZoomKind, EntryZoomLadder, EntryZoomSpec,
};
use super::level::{
    gsd_with_base, zoom_for_gsd, AccumulatedColumn, ClusterCategories, ClusteringProvenance,
    CoalescingProvenance, Crs, DensityProvenance, EntryZoomProvenance, Generalization,
    GeneralizationLevel, MemoryProfile, Mode, RankingProvenance, RepresentationBandProvenance,
    GSD_TILE_BASE,
};
use super::pipeline::{MemoryLimit, MemoryLimitSource};
use super::properties::{PropertySelection, PropertySelectionError};
use super::read::ReadPass;
use super::simplify::{
    simplify_for_level, CollapseMode, Representation, Simplified, SimplifyOptions,
};
use super::writer::{LevelWriteOutcome, RowGroupSizePolicy, WriterError, LEVEL_COLUMN};

/// How the caller specifies the overview levels.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[non_exhaustive]
pub enum LevelPlan {
    /// A Web Mercator zoom range, mapped through `gsd_for_zoom`. `min_zoom`
    /// is the coarsest (level 0), `max_zoom` the finest. Both inclusive.
    ZoomRange {
        /// Coarsest zoom (level 0).
        min_zoom: u8,
        /// Finest zoom (canonical level in duplicating mode).
        max_zoom: u8,
    },
    /// An explicit list of per-level GSDs in **meters**, coarse→fine (strictly
    /// decreasing). No `zoom` is recorded on the levels.
    Gsds(Vec<f64>),
}

/// Maximum number of levels a plan may resolve to. The per-feature winner
/// tables store level indices as `u8` (with `u8::MAX` reserved as the
/// streaming pipeline's "no feature on this row" sentinel), so plans beyond
/// 255 levels are rejected instead of silently wrapping.
pub(super) const MAX_LEVELS: usize = 255;

impl LevelPlan {
    /// Reject a plan that asks for a zoom above [`MAX_ZOOM`] (#371).
    ///
    /// Called from [`LevelPlan::resolve`] *and* from `validate_options`, which
    /// runs before the input is even opened — the point of the check is that
    /// `--max-zoom 33` fails in milliseconds instead of spinning at 100% CPU
    /// with growing RSS through a conversion whose output would be corrupt.
    ///
    /// Both arms are covered. An explicit [`ZoomRange`](LevelPlan::ZoomRange)
    /// is checked directly — `min_zoom` as well as `max_zoom`, since either can
    /// be handed in above the ceiling; an explicit [`Gsds`](LevelPlan::Gsds)
    /// plan records no zoom, so it is checked through the same §5.2 inverse the
    /// exporter uses to derive one ([`zoom_for_gsd`]) — otherwise a small
    /// enough `--gsd` walks straight past `--max-zoom`.
    pub(super) fn check_zoom_ceiling(&self) -> Result<(), ConvertError> {
        let ceiling = MAX_ZOOM;
        match self {
            LevelPlan::ZoomRange { min_zoom, max_zoom } => {
                // `min_zoom` first: with both out of range, the coarsest end is
                // the more useful thing to name, and `min > max` (reported by
                // `resolve`) would otherwise mask a z33 minimum entirely.
                for (flag, z) in [("--min-zoom", *min_zoom), ("--max-zoom", *max_zoom)] {
                    if z > ceiling {
                        return Err(ConvertError::ZoomAboveCeiling {
                            asked: format!("{flag} {z}"),
                            zoom: i64::from(z),
                            ceiling,
                        });
                    }
                }
            }
            LevelPlan::Gsds(gsds) => {
                // #506: the exporter derives each level's zoom from its GSD
                // through the §5.2 inverse below and keys that level's tiles
                // by PMTiles tile id *within* it, so two levels sharing a
                // zoom write that zoom's ids twice. `previous` carries the
                // last level's `(index, gsd, derived zoom)` so the collision
                // is named here rather than at export, after a full scan.
                let mut previous: Option<(usize, f64, i64)> = None;
                for (i, &g) in gsds.iter().enumerate() {
                    // #371: a non-finite GSD has no meaningful zoom — `inf`
                    // inverts to z = -inf, which is below the ceiling, so it
                    // used to pass validation, convert, and only then fail at
                    // export with "implies zoom 9223372036854775807". It is a
                    // nonsense value; say so here, before any work.
                    if !g.is_finite() || g <= 0.0 {
                        return Err(ConvertError::InvalidLevels(Self::bad_gsd_message(i, g)));
                    }
                    let z = zoom_for_gsd(g).round();
                    if z > f64::from(ceiling) {
                        let implied = z.min(i64::MAX as f64) as i64;
                        return Err(ConvertError::ZoomAboveCeiling {
                            asked: format!(
                                "--gsd {g} (ground sample distance in meters), \
                                 which implies z{implied}"
                            ),
                            zoom: implied,
                            ceiling,
                        });
                    }
                    // Mirror `export::zoom_for_level`'s `implied.max(0)`: a
                    // GSD coarser than the zoom-0 threshold inverts to a
                    // negative zoom and is clamped to 0, so two such levels
                    // collide on z0 just as surely as `--gsd 20,19` collides
                    // on z11.
                    let derived = z.max(0.0) as i64;
                    if let Some((prev_i, prev_g, prev_z)) = previous {
                        if derived <= prev_z {
                            return Err(ConvertError::InvalidLevels(format!(
                                "overview levels {prev_i} (gsd {prev_g} m, zoom {prev_z}) and \
                                 {i} (gsd {g} m, zoom {derived}) do not resolve to strictly \
                                 increasing Web Mercator zooms; every gsd level must map to a \
                                 distinct zoom (spec §5.2), or the export writes one zoom's \
                                 tile ids twice"
                            )));
                        }
                    }
                    previous = Some((i, g, derived));
                }
            }
        }
        Ok(())
    }

    /// The one wording for a GSD that is not a finite positive number, shared
    /// by [`check_zoom_ceiling`](LevelPlan::check_zoom_ceiling) and
    /// [`resolve`](LevelPlan::resolve) so the message does not depend on which
    /// gate happens to run first.
    fn bad_gsd_message(index: usize, gsd: f64) -> String {
        format!("gsd[{index}] = {gsd} must be a finite value > 0")
    }

    /// Resolve to the coarse→fine list of `(gsd_meters, zoom?)` level specs.
    ///
    /// `gsd_base` is the GSD tile-band base (spec §5.2 / Q6); it scales the
    /// per-zoom GSDs of a [`ZoomRange`](LevelPlan::ZoomRange) plan and has no
    /// effect on an explicit [`Gsds`](LevelPlan::Gsds) plan (those GSDs are
    /// already in meters).
    pub(super) fn resolve(&self, gsd_base: f64) -> Result<Vec<(f64, Option<u8>)>, ConvertError> {
        let check_len = |n: usize| {
            if n > MAX_LEVELS {
                return Err(ConvertError::InvalidLevels(format!(
                    "{n} levels requested; at most {MAX_LEVELS} levels are supported"
                )));
            }
            Ok(())
        };
        self.check_zoom_ceiling()?;
        match self {
            LevelPlan::ZoomRange { min_zoom, max_zoom } => {
                if min_zoom > max_zoom {
                    return Err(ConvertError::InvalidLevels(format!(
                        "--min-zoom {min_zoom} (min_zoom) must be <= --max-zoom {max_zoom} (max_zoom)"
                    )));
                }
                check_len(*max_zoom as usize - *min_zoom as usize + 1)?;
                Ok((*min_zoom..=*max_zoom)
                    .map(|z| (gsd_with_base(z, gsd_base), Some(z)))
                    .collect())
            }
            LevelPlan::Gsds(gsds) => {
                if gsds.is_empty() {
                    return Err(ConvertError::InvalidLevels(
                        "explicit gsd list must be non-empty".to_string(),
                    ));
                }
                check_len(gsds.len())?;
                let mut prev: Option<f64> = None;
                for (i, &g) in gsds.iter().enumerate() {
                    // #371: `inf` is rejected here too — it is not a GSD, and
                    // downstream it inverts to a zoom of -inf.
                    if !g.is_finite() || g <= 0.0 {
                        return Err(ConvertError::InvalidLevels(Self::bad_gsd_message(i, g)));
                    }
                    if let Some(p) = prev {
                        if g >= p {
                            return Err(ConvertError::InvalidLevels(format!(
                                "gsd list must be strictly decreasing coarse→fine (gsd[{i}] = {g} >= previous {p})"
                            )));
                        }
                    }
                    prev = Some(g);
                }
                Ok(gsds.iter().map(|&g| (g, None)).collect())
            }
        }
    }
}

/// A categorical (class-aware) cell-winner ranking (Q1, tier 1 / tier 3).
///
/// Maps the string values of a column to numeric priorities. Higher priority
/// **wins** a grid cell — matching [`assign`](super::assign)'s default
/// `SortDirection::Desc` (larger `sort_key` wins). A feature whose column value
/// is present but not in [`ranks`](ClassRanking::ranks) is assigned
/// [`unknown_rank`](ClassRanking::unknown_rank), which — as long as it is below
/// every named rank — **loses to all named classes but still beats a
/// null/missing value** (nulls encode as `None`, which loses to any `Some` in
/// the priority order).
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[non_exhaustive]
pub struct ClassRanking {
    /// Name of the (Utf8/LargeUtf8) column whose values are ranked.
    pub(crate) column: String,
    /// `(value, priority)` pairs; higher priority wins the cell. Order is
    /// irrelevant (looked up by value).
    pub(crate) ranks: Vec<(String, f64)>,
    /// Priority for a present-but-unranked value. Set below every named rank so
    /// unknown classes lose to known ones but beat nulls.
    pub(crate) unknown_rank: f64,
}

impl ClassRanking {
    /// Name of the (Utf8/LargeUtf8) column whose values are ranked.
    pub fn column(&self) -> &str {
        &self.column
    }

    /// `(value, priority)` pairs; higher priority wins the cell.
    pub fn ranks(&self) -> &[(String, f64)] {
        &self.ranks
    }

    /// Priority for a present-but-unranked value.
    pub fn unknown_rank(&self) -> f64 {
        self.unknown_rank
    }

    /// Build a ranking from `(value, priority)` pairs, enforcing the rules
    /// every spelling of a class ranking shares (#445: the `--class-rank`
    /// string via [`parse_class_rank`], and the Python `class_ranks` dict):
    ///
    /// - at least one pair;
    /// - every priority, and an explicit `unknown_rank`, finite (#428). A NaN
    ///   is not ordered, so the incumbent of a contested cell would silently
    ///   keep it; and the `min` fold below ignores NaN, so one would leave the
    ///   derived unknown rank at +inf — unlisted values outranking every
    ///   listed class, the inverse of the documented rule;
    /// - `unknown_rank` defaulting to `min(priorities) - 1`, so unlisted values
    ///   lose to every listed class but still beat nulls.
    ///
    /// # Errors
    ///
    /// The first rule broken, as a [`ClassRankingError`].
    pub fn new(
        column: impl Into<String>,
        ranks: Vec<(String, f64)>,
        unknown_rank: Option<f64>,
    ) -> Result<Self, ClassRankingError> {
        if ranks.is_empty() {
            return Err(ClassRankingError::Empty);
        }
        // The one finiteness rule and message (#428), shared with a
        // struct-literal ranking's check in `validate_options`.
        if let Some((class, rank)) = super::config::first_non_finite_rank(&ranks, unknown_rank) {
            return Err(ClassRankingError::NotFinite { class, rank });
        }
        let min_rank = ranks.iter().map(|(_, r)| *r).fold(f64::INFINITY, f64::min);
        Ok(Self {
            column: column.into(),
            ranks,
            unknown_rank: unknown_rank.unwrap_or(min_rank - 1.0),
        })
    }
}

/// Why [`ClassRanking::new`] refused a ranking.
///
/// `#[non_exhaustive]`: new rules are added without a breaking change; match
/// with a wildcard arm. Every variant is a usage error
/// ([`ErrorKind::Usage`](crate::ErrorKind::Usage)).
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
#[non_exhaustive]
pub enum ClassRankingError {
    /// No `(value, priority)` pair.
    #[error("at least one class rank is required")]
    Empty,
    /// A priority, or the explicit unknown-class rank, is not finite (#428).
    #[error("{}", super::config::rank_not_finite_message(class.as_deref(), *rank))]
    #[non_exhaustive]
    NotFinite {
        /// The class, or `None` for the unknown-class rank.
        class: Option<String>,
        /// The rank.
        rank: f64,
    },
}

impl crate::error::Classify for ClassRankingError {
    fn kind(&self) -> crate::error::ErrorKind {
        crate::error::ErrorKind::Usage
    }
}

/// Upper bound on how many `(value, priority)` pairs are echoed into the
/// footer provenance block (§3.5). Larger maps record only the mode + column.
const MAX_PROVENANCE_RANKS: usize = 64;

/// Built-in Overture transportation `class` ranking (Q1, tier 3 auto-detect).
///
/// Spine (highest→lowest, always holds): motorway > trunk > primary >
/// secondary > tertiary > residential > unclassified > service. Below service
/// come the remaining pedestrian/minor classes, then everything unrecognized
/// (rail classes, the literal `unknown`, driveways, …) falls to
/// [`unknown_rank`](ClassRanking::unknown_rank).
pub fn overture_road_ranking(column: String) -> ClassRanking {
    // Descending priorities; spine first (see doc comment), then the tail.
    let ordered = [
        "motorway", // spine
        "trunk",
        "primary",
        "secondary",
        "tertiary",
        "residential",
        "unclassified",
        "service",
        "living_street", // tail (all below service)
        "pedestrian",
        "track",
        "cycleway",
        "bridleway",
        "footway",
        "steps",
        "path",
        "driveway",
        "parking_aisle",
    ];
    let n = ordered.len();
    let ranks = ordered
        .iter()
        .enumerate()
        // Highest priority for the first entry; all strictly positive so every
        // named class beats unknown_rank (0.0).
        .map(|(i, &c)| (c.to_string(), (n - i) as f64))
        .collect();
    ClassRanking {
        column,
        ranks,
        unknown_rank: 0.0,
    }
}

/// Known Overture transportation `class` / `road_class` vocabulary, used only to
/// decide whether an auto-detected `class`/`road_class` column is *actually* a
/// road-class column (overlap gate). Includes rail/pedestrian values that the
/// ranking itself leaves at `unknown_rank`.
pub(super) const KNOWN_ROAD_CLASSES: &[&str] = &[
    "motorway",
    "trunk",
    "primary",
    "secondary",
    "tertiary",
    "residential",
    "unclassified",
    "service",
    "living_street",
    "pedestrian",
    "track",
    "cycleway",
    "bridleway",
    "footway",
    "steps",
    "path",
    "driveway",
    "parking_aisle",
    "unknown",
    // rail subtype classes (present in Overture transportation extracts)
    "standard_gauge",
    "light_rail",
    "tram",
    "subway",
    "monorail",
    "funicular",
];

/// Minimum number of *distinct* known road classes a candidate column must
/// contain before auto-detection treats it as Overture roads.
pub(super) const ROAD_VOCAB_MIN_DISTINCT: usize = 3;

/// How a remote input is staged to local disk for the passes
/// ([`ConvertOptions::remote_staging`]). Output is identical whichever is
/// chosen; only disk, network traffic and time differ.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
#[non_exhaustive]
pub enum RemoteStaging {
    /// `full`, unless the full staging would not fit the spill volume's free
    /// space, or the run is a sharded build's coarse job (which reads the
    /// whole input to draw only the coarse zooms): then `rolling`. The
    /// default.
    #[default]
    Auto,
    /// Pass 0 stages every selected row group's projected columns before
    /// the passes start (#286/#788): the network is read once, and the spill
    /// grows to the whole staged input.
    Full,
    /// Each read stages windows of about [`ROLLING_STAGE_WINDOW`] bytes ahead
    /// of the reader and frees each one once read, so the spill holds about
    /// two windows. Every pass fetches the columns it reads, so the network
    /// carries more than `full` does (pass 1's geometry is fetched again in
    /// pass 2).
    Rolling,
}

impl RemoteStaging {
    /// The CLI / Python spelling, the inverse of [`FromStr`](std::str::FromStr).
    pub fn as_str(self) -> &'static str {
        match self {
            RemoteStaging::Auto => "auto",
            RemoteStaging::Full => "full",
            RemoteStaging::Rolling => "rolling",
        }
    }
}

/// The spelling [`RemoteStaging::as_str`] gives.
impl std::fmt::Display for RemoteStaging {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for RemoteStaging {
    type Err = String;

    /// Parse the CLI / Python spelling (auto|full|rolling), case-sensitively.
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "auto" => Ok(RemoteStaging::Auto),
            "full" => Ok(RemoteStaging::Full),
            "rolling" => Ok(RemoteStaging::Rolling),
            other => Err(format!(
                "invalid remote staging '{other}' (auto|full|rolling)"
            )),
        }
    }
}

/// Staged bytes per window under [`RemoteStaging::Rolling`]. The spill holds
/// about two windows: the one being read and the one being fetched.
pub const ROLLING_STAGE_WINDOW: u64 = 2 << 30;

/// Overrides [`ROLLING_STAGE_WINDOW`], in bytes.
pub(crate) const ROLLING_WINDOW_ENV: &str = "TYLERTOO_ROLLING_STAGE_WINDOW";

/// Options for [`convert_to_overviews`].
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[cfg_attr(feature = "cli", derive(clap::Args))]
#[serde(default, deny_unknown_fields)]
#[cfg_attr(feature = "cli", command(group(clap::ArgGroup::new("overview_only").multiple(true))))]
#[non_exhaustive]
pub struct ConvertOptions {
    /// Level materialization mode. Default [`Mode::Duplicating`].
    #[cfg_attr(feature = "cli", arg(long, default_value = Self::default().mode.as_str(), value_parser = super::config::cli::spelled::<Mode>(&["duplicating", "partitioning"])))]
    #[cfg_attr(feature = "cli", arg(help = "Level layout: `duplicating` writes each level in full, and `partitioning` writes each feature once, at its coarsest level", long_help = None))]
    #[cfg_attr(feature = "cli", arg(group = "overview_only"))]
    pub mode: Mode,
    /// How levels are specified (zoom range or explicit GSDs).
    #[cfg_attr(feature = "cli", arg(skip = Self::default().levels))]
    pub levels: LevelPlan,
    /// `--max-zoom auto` (#444): the conversion estimates the finest zoom
    /// from its own input and writes it into a [`LevelPlan::ZoomRange`]'s
    /// `max_zoom` before anything else reads the plan. Ignored (with a log
    /// line) for an explicit GSD list.
    ///
    /// The pick is capped at the plan's `max_zoom` (`--max-zoom auto:N`,
    /// #793): set it to 16, the auto ceiling, for an uncapped estimate, or
    /// lower to cap it. Before 0.9 the plan's `max_zoom` was ignored here, so
    /// a caller that set `auto_max_zoom` with any other `max_zoom` now gets a
    /// capped pick.
    ///
    /// The estimate reads the same source the conversion then reads, so a
    /// remote input's sampled chunks are fetched once (#788). Not a keyword
    /// of its own: callers set it from `max_zoom="auto"` / `--max-zoom auto`.
    #[serde(skip)]
    #[cfg_attr(feature = "cli", arg(skip = false))]
    pub auto_max_zoom: bool,
    /// The caller named no max zoom, so `auto` gives way where it does not
    /// serve (#964): `TilesOptions::settle_max_zoom`, the only reader.
    #[serde(skip)]
    #[cfg_attr(feature = "cli", arg(skip))]
    pub(crate) max_zoom_unset: bool,
    /// The zoom thinning counts from when it is coarser than the plan's
    /// `max_zoom`: the assignment, the density budget and coalescing treat it
    /// as their finest level. From it down, every level keeps every feature as
    /// its own row and only loses vertices (tippecanoe's base zoom). `None`:
    /// count from `max_zoom`.
    /// Only the `auto_max_zoom` resolution sets it.
    #[serde(skip)]
    #[cfg_attr(feature = "cli", arg(skip))]
    pub(crate) thinning_base_zoom: Option<u8>,
    /// Thinning / visibility / sort configuration for level assignment.
    #[serde(flatten)]
    #[cfg_attr(feature = "cli", command(flatten))]
    pub assign: AssignConfig,
    /// Attribute-driven entry zoom (#364): a magnitude ladder that decides how
    /// early each feature may appear, overriding the visibility gate and
    /// cell-winner thinning rather than acting after them.
    ///
    /// For nested-band data the strongest signal is carried by the physically
    /// *smallest* feature, so geometry-ranked thinning gets coarse levels
    /// backwards. [`sort_key`](Self::sort_key) cannot fix that on its own — it
    /// chooses between features competing for a cell, and the gate has already
    /// dropped the small ones on size.
    #[cfg_attr(feature = "cli", arg(skip = Self::default().entry_zoom))]
    pub entry_zoom: Option<EntryZoomSpec>,
    /// Optional column name whose (numeric) value is used as the cell-winner
    /// sort key. Mutually exclusive with [`class_ranking`](Self::class_ranking).
    ///
    /// A null — or a NaN/infinite value, which is how a float column usually
    /// spells nodata — is a *missing* key: the feature still appears, it just
    /// loses any cell it contests to a feature that has a key
    /// (`extract_sort_keys`).
    #[cfg_attr(
        feature = "cli",
        arg(long, value_name = "COL", help_heading = "Ranking")
    )]
    #[cfg_attr(feature = "cli", arg(help = "Numeric column used to choose each thinning cell's winning feature. Conflicts with `--class-rank`", long_help = None))]
    pub sort_key: Option<String>,
    /// Optional explicit categorical class ranking (Q1 tier 1). Mutually
    /// exclusive with [`sort_key`](Self::sort_key).
    #[cfg_attr(feature = "cli", arg(skip = Self::default().class_ranking))]
    pub class_ranking: Option<ClassRanking>,
    /// Disable tier-3 auto-detection of well-known schemas (Overture roads /
    /// places confidence). No effect when `sort_key` or `class_ranking` is set.
    #[cfg_attr(feature = "cli", arg(long, help_heading = "Ranking"))]
    #[cfg_attr(feature = "cli", arg(help = "Turn off automatic ranking for known schemas (Overture roads `class`/`road_class`, Overture places `confidence`)", long_help = None))]
    pub no_auto_rank: bool,
    /// Per-level simplification options (duplicating mode only).
    #[serde(flatten)]
    #[cfg_attr(feature = "cli", command(flatten))]
    pub simplify: SimplifyOptions,
    /// Zoom-band representation selector (#317 / #279): per-zoom-band
    /// [`Representation`] overrides — e.g. `0-7:point, 8-14:geom` renders
    /// polygonal features as representative points (centroid) at z0–7 and
    /// full geometry at z8–14 in ONE archive, no two-archive merge;
    /// `0-7:square` emits tippecanoe-style area-dithered placeholder squares
    /// for below-tolerance polygons in the band. Zooms not covered by a band
    /// default to [`Representation::Geometry`]. Duplicating mode with a
    /// [`LevelPlan::ZoomRange`] plan only; bands must not overlap, a
    /// non-geometry band must end strictly before `max_zoom` (the canonical
    /// level stays verbatim, spec §2.4), and every zoom coarser than a
    /// `point` zoom must also be `point` (the cascade's point passes through
    /// coarser levels regardless). Within a `point` band, polygons bypass
    /// the visibility gate (a dot is always visible) and thin on the
    /// point-thinning grid; within a `square` band they bypass the gate but
    /// keep the polygon grid. Lines and genuine points are unaffected by
    /// every band kind. Default empty (all levels `geom`).
    #[cfg_attr(feature = "cli", arg(skip = Self::default().representation))]
    pub representation: Vec<RepresentationBand>,
    /// Per-level density budget applied after cell-winner thinning (Q2). Default
    /// enabled; disable via `--no-density-drop` to reproduce pre-Q2 behavior.
    #[serde(flatten)]
    #[cfg_attr(feature = "cli", command(flatten))]
    pub density: DensityBudgetConfig,
    /// GSD tile-band base for zoom→GSD derivation (spec §5.2 / Q6; the cogp-rs
    /// `base` knob). Default [`GSD_TILE_BASE`] (1024). Larger ⇒ smaller GSDs
    /// (finer detail / less thinning); smaller ⇒ larger GSDs (coarser / more
    /// thinning). No effect on an explicit [`LevelPlan::Gsds`] plan.
    #[cfg_attr(feature = "cli", arg(
        long,
        value_name = "F",
        default_value_t = ConvertOptions::default().gsd_base,
        help_heading = "Generalization"
    ))]
    #[cfg_attr(feature = "cli", arg(help = format!("Base of the zoom-to-GSD mapping: a larger base keeps more detail at every level. Uses an equatorial circumference of {circumference} meters. No effect with `--gsd`", circumference = super::level::WEBMERC_CIRCUMFERENCE_M), long_help = None))]
    pub gsd_base: f64,
    /// Emit the optional COGP compatibility footer key (§3.1). Default `false`.
    #[serde(rename = "cogp_compat")]
    #[cfg_attr(feature = "cli", arg(id = "cogp_compat", long = "cogp-compat"))]
    #[cfg_attr(feature = "cli", arg(help = "Write the third-party `cogp` footer key for readers of that overview format. Partitioning mode only", long_help = None))]
    #[cfg_attr(feature = "cli", arg(group = "overview_only"))]
    pub cogp_compat_key: bool,
    /// Maximum row-group size in rows for the output writer.
    #[serde(rename = "row_group_size")]
    #[cfg_attr(feature = "cli", arg(long = "row-group-size", id = "row_group_size",
        default_value_t = ConvertOptions::default().max_row_group_size,
        help_heading = "Output layout"
    ))]
    #[cfg_attr(feature = "cli", arg(help = "Maximum rows per output row group at each level. The cap increases if a level would exceed Parquet's row-group limit", long_help = None))]
    #[cfg_attr(feature = "cli", arg(value_name = "ROW_GROUP_SIZE"))]
    pub max_row_group_size: usize,
    /// How the per-level row-group cap is derived from `max_row_group_size`
    /// (#202). Default [`RowGroupSizePolicy::Constant`]; `ZoomScaled` doubles
    /// the cap per zoom step below the finest level (fewer requests on coarse
    /// bands that wide viewports read mostly whole anyway).
    #[serde(with = "super::config::spelled")]
    #[cfg_attr(feature = "cli", arg(
        long,
        default_value = ConvertOptions::default().row_group_size_policy.as_str(),
        value_parser = super::config::cli::spelled::<RowGroupSizePolicy>(&["constant", "zoom-scaled"]),
        help_heading = "Output layout"
    ))]
    #[cfg_attr(feature = "cli", arg(help = "How the row-group cap varies by level: `constant`, or `zoom-scaled`, which doubles it per zoom step coarser than the finest level", long_help = None))]
    pub row_group_size_policy: RowGroupSizePolicy,
    /// Keep full Parquet statistics on every column (including high-cardinality
    /// string/binary property columns and the WKB geometry column). Default
    /// `false`: those stats are suppressed to keep the footer small (H1); the
    /// bbox covering and `level` column always keep their pruning stats. Set
    /// `true` for clients that push property predicates to the remote file.
    #[cfg_attr(feature = "cli", arg(long, help_heading = "Output layout"))]
    #[cfg_attr(feature = "cli", arg(help = "Keep Parquet min/max stats on every column, even large string and geometry columns. Use it when remote clients filter on property columns", long_help = None))]
    pub full_column_stats: bool,
    /// Rows per Arrow read batch in the streaming pipeline (both passes).
    /// Default [`DEFAULT_READ_BATCH_SIZE`]. Larger batches amortize per-batch
    /// overhead at the cost of proportionally more peak memory; smaller
    /// batches bound memory tighter.
    #[cfg_attr(feature = "cli", arg(
        long,
        value_name = "ROWS",
        default_value_t = ConvertOptions::default().read_batch_size,
        help_heading = "Memory & performance"
    ))]
    #[cfg_attr(feature = "cli", arg(help = format!("Rows per Arrow read batch, in the range {READ_BATCH_SIZE_MIN}..={READ_BATCH_SIZE_MAX}. See <https://geoparquet-io.github.io/tylertoo/reference/tuning/#memory>"), long_help = None))]
    pub read_batch_size: usize,
    /// Memory/throughput profile for the streaming pass-2 engine (#213/#212).
    /// Default [`MemoryProfile::Auto`], resolved per mode + estimated output
    /// size at convert entry. Changes only speed and peak memory, except for
    /// large line inputs with default coalescing limits.
    #[serde(with = "super::config::spelled")]
    #[cfg_attr(feature = "cli", arg(
        long,
        default_value = ConvertOptions::default().profile.as_str(),
        value_parser = super::config::cli::spelled::<MemoryProfile>(&["auto", "speed", "bounded"]),
        help_heading = "Memory & performance"
    ))]
    #[cfg_attr(feature = "cli", arg(help = "Memory profile: `speed` holds everything in RAM, `bounded` spills to disk and holds the least, and `auto` sizes every buffer to the machine and spills when it must. The default mimalloc build also purges freed pages immediately under `bounded` (at a speed cost); a build without mimalloc uses the system allocator. See <https://geoparquet-io.github.io/tylertoo/reference/tuning/#memory>", long_help = None))]
    pub profile: MemoryProfile,
    /// Worker threads in the global Rayon pool (#876). `None` (default):
    /// a positive `RAYON_NUM_THREADS`, else every core under `auto` and
    /// `speed` and at most [`WORKER_THREADS_MAX`] under `bounded`
    /// ([`resolve_worker_threads`]). `0` is refused. The pool is
    /// process-wide: the first run in a process sizes it, and later runs
    /// keep it. A set count also caps the core count the read workers,
    /// in-flight batches and partition wave are sized from. Changes speed
    /// and peak memory only.
    ///
    /// [`WORKER_THREADS_MAX`]: WORKER_THREADS_MAX
    /// [`resolve_worker_threads`]: resolve_worker_threads
    #[cfg_attr(
        feature = "cli",
        arg(long, value_name = "N", help_heading = "Memory & performance")
    )]
    #[cfg_attr(feature = "cli", arg(help = format!("Worker threads for the whole run. Default: every core under `auto` and `speed`, at most {WORKER_THREADS_MAX} under `bounded`; `RAYON_NUM_THREADS` is used when this is unset. The pool is process-wide, so in Python the first call sets it. See <https://geoparquet-io.github.io/tylertoo/reference/tuning/#memory>"), long_help = None))]
    pub workers: Option<usize>,
    /// Bytes of memory the run may use (#876), in place of the detected
    /// figure (the smaller of the cgroup headroom and `MemAvailable`).
    /// `None` (default): `TYLERTOO_AUTO_MEM_LIMIT_BYTES` if set, else the
    /// detected figure. `0` is refused. Every memory probe of the run reads
    /// it, through the process-wide override that options validation sets.
    #[cfg_attr(feature = "cli", arg(
        long,
        value_name = "SIZE",
        value_parser = super::config::cli::parse_size_bytes,
        help_heading = "Memory & performance"
    ))]
    #[cfg_attr(feature = "cli", arg(help = "Memory the run may use, in place of the detected available memory (cgroup limit or `MemAvailable`); overrides `TYLERTOO_AUTO_MEM_LIMIT_BYTES`. See <https://geoparquet-io.github.io/tylertoo/reference/tuning/#memory>", long_help = None))]
    pub memory_limit: Option<usize>,
    /// Number of Arrow read batches allowed in flight through the streaming
    /// pass-2 pipeline at once. Pass 2 splits it in half (#494): one half is
    /// the read-ahead channel, the other the window of batches its consumers
    /// process concurrently, so it sets compute overlap across batches as
    /// well as read-ahead. Default [`IN_FLIGHT_BATCHES_AUTO`], which
    /// [`resolve_in_flight_batches`] expands to the machine's available
    /// parallelism (clamped to `[IN_FLIGHT_BATCHES_MIN, IN_FLIGHT_BATCHES_MAX]`)
    /// at pass-2 setup; any explicit positive value is honoured verbatim, except that pass 2
    /// under `bounded` holds at most 4 in flight.
    /// Higher improves core utilization at proportionally more peak memory
    /// (`in_flight_batches × read_batch_size` input rows resident, plus the
    /// window's output batches). 1 or 2 processes one batch at a time. Output
    /// is byte-identical for every value.
    #[cfg_attr(feature = "cli", arg(
        long,
        value_name = "N|auto",
        default_value = "auto",
        value_parser = super::config::cli::parse_in_flight_batches,
        help_heading = "Memory & performance"
    ))]
    #[cfg_attr(feature = "cli", arg(help = "Read batches in flight at once, or `auto` to size it to the cores. See <https://geoparquet-io.github.io/tylertoo/reference/tuning/#memory>", long_help = None))]
    pub in_flight_batches: usize,
    /// Number of concurrent reader threads pass 2 (#494) and pass 1 (#717)
    /// each split the input across. Default [`READ_WORKERS_AUTO`], which
    /// [`resolve_read_workers`] expands to `min(cores / 4, READ_WORKERS_MAX)`;
    /// `1` reproduces the single sequential reader byte-for-byte, and so does
    /// every other value — workers own disjoint runs of row groups and an
    /// in-order merge re-chunks their output into exactly the batch sequence
    /// one reader would have produced. Explicit values are honoured up to
    /// [`read_workers_ceiling`] and clamped (with a warning) above it. Ignored
    /// for remote inputs (see `super::pipeline`).
    #[cfg_attr(feature = "cli", arg(
        long,
        value_name = "N|auto",
        default_value = "auto",
        value_parser = super::config::cli::parse_read_workers,
        help_heading = "Memory & performance"
    ))]
    #[cfg_attr(feature = "cli", arg(help = format!("Reader threads for both passes, or `auto` to size each pass to the core count, up to {READ_WORKERS_MAX}. See <https://geoparquet-io.github.io/tylertoo/reference/tuning/#memory>"), long_help = None))]
    pub read_workers: usize,
    /// Enable point clustering (plan Q4; opt-in per spec §11 Q4). Duplicating
    /// mode only. When enabled, each level's point cell-winners absorb the
    /// other point features in their cell: the output gains a `point_count`
    /// INT64 NOT NULL column (1 at the canonical level) and the winner keeps
    /// its own geometry and attributes (see [`super::cluster`]). Lines and
    /// polygons are unaffected. Default `false`.
    #[cfg_attr(feature = "cli", arg(long, help_heading = "Clustering"))]
    #[cfg_attr(feature = "cli", arg(help = "Merge each thinning cell's points into its surviving point, which gains a `point_count` column. Duplicating mode only. Reserves `level`, `input_row`, and `point_count`; input columns with these names are renamed by appending underscores until unique", long_help = None))]
    pub cluster: bool,
    /// Numeric per-cluster attribute aggregation (Q6): for each spec, the
    /// winner's value of the column becomes the aggregate over itself + the
    /// absorbed features at that level. Requires [`cluster`](Self::cluster).
    /// Empty by default.
    #[serde(rename = "accumulate_attributes", with = "super::config::accumulation")]
    #[cfg_attr(feature = "cli", arg(long = "accumulate-attribute", id = "accumulate_attributes", value_name = "COL:OP", help_heading = "Clustering", value_parser = parse_accumulate))]
    #[cfg_attr(feature = "cli", arg(help = "Aggregate a numeric column over each cluster as `COL:OP`, where `OP` is `sum`, `max`, `min`, or `mean` (repeatable). Requires `--cluster`", long_help = None))]
    pub accumulate: Vec<AccumulateSpec>,
    /// Count a string column's values per cluster in `COL:value` INT64 columns.
    /// Keep up to 100 values, ranked by frequency then ascending value; count
    /// the rest, nulls, and literal `other` in `COL:other` when needed.
    /// Null count cells mean zero. A point outside any cluster counts 1
    /// for its own value; each row's counts sum to `point_count`.
    /// Requires [`cluster`](Self::cluster). Off by default.
    #[cfg_attr(
        feature = "cli",
        arg(long, value_name = "COL", help_heading = "Clustering")
    )]
    #[cfg_attr(feature = "cli", arg(help = format!("Count a string column's values per cluster in `COL:value` columns (up to {max_categories} values plus `other`, requires `--cluster`)", max_categories = super::cluster::MAX_CLUSTER_CATEGORIES), long_help = None))]
    pub cluster_categories: Option<String>,
    /// Enable line network coalescing (plan Q3). **Default `true`**, chosen
    /// by maintainer render review. At each
    /// non-canonical duplicating level, touching same-class line segments
    /// are chained into single "stroke" LineStrings BEFORE the visibility
    /// gate and thinning run (see [`super::coalesce`]), so fragmented
    /// networks read as connected arteries at coarse zooms. The output
    /// gains a `coalesced_count` INT32 NOT NULL column (source segments
    /// merged per row; 1 for unmerged rows and at the canonical level).
    /// Points and polygons are unaffected.
    ///
    /// **Partitioning mode**: coalescing cannot be represented there (a
    /// merged chain violates §2.3's feature-once/verbatim contract), so
    /// this option is treated as INERT for partitioning conversions — the
    /// output has no `coalesced_count` column and no coalescing provenance.
    /// (The CLI additionally rejects an *explicit* request.)
    #[cfg_attr(feature = "cli", arg(default_value_t = Self::default().coalesce_lines, action = clap::ArgAction::SetFalse, long = "no-coalesce-lines", help_heading = "Line coalescing"))]
    #[cfg_attr(feature = "cli", arg(help = "Turn off line coalescing, which joins touching same-class line segments into longer strokes at coarse levels. Coalescing reserves `coalesced_count`, in addition to `level` and `input_row`; input columns with reserved names are renamed by appending underscores until unique", long_help = None))]
    pub coalesce_lines: bool,
    /// Endpoint snap tolerance for coalescing, in GSD multiples (default
    /// [`DEFAULT_SNAP_GSD_FACTOR`] = 0.0): after exact-endpoint chaining,
    /// chain ends within `factor × gsd` of each other are joined. `<= 0`
    /// disables the snap pass (exact coordinate matching only).
    #[cfg_attr(feature = "cli", arg(
        long,
        value_name = "F",
        default_value_t = ConvertOptions::default().coalesce_snap,
        help_heading = "Line coalescing"
    ))]
    #[cfg_attr(feature = "cli", arg(help = "Join line ends within this many GSDs of each other when coalescing. Set 0 to join only ends that match exactly", long_help = None))]
    pub coalesce_snap: f64,
    /// Optional per-level candidate limit for line coalescing.
    ///
    /// Unset by default: join up to [`DEFAULT_COALESCE_MAX_LEVEL_ROWS`]
    /// (10,000,000) candidate lines or 5.12 GB of modelled line geometry,
    /// whichever comes first. The byte limit uses 512 bytes per line, so
    /// long lines can reach it before the count limit.
    /// Above 2,000,000 lines or 1.024 GB of modelled geometry, the join must
    /// also fit the run's memory allowance: 60% of detected memory or
    /// `--memory-limit`. Otherwise, skip joining and warn with
    /// `--coalesce-max-level-rows` as the remedy. `--profile bounded` stops
    /// at 2,000,000 lines; `--profile speed` skips the memory check.
    ///
    /// With no value set, results can depend on the machine's free memory.
    /// Pass 1 decides once; a saved `--plan` carries that decision for shards
    /// and replays. A value set by the user is the only limit, regardless of
    /// memory: it sets both the line count and the modelled geometry limit
    /// at that count times 512 bytes.
    #[cfg_attr(
        feature = "cli",
        arg(long, value_name = "ROWS", help_heading = "Line coalescing")
    )]
    #[cfg_attr(feature = "cli", arg(help = "Limit candidate lines for joining: default 10,000,000, or less when memory is short; 2,000,000 with --profile bounded. Long lines can reach the geometry-size limit first. Set a value to use only these limits regardless of memory, or --profile speed to skip the memory check", long_help = None))]
    pub coalesce_max_level_rows: Option<usize>,
    /// Junction continuation threshold for coalescing, in degrees (default
    /// [`DEFAULT_JUNCTION_ANGLE_DEG`] = `60`, per maintainer render review).
    /// When `> 0`: at junction nodes (degree >= 3), compatible incident
    /// lines that continue each other within this deviation from straight
    /// merge best-pair-first, so arterials chain THROUGH same-class
    /// crossings (fewer, longer strokes at the cost of over-merging).
    #[cfg_attr(feature = "cli", arg(
        long,
        value_name = "DEG",
        default_value_t = ConvertOptions::default().coalesce_junction_angle,
        help_heading = "Line coalescing"
    ))]
    #[cfg_attr(feature = "cli", arg(help = "Continue a line through a junction when the straightest pair turns by at most this many degrees. Set 0 to stop chains at every junction", long_help = None))]
    pub coalesce_junction_angle: f64,
    /// Regional extract (#102): `[xmin, ymin, xmax, ymax]` in EPSG:4326
    /// lon/lat degrees. When set, the conversion behaves as if the input
    /// contained only the features whose bounding box intersects this region
    /// (closed-interval AABB test): input row groups whose GeoParquet 1.1
    /// bbox covering statistics don't intersect are skipped at the parquet
    /// footer level (their data pages are never read), and features of the
    /// surviving row groups are filtered exactly by their own bbox. A
    /// feature also matches when its copy shifted ±360° intersects the
    /// region, since export draws it there (#342, #643): `-170,0,-150,20`
    /// selects a 0..360 feature stored at lng 200. Inputs
    /// without covering statistics degrade gracefully — every row group is
    /// read and only the exact per-feature filter applies, so the output is
    /// identical either way. Default `None` (full-extent conversion,
    /// byte-identical output to a build without this option).
    #[cfg_attr(feature = "cli", arg(value_parser = super::config::cli::parse_bbox, long, value_name = "XMIN,YMIN,XMAX,YMAX"))]
    #[cfg_attr(feature = "cli", arg(help = "Convert features whose bbox intersects this lon/lat box, or would one ±360° wrap away (0..360 data). Skips row groups outside the box", long_help = None))]
    pub bbox: Option<[f64; 4]>,
    /// Keep features whose geometry intersects this polygon or multipolygon
    /// mask; touching counts. Accepts a GeoJSON (`.geojson` or `.json`,
    /// lon/lat per RFC 7946) or GeoParquet file.
    /// A GeoParquet mask uses its declared CRS and the same reprojection
    /// rules as input. EPSG:4326 masks are converted to EPSG:3857 for 3857
    /// input and vice versa, vertex by vertex.
    /// The mask's bbox skips row groups like [`bbox`](Self::bbox).
    /// Combines with `bbox` and [`filter`](Self::filter) by AND.
    /// A feature also matches when its copy one world width away (±360°)
    /// intersects the mask, as with `bbox`. In Python, `mask=` also accepts
    /// a shapely geometry (any object with `.wkb`).
    /// WKB/shapely masks have no CRS: use EPSG:3857 for EPSG:3857 input,
    /// otherwise lon/lat EPSG:4326, including for reprojected input.
    /// Default `None` (no mask).
    // TODO(docs): every mask and feature is now projected to Web Mercator, and
    // the mask's edges are straight there, whatever CRS either is stored in.
    #[cfg_attr(feature = "cli", arg(value_parser = super::mask::parse_mask, long, value_name = "PATH", help_heading = "Filtering"))]
    #[cfg_attr(feature = "cli", arg(help = "Keep features whose geometry intersects polygons or multipolygons in a GeoJSON (.geojson/.json, RFC 7946 lon/lat) or GeoParquet file; touching and copies one ±360° wrap away count. Skips row groups by the mask's bbox, combines with --bbox and --filter by AND. A GeoParquet mask uses its declared CRS and the same reprojection rules as input. EPSG:4326 masks are converted to EPSG:3857 for 3857 input and vice versa, vertex by vertex. WKB/shapely masks have no CRS: use EPSG:3857 for EPSG:3857 input, otherwise lon/lat EPSG:4326, including for reprojected input.", long_help = None))]
    pub mask: Option<super::mask::MaskSource>,
    /// Attribute filter (#315): a SQL-WHERE-style predicate over the input's
    /// property columns (`--filter` / `--where`), e.g. `confidence > 0.8`,
    /// `crop_type IN ('soy', 'corn') AND note IS NOT NULL`. Evaluated during
    /// the pass-1 scan with SQL three-valued null semantics (a row is kept
    /// only when the predicate is TRUE), so it composes with
    /// [`bbox`](Self::bbox) and feeds the same downstream pipeline. Input row
    /// groups whose parquet column statistics prove the predicate cannot
    /// match are skipped at the footer level (no data pages read — on remote
    /// input those byte ranges are never fetched); row groups without usable
    /// statistics degrade gracefully to the exact per-row evaluation. See
    /// [`super::filter`] for the grammar. Default `None` (no filtering).
    #[cfg_attr(
        feature = "cli",
        arg(
            long,
            value_name = "EXPR",
            visible_alias = "where",
            help_heading = "Filtering"
        )
    )]
    #[cfg_attr(feature = "cli", arg(help = "Filter property columns with a SQL `WHERE` predicate, such as `class = 'primary'`. Skips row groups that cannot match. Grammar: <https://geoparquet-io.github.io/tylertoo/reference/tuning/#expression-syntax>", long_help = None))]
    pub filter: Option<String>,
    /// Which property columns the output carries (#386): tippecanoe's
    /// `-x` / `-y` / `-X`. Resolved once against the input schema and applied
    /// as a read projection before anything else looks at the schema, so the
    /// excluded columns are never decoded and the overview file only
    /// carries the kept columns. The geometry column is always kept. A
    /// column another knob reads (`sort_key`, `class_ranking`, `entry_zoom`,
    /// `accumulate`, `filter`) must stay included; excluding it is rejected.
    /// Default: keep everything.
    #[serde(flatten)]
    #[cfg_attr(feature = "cli", command(flatten))]
    pub properties: PropertySelection,
    /// Directory for the remote-input disk spill (#219 / #272). A remote
    /// convert stages every fetched column chunk in an anonymous temp file
    /// (growing to ≈1× the touched input bytes) so later passes re-read
    /// from local disk instead of the network. `None` (default) places it
    /// under the process temp dir (`$TMPDIR`); set this to use a roomier
    /// or faster volume instead. The directory must exist (validated up
    /// front). Local inputs never spill, so this has no effect on them.
    #[cfg_attr(
        feature = "cli",
        arg(long, value_name = "PATH", help_heading = "Memory & performance")
    )]
    #[cfg_attr(feature = "cli", arg(help = "Directory for spill files: staged remote input, and on `tiles` the intermediate overview. See <https://geoparquet-io.github.io/tylertoo/reference/tuning/#memory>", long_help = None))]
    pub spill_dir: Option<PathBuf>,
    /// How a remote input is staged to the local disk spill
    /// ([`RemoteStaging`]): all at once before the passes (`full`), in
    /// windows freed as each read moves on (`rolling`), or chosen per run
    /// (`auto`, the default). Output is identical either way. No effect on
    /// local input.
    #[serde(with = "super::config::spelled")]
    #[cfg_attr(feature = "cli", arg(
        long,
        default_value = ConvertOptions::default().remote_staging.as_str(),
        value_parser = super::config::cli::spelled::<RemoteStaging>(&["auto", "full", "rolling"]),
        help_heading = "Memory & performance"
    ))]
    #[cfg_attr(feature = "cli", arg(help = "How remote input is staged to local disk. `full` stages it all first, `rolling` stages it in windows that need less disk, and `auto` picks `rolling` for a sharded coarse job or when `full` would not fit. See <https://geoparquet-io.github.io/tylertoo/reference/tuning/#memory>", long_help = None))]
    pub remote_staging: RemoteStaging,
    /// Write the **convert plan artifact** to this path once pass 1 and the
    /// level assignment are done, then carry on with the conversion.
    ///
    /// The plan holds the complete assignment result — the row-indexed winner
    /// table, the per-level counts, the cluster / coalesce / carrier side
    /// tables, the resolved ranking provenance and the dataset-wide tallies —
    /// plus a fingerprint of the inputs and the thinning-relevant options.
    /// Feeding it back via [`plan`](Self::plan) skips pass 1 and the
    /// assignment entirely.
    ///
    /// The assignment is dataset-global (the density budget water-fills a
    /// super-cell over every candidate of a level; the level walk carries a
    /// running kept count; the entry-zoom ladder dense-ranks the whole
    /// column), so a sharded build MUST consume one plan rather than
    /// recompute the assignment per shard. Mutually exclusive with
    /// [`plan`](Self::plan). Streaming pipeline only. Default `None`.
    #[cfg_attr(
        feature = "cli",
        arg(long, value_name = "PATH", help_heading = "Memory & performance")
    )]
    #[cfg_attr(feature = "cli", arg(help = "Save the convert plan to PATH and continue converting. Reuse it with `--plan`; sharded builds share one plan", long_help = None))]
    pub save_plan: Option<PathBuf>,
    /// Load a previously saved convert plan from this path instead of running
    /// pass 1 and the level assignment.
    ///
    /// The plan's fingerprint must match this run: the tylertoo version, every
    /// thinning-relevant option, and each input part's path, size, local mtime
    /// or remote ETag, and selected row groups. Any mismatch names the offending
    /// field — a stale plan never silently produces a different pyramid. The
    /// *write-side* knobs (profile, row-group sizing, in-flight depth,
    /// compression, spill directory) are deliberately not fingerprinted, so
    /// one plan can be replayed across them. Mutually exclusive with
    /// [`save_plan`](Self::save_plan). Streaming pipeline only. Default
    /// `None`.
    #[cfg_attr(
        feature = "cli",
        arg(long, value_name = "PATH", help_heading = "Memory & performance")
    )]
    #[cfg_attr(feature = "cli", arg(help = "Reuse a convert plan, skipping the first pass and level assignment. Its fingerprint must match this run's version, flags, and inputs", long_help = None))]
    pub plan: Option<PathBuf>,
    /// Convert one shard of a sharded build (#498): read only the row groups
    /// whose bbox reaches this tile range, and re-address the `--plan`
    /// accordingly.
    ///
    /// Set on the **data shards** of a fleet, never on the coarse job (which
    /// reads the whole input and is the run that writes the plan). Requires
    /// [`plan`](Self::plan): the level assignment is dataset-global, so a
    /// shard that recomputed it over its own subset would disagree with its
    /// siblings. `--shard` without `--plan` is a hard error.
    ///
    /// Pruning here is what makes a shard cheaper than the whole build, and
    /// it is safe because a row group is dropped only when its bbox does not
    /// reach the range widened by the read margin, past the export's edge
    /// buffer and, by default, its valve floors' reach. A feature inside such
    /// a group cannot land in a tile this shard owns.
    ///
    /// This is **not** fingerprinted: the shard tiles the same input with the
    /// same thinning options as the plan and only narrows which row groups it
    /// reads, which the fingerprint check accepts as a subset relation rather
    /// than an equality (see `plan_state::SelectionRule`). Default `None`.
    #[serde(with = "super::config::tile_range")]
    #[cfg_attr(feature = "cli", arg(skip = Self::default().shard))]
    pub shard: Option<TileRange>,
    /// [`crate::shard::ShardPlan::cut_digest_hex`] of the shard plan this run
    /// was given, binding the whole fleet to **one cut** (#498).
    ///
    /// Unlike [`shard`](Self::shard) — which is per-job and therefore cannot
    /// be fingerprinted — the *cut* is shared: every job of a fleet is handed
    /// the same `shards.json`, so the digest of its pivot zoom and range
    /// sequence is a fleet-wide constant. Recording it in the convert plan's
    /// fingerprint makes "same convert plan ⇒ same cut" true by
    /// construction: the coarse job stamps it in with `--save-plan`, and a
    /// data shard presenting a differently-cut plan is refused by name
    /// instead of quietly building tiles that overlap or miss its siblings'.
    ///
    /// Set by the CLI from `--shard-plan`, on the coarse job and the data
    /// shards alike. `None` for an unsharded run, which is itself part of the
    /// binding: a plan saved without a shard plan cannot be consumed by a
    /// shard, and vice versa. Default `None`.
    #[serde(skip)]
    #[cfg_attr(feature = "cli", arg(skip = Self::default().shard_plan_digest))]
    pub shard_plan_digest: Option<String>,
    /// The `tiles` facade's cell bands (#332) as `--band` spells them,
    /// set by the facade on the convert of its feature zooms. A saved
    /// plan records them, so a fleet job given other cell bands is
    /// refused like any other option mismatch. Default `None`.
    #[doc(hidden)]
    #[serde(skip)]
    #[cfg_attr(feature = "cli", arg(skip = Self::default().cell_bands))]
    pub cell_bands: Option<String>,
    /// The overview's codec. The `tiles` facade sets
    /// [`TilesOptions::temp_compression`](crate::TilesOptions::temp_compression)
    /// here for its temp intermediate; a kept overview stays ZSTD. Default
    /// [`OverviewCodec::Zstd`](crate::OverviewCodec::Zstd).
    #[serde(skip)]
    #[cfg_attr(feature = "cli", arg(skip = crate::OverviewCodec::Zstd))]
    pub(crate) overview_codec: crate::OverviewCodec,
    /// #768: a data shard reads the tile buffer's margin past its range
    /// ([`crate::shard::SHARD_BUFFER_MARGIN_TILES`]), not the valve floors'
    /// reach ([`crate::shard::SHARD_READ_MARGIN_TILES`]). The `tiles` facade
    /// sets it when its export predicts no floors (`--valve-scope tile`, or
    /// no size cap); a convert run on its own cannot see the export that
    /// follows, so it keeps the wide margin. Default `false`.
    #[serde(skip)]
    #[cfg_attr(feature = "cli", arg(skip = false))]
    pub(crate) shard_buffer_margin_only: bool,
    /// Materialize only the levels at or coarser than this zoom (#541): the
    /// **coarse job**'s half of a sharded build, on the convert side.
    ///
    /// Pass 1, the level assignment and the artifact written by
    /// [`save_plan`](Self::save_plan) all stay **full-range** — the assignment
    /// is dataset-global (the density budget water-fills a super-cell over
    /// every candidate of a level, the level walk carries a running kept
    /// count, tie-breaks hash global row indices), so a coarse job that
    /// assigned only its own zooms would hand its shards a different pyramid.
    /// What this skips is pass-2 *materialization*: the levels finer than the
    /// ceiling are never coalesced, assembled, buffered, spilled, encoded or
    /// written, and the verbatim canonical level — the largest of all, and the
    /// one the pipelined engine re-reads the whole input for — is not built at
    /// all. The coarse job's output holds exactly the levels it exports, which
    /// is exactly what [`ExportOptions::zoom_ceiling`] keeps.
    ///
    /// What it does NOT skip: the ladder cascade's *fine* steps. A coarse
    /// level's geometry is canonical geometry folded through every finer
    /// level's GSD in turn (#218), so those steps are still computed — just
    /// for the far smaller set of rows that reach a coarse level, and without
    /// emitting anything for the levels they pass through.
    ///
    /// Deliberately **not fingerprinted** (absent from the convert plan's
    /// options digest): a capped coarse job and a full run save a
    /// byte-identical plan, which is the invariant every data shard depends
    /// on. Streaming pipeline and a [`LevelPlan::ZoomRange`] plan only (a GSD
    /// ladder has no zoom to compare against), duplicating mode only, and never
    /// together with [`shard`](Self::shard). Default `None` — every planned
    /// level is built.
    ///
    /// **The output is a partial overview** when the ceiling bites: its finest
    /// level is an ordinary simplified level, not the verbatim canonical one,
    /// and every level finer than the ceiling is missing. The footer records
    /// the ceiling (`generalization.zoom_ceiling`), the validator reports the
    /// file as non-conforming, and [`export_pmtiles`] refuses it unless its
    /// own [`ExportOptions::zoom_ceiling`] is at or coarser than the recorded
    /// one — so a kept intermediate can never pass for a complete pyramid.
    /// When no feature survives at or coarser than the ceiling the convert
    /// returns [`ConvertError::NothingAtOrBelowCeiling`] (after any saved plan
    /// has been written), which the CLI turns into an empty coarse archive.
    ///
    /// [`export_pmtiles`]: super::export::export_pmtiles
    ///
    /// [`ExportOptions::zoom_ceiling`]: super::export::ExportOptions::zoom_ceiling
    #[cfg_attr(feature = "cli", arg(skip = Self::default().zoom_ceiling))]
    pub zoom_ceiling: Option<u8>,
}

with_setters!(ConvertOptions {
    with_mode => mode: Mode,
    with_levels => levels: LevelPlan,
    with_auto_max_zoom => auto_max_zoom: bool,
    with_assign => assign: AssignConfig,
    with_entry_zoom => entry_zoom: Option<EntryZoomSpec>,
    with_sort_key => sort_key: Option<String>,
    with_class_ranking => class_ranking: Option<ClassRanking>,
    with_no_auto_rank => no_auto_rank: bool,
    with_simplify => simplify: SimplifyOptions,
    with_representation => representation: Vec<RepresentationBand>,
    with_density => density: DensityBudgetConfig,
    with_gsd_base => gsd_base: f64,
    with_cogp_compat_key => cogp_compat_key: bool,
    with_max_row_group_size => max_row_group_size: usize,
    with_row_group_size_policy => row_group_size_policy: RowGroupSizePolicy,
    with_full_column_stats => full_column_stats: bool,
    with_read_batch_size => read_batch_size: usize,
    with_profile => profile: MemoryProfile,
    with_workers => workers: Option<usize>,
    with_memory_limit => memory_limit: Option<usize>,
    with_in_flight_batches => in_flight_batches: usize,
    with_read_workers => read_workers: usize,
    with_cluster => cluster: bool,
    with_accumulate => accumulate: Vec<AccumulateSpec>,
    with_cluster_categories => cluster_categories: Option<String>,
    with_coalesce_lines => coalesce_lines: bool,
    with_coalesce_snap => coalesce_snap: f64,
    with_coalesce_max_level_rows => coalesce_max_level_rows: Option<usize>,
    with_coalesce_junction_angle => coalesce_junction_angle: f64,
    with_bbox => bbox: Option<[f64; 4]>,
    with_mask => mask: Option<super::mask::MaskSource>,
    with_filter => filter: Option<String>,
    with_properties => properties: PropertySelection,
    with_spill_dir => spill_dir: Option<PathBuf>,
    with_remote_staging => remote_staging: RemoteStaging,
    with_save_plan => save_plan: Option<PathBuf>,
    with_plan => plan: Option<PathBuf>,
    with_shard => shard: Option<TileRange>,
    with_shard_plan_digest => shard_plan_digest: Option<String>,
    with_cell_bands => cell_bands: Option<String>,
    with_zoom_ceiling => zoom_ceiling: Option<u8>,
} internal {
    overview_codec,
    shard_buffer_margin_only,
    max_zoom_unset,
    thinning_base_zoom,
});

/// Default rows per read batch for the streaming pipeline (H3).
pub const DEFAULT_READ_BATCH_SIZE: usize = 8192;

/// Accepted read-batch row bounds, shared by validation and CLI help.
pub const READ_BATCH_SIZE_MIN: usize = 1;
/// Maximum accepted rows in a read batch.
pub const READ_BATCH_SIZE_MAX: usize = 1_048_576;

/// Sentinel value for [`ConvertOptions::in_flight_batches`] requesting automatic sizing.
///
/// The size comes from the machine's available parallelism (see
/// [`resolve_in_flight_batches`]). This is the library default so a convert
/// uses the cores it is given without the caller having to know the box.
pub const IN_FLIGHT_BATCHES_AUTO: usize = 0;

/// Lower clamp for auto-sized in-flight batches. Keeps a few cores fed even
/// on a small box, and matches the historical hard default (#213).
pub const IN_FLIGHT_BATCHES_MIN: usize = 4;

/// Upper clamp for auto-sized in-flight batches.
///
/// Re-measured for #648 (`corpus/SWEEPS.md`, Decision 7): on 16 threads,
/// depths 4 through 64 gave the same wall time and peak RSS on Overture
/// Germany segments and fieldmaps adm4. At the time in-flight depth was
/// read-ahead only, because the consumer took one batch at a time. Since
/// #494 half of it is the consumer's compute window
/// (`pipe::split_in_flight`), so 16 means 8 batches processed at
/// once; the cap stands until Decision 7 is re-swept. The ceiling is also a
/// memory bound for wide machines. Without it a 128-core box would hold 128
/// resident batches (`in_flight × read_batch_size` rows). Power users can
/// still pass a larger explicit value.
pub const IN_FLIGHT_BATCHES_MAX: usize = 16;

/// Resolve a requested in-flight-batches value to a concrete depth.
///
/// [`IN_FLIGHT_BATCHES_AUTO`] (0) auto-sizes from the run's cores
/// (`run_cores`), clamped to
/// `[IN_FLIGHT_BATCHES_MIN, IN_FLIGHT_BATCHES_MAX]`; any explicit positive
/// value is honoured verbatim (uncapped — the caller opted in to the memory
/// cost), except that pass 2 under `bounded` holds at most 4 in flight. Output is byte-identical for every value: in-flight depth only sets
/// read/compute overlap, never level assignment or write order (see the
/// `pipelined_in_flight_matches_reference` equivalence test).
pub fn resolve_in_flight_batches(requested: usize) -> usize {
    if requested == IN_FLIGHT_BATCHES_AUTO {
        resolve_in_flight_batches_with_cores(
            requested,
            run_cores().unwrap_or(IN_FLIGHT_BATCHES_MIN),
        )
    } else {
        requested
    }
}

/// [`resolve_in_flight_batches`], parameterized on the detected core count
/// (#422 test seam): the auto clamp is only observable on a box whose core
/// count lies outside `[IN_FLIGHT_BATCHES_MIN, IN_FLIGHT_BATCHES_MAX]`, so a
/// test that reads the real count cannot pin it. Production always calls it
/// via `resolve_in_flight_batches` with the real count.
pub(super) fn resolve_in_flight_batches_with_cores(requested: usize, cores: usize) -> usize {
    if requested == IN_FLIGHT_BATCHES_AUTO {
        cores.clamp(IN_FLIGHT_BATCHES_MIN, IN_FLIGHT_BATCHES_MAX)
    } else {
        requested
    }
}

/// `bounded`'s worker-pool width on a machine with more cores.
///
/// Measured by sweeping `RAYON_NUM_THREADS` (merged perf/memory-batch build,
/// quiet host, archives byte-identical at every width). At 40 workers wall is
/// flat on all 16 cells against 64, and RSS is 9-21% lower (Moldova auto
/// 3103 -> 2747 MiB, 3.36 -> 3.44 s). Under `bounded` on the #876 build,
/// 64 workers against 40 cost 13-26% more peak memory for 0-4% speed, so
/// `bounded` keeps the cap; `auto` and `speed` take every core, since each
/// extra worker costs them only 15-35 MB.
///
/// shortcut: measured on one 64-core aarch64 host; re-sweep on other core
/// counts and architectures before trusting the knee elsewhere.
pub const WORKER_THREADS_MAX: usize = 40;

/// Workers the global Rayon pool gets under `profile`.
///
/// The `workers` option wins when set (validation refuses `0`), then a
/// positive `RAYON_NUM_THREADS`, else
/// `default_worker_threads` on the cores this process may use
/// (`available_parallelism`, which honours affinity and a cgroup CPU
/// quota). The CLI, the Python module and the core entry points size the
/// pool with it ([`init_worker_pool`]). A count the caller chose also caps
/// the widths sized from the core count (`run_cores`).
pub fn resolve_worker_threads(profile: MemoryProfile, workers: Option<usize>) -> usize {
    chosen_worker_threads(workers).unwrap_or_else(|| {
        default_worker_threads(
            profile,
            std::thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get),
        )
    })
}

/// The worker count the caller chose: `workers`, else a positive
/// `RAYON_NUM_THREADS`.
fn chosen_worker_threads(workers: Option<usize>) -> Option<usize> {
    workers
        .filter(|&n| n > 0)
        .or_else(|| env_worker_threads(std::env::var("RAYON_NUM_THREADS").ok().as_deref()))
}

/// The pool width rule (#876): `auto` and `speed` every core, `bounded` at
/// most [`WORKER_THREADS_MAX`].
pub(super) fn default_worker_threads(profile: MemoryProfile, cores: usize) -> usize {
    match profile {
        MemoryProfile::Bounded => cores.min(WORKER_THREADS_MAX),
        MemoryProfile::Auto | MemoryProfile::Speed => cores,
    }
}

/// [`resolve_worker_threads`] on a given `RAYON_NUM_THREADS` value and core
/// count (test seam).
///
/// A value Rayon would ignore (unset, `0`, not a number)
/// leaves the default.
#[cfg(test)]
pub(super) fn resolve_worker_threads_with(
    env: Option<&str>,
    cores: usize,
    profile: MemoryProfile,
) -> usize {
    env_worker_threads(env).unwrap_or_else(|| default_worker_threads(profile, cores))
}

/// A `RAYON_NUM_THREADS` value Rayon would honour: a positive number.
fn env_worker_threads(env: Option<&str>) -> Option<usize> {
    env.and_then(|v| v.trim().parse::<usize>().ok())
        .filter(|&n| n > 0)
}

/// Build the global Rayon pool at [`resolve_worker_threads`] workers for
/// `profile` and the `workers` option, before any parallel work.
///
/// # Errors
///
/// When the pool was already built (a host process such as Python may own
/// it); callers may ignore it.
pub fn init_worker_pool(
    profile: MemoryProfile,
    workers: Option<usize>,
) -> Result<(), rayon::ThreadPoolBuildError> {
    rayon::ThreadPoolBuilder::new()
        .num_threads(resolve_worker_threads(profile, workers))
        .build_global()?;
    if let Some(chosen) = chosen_worker_threads(workers) {
        let _ = EXPLICIT_WORKERS.set(chosen);
    }
    Ok(())
}

/// The worker count the global pool was built at when the caller chose it
/// (`workers` or `RAYON_NUM_THREADS`, #876); unset under a profile's rule.
#[expect(
    clippy::disallowed_types,
    reason = "#876: the global pool is process-wide, so the width it was built at is too"
)]
static EXPLICIT_WORKERS: std::sync::OnceLock<usize> = std::sync::OnceLock::new();

/// The cores this run may use (#876): the machine's
/// ([`std::thread::available_parallelism`]), capped by a worker count the
/// caller chose. Every width sized from the core count (read workers,
/// in-flight batches, the partition wave, the read's decode plan) reads
/// this, so lowering `workers` lowers them all. A profile's own pool rule
/// (`bounded`'s 40) caps nothing here, so the defaults keep their widths.
/// `None` when the machine's count is unknown, for each caller's fallback.
pub(crate) fn run_cores() -> Option<usize> {
    let cores = std::thread::available_parallelism().ok()?.get();
    Some(run_cores_with(cores, EXPLICIT_WORKERS.get().copied()))
}

/// `run_cores` on a core count and a chosen worker count (test seam).
pub(super) fn run_cores_with(cores: usize, workers: Option<usize>) -> usize {
    workers.map_or(cores, |w| cores.min(w))
}

/// What a run's options set for the whole process (#876), applied by the
/// top-level validations (convert, export, tiles, pyramid; see
/// `config::validate_*`) once every rule of the whole configuration passed,
/// so a rejected call changes nothing and a library caller gets them as the
/// CLI and Python do, before any I/O. Nested checks (`check()`) never apply:
///
/// - `memory_limit`, when set, becomes the memory figure every probe reads
///   ([`super::pipeline::set_memory_limit_option`]); unset leaves the
///   figure as it was, so a run's internal options cannot clear it.
/// - The global pool is built for `profile` and `workers`
///   ([`init_worker_pool`]) by the first call off any Rayon pool; a pool a
///   host or an earlier call built is kept, and a caller already on a
///   pool's worker uses that pool.
///
/// shortcut: the pool is process-wide, so in one process (Python) the first
/// run's profile and `workers` size it for every later run; upgrade to a
/// per-run scoped pool when callers mix them in one process.
pub(super) fn apply_run_resources(
    profile: MemoryProfile,
    workers: Option<usize>,
    memory_limit: Option<usize>,
) {
    super::pipeline::set_memory_limit_option(memory_limit);
    // `build_global` is itself once-only and synchronised: a concurrent
    // second caller waits for the first build, then keeps that pool.
    if rayon::current_thread_index().is_none() {
        let _ = init_worker_pool(profile, workers);
    }
}

/// Sentinel for [`ConvertOptions::read_workers`] requesting automatic sizing
/// (see [`resolve_read_workers`]). The library default.
pub const READ_WORKERS_AUTO: usize = 0;

/// Ceiling on auto-sized reader threads (#494; pass 1 too since #717).
///
/// A reader worker is a decompress+decode thread, not an I/O-wait thread: it
/// competes with the rayon compute pool for cores, and the merge that puts its
/// output back in order is itself single-threaded. Past a handful of
/// concurrent streams an `NVMe` queue is saturated anyway, so more workers buy
/// resident batches rather than throughput.
pub const READ_WORKERS_MAX: usize = 4;

/// Ceiling on export's auto-sized level readers ([`ReadPass::Level`]).
///
/// Twice pass 2's (#870): a feature-once file keeps a level's rows spread
/// over all of it, so a level read decodes many rows for each it keeps, and
/// the encode waits for it. On 64 cores, 4 -> 8 readers took 2.8M whole-file
/// segments from 13.9 to 12.1 s; 16 were no faster and held a fifth more on
/// other lines. The convert passes gained nothing from 8.
const LEVEL_READERS_MAX: usize = 2 * READ_WORKERS_MAX;

/// Hard ceiling on an EXPLICIT `read_workers` value (the auto path has its own,
/// much lower, [`READ_WORKERS_MAX`]).
///
/// Twice the machine's cores, never below [`READ_WORKERS_MAX`]. An explicit
/// value is the caller's call and is honoured up to here; past it the number is
/// not a tuning choice but a typo or an overflowing computation, and every
/// worker is a thread plus its own read-ahead queue.
pub fn read_workers_ceiling() -> usize {
    std::thread::available_parallelism()
        .map_or(READ_WORKERS_MAX, |n| n.get().saturating_mul(2))
        .max(READ_WORKERS_MAX)
}

/// Resolve a requested reader-thread count (both passes, #717) to a concrete one.
///
/// [`READ_WORKERS_AUTO`] (0) takes a QUARTER of the run's cores (`run_cores`), clamped
/// to `[1, READ_WORKERS_MAX]` — a quarter because pass 2's readers run
/// alongside the rayon pool that does the per-batch simplification, and taking
/// a larger share slows the compute it is feeding (12 cores → 3 readers). Any
/// explicit positive value is honoured verbatim **up to
/// [`read_workers_ceiling`]**; the caller opted in to the memory cost, which
/// the engine still bounds against the memory budget. Values above the
/// ceiling are rejected by [`ConvertOptions::validate`].
///
/// Output is byte-identical for every value — see `super::pipeline`'s
/// in-order merge, and the `--read-workers 1` vs `4` byte comparison in
/// `crates/cli/tests/thread_count_determinism.rs`.
pub fn resolve_read_workers(requested: usize) -> usize {
    resolve_pass_read_workers(ReadPass::Build, requested)
}

/// [`resolve_read_workers`] for one pass's read (#723). Pass 1 and pass 2
/// read through the same ordered reader, but their consumers' CPU demand
/// differs, so the auto count is resolved per pass. An explicit value applies
/// to both.
///
/// Pass 2 keeps the quarter rule. Pass 1's consumer (decode and key
/// extraction) is light, so its read is the bottleneck. It takes HALF the
/// cores, at least 2 when there are 2, clamped to `READ_WORKERS_MAX`. Swept
/// with `taskset` (`.788/PROFILE-LOG.md`, z0-8, 2 runs each), pass 1 times:
///
/// | cores | readers | Moldova | NZ parcels |
/// | --- | --- | --- | --- |
/// | 2 | 1 → 2 | 0.66 → 0.63 s | 3.0 → 2.8 s |
/// | 4 | 1 → 2 | 0.66 → 0.36 s | 2.3 → 1.5 s |
/// | 8 | 2 → 4 | 0.36 → 0.23 s | 1.3-1.5 → 1.0-1.2 s |
///
/// Pass 2 was flat or faster at the same counts.
pub(super) fn resolve_pass_read_workers(pass: ReadPass, requested: usize) -> usize {
    resolve_read_workers_with_cores(pass, requested, run_cores().unwrap_or(1))
}

/// [`resolve_pass_read_workers`], parameterized on the detected core count
/// (test seam, as [`resolve_in_flight_batches_with_cores`]).
pub(super) fn resolve_read_workers_with_cores(
    pass: ReadPass,
    requested: usize,
    cores: usize,
) -> usize {
    if requested != READ_WORKERS_AUTO {
        return requested;
    }
    match pass {
        ReadPass::Scan => (cores / 2).max(cores.min(2)).clamp(1, READ_WORKERS_MAX),
        ReadPass::Build => (cores / 4).clamp(1, READ_WORKERS_MAX),
        ReadPass::Level => (cores / 4).clamp(1, LEVEL_READERS_MAX),
    }
}

impl ConvertOptions {
    /// A data shard's read window: its range, and the margin past it in
    /// pivot tiles ([`Self::shard_buffer_margin_only`]).
    pub(crate) fn shard_read(&self) -> Option<crate::shard::ShardRead> {
        self.shard.map(|range| crate::shard::ShardRead {
            range,
            margin_tiles: if self.shard_buffer_margin_only {
                crate::shard::SHARD_BUFFER_MARGIN_TILES
            } else {
                crate::shard::SHARD_READ_MARGIN_TILES
            },
        })
    }

    /// Check every option rule that needs no input file (#779): numeric
    /// ranges, the level plan, mutually exclusive and mode-incompatible
    /// options, the spill and plan paths. Every conversion entry point runs
    /// this first; a front end that does work before converting (the `tiles`
    /// facade, `--max-zoom auto`) calls it up front and fails in milliseconds.
    ///
    /// # Errors
    ///
    /// The first rule broken; every error this returns is
    /// [`ErrorKind::Usage`](crate::error::ErrorKind::Usage).
    /// Validate these options and return the immutable engine configuration.
    #[doc(hidden)]
    pub fn validate(&self) -> Result<super::config::ValidatedConfig<'_, Self>, ConvertError> {
        super::config::validate_convert(self)
    }

    pub(super) fn check_finite_numbers(&self) -> Result<(), ConvertError> {
        for (name, value) in [
            ("gsd-base", self.gsd_base),
            ("point-thinning", self.assign.point_thinning),
            ("line-thinning", self.assign.line_thinning),
            ("polygon-thinning", self.assign.polygon_thinning),
            ("line-visibility", self.assign.line_visibility),
            ("polygon-visibility", self.assign.polygon_visibility),
            ("simplify-factor", self.simplify.factor.unwrap_or_default()),
            ("drop-rate", self.density.drop_rate),
            ("drop-gamma", self.density.gamma),
            ("coalesce-snap", self.coalesce_snap),
            ("coalesce-junction-angle", self.coalesce_junction_angle),
        ] {
            super::config::finite_number(name, value)?;
        }
        Ok(())
    }

    pub(crate) fn check(&self) -> Result<(), ConvertError> {
        super::config::check_run_resources(self.workers, self.memory_limit)?;
        validate_options(self)?;
        self.levels.resolve(self.gsd_base)?;
        Ok(())
    }

    /// Turn off the whole generalization ladder: tile this input **exactly as
    /// given** at every level (#345 / #360).
    ///
    /// The ladder derives coarse levels from the fine input by thinning and
    /// simplifying. That is right for a road network and wrong for a
    /// pre-aggregated grid: an H3 r6 cell is not a simplified r7 cell, it is
    /// their parent, and its count is their sum. Run an aggregate through the
    /// gates and a coarse level shows *some* children and silently omits the
    /// rest, rather than showing what they sum to — a choropleth in which
    /// every cell must be drawn loses most of itself.
    ///
    /// Before this existed the only way there was a four-flag incantation
    /// (`--no-density-drop --polygon-visibility 0 --polygon-thinning 1e-9
    /// --simplify-factor 0`), which covered only polygons and leaned on `1e-9`
    /// because `0` was rejected. This is the same intent, stated once, for
    /// every geometry kind:
    ///
    /// - no cell-winner thinning (points, lines, polygons)
    /// - no visibility gates
    /// - no simplification
    /// - no per-level density budget
    /// - no line coalescing (merging changes feature identity)
    ///
    /// It leaves everything else — mode, level plan, CRS, row-group layout,
    /// clustering if the caller asked for it — untouched, so it composes with
    /// the rest of the configuration. Apply it first and override afterwards
    /// if you want *nearly* verbatim.
    ///
    /// Note that this governs the **convert** side. A per-tile size limit on
    /// the export can still drop features; pass `--max-tile-size 0` (which
    /// `tylertoo tiles --verbatim` does for you) when every feature must
    /// survive.
    #[must_use]
    pub fn verbatim(mut self) -> Self {
        self.assign.point_thinning = 0.0;
        self.assign.line_thinning = 0.0;
        self.assign.polygon_thinning = 0.0;
        self.assign.line_visibility = 0.0;
        self.assign.polygon_visibility = 0.0;
        self.simplify.factor = Some(0.0);
        self.density.enabled = false;
        self.coalesce_lines = false;
        self
    }

    /// [`Self::coalesce_max_level_rows`], or its default for the profile.
    pub(super) fn coalesce_ceiling(&self) -> usize {
        self.coalesce_max_level_rows.unwrap_or(match self.profile {
            MemoryProfile::Bounded => BOUNDED_COALESCE_MAX_LEVEL_ROWS,
            MemoryProfile::Auto | MemoryProfile::Speed => DEFAULT_COALESCE_MAX_LEVEL_ROWS,
        })
    }

    /// The level thinning counts from: [`Self::thinning_base_zoom`]'s, or
    /// the finest. The levels past it keep every feature.
    pub(super) fn thinning_level(&self, level_specs: &[(f64, Option<u8>)]) -> usize {
        self.thinning_base_zoom
            .and_then(|base| level_specs.iter().position(|&(_, z)| z == Some(base)))
            .unwrap_or(level_specs.len().saturating_sub(1))
    }

    /// Set every generalization knob from the caller's explicit values,
    /// with `verbatim` choosing what an unset knob falls back to: off (`0`,
    /// `false`) under verbatim, the normal default otherwise (#445).
    ///
    /// This is the rule `--verbatim` documents — it supplies *defaults*, so
    /// `--verbatim --simplify-factor 0.5` keeps the 0.5 — shared by the CLI
    /// and the Python bindings so the two cannot drift. Applying
    /// [`Self::verbatim`] after the knobs instead would silently discard the
    /// override.
    ///
    /// Call it on otherwise-complete options: the point-thinning default
    /// depends on [`Self::cluster`], and the logged summary on
    /// [`Self::is_verbatim`], which reads [`Self::entry_zoom`]. It touches
    /// only the knobs [`Self::verbatim`] does; `sort_direction`, the density
    /// rates and everything else are left alone.
    ///
    /// # Errors
    ///
    /// [`ConvertError::VerbatimPartitioningUnsupported`] when `verbatim` is
    /// set and [`Self::mode`] is partitioning, whatever the overrides:
    /// conversion itself rejects only the all-off case, so a partially
    /// overridden verbatim run would otherwise put every point and line in
    /// the coarsest level.
    pub fn with_generalization(
        self,
        overrides: &GeneralizationOverrides,
        verbatim: bool,
    ) -> Result<Self, ConvertError> {
        self.with_generalization_preset(overrides, verbatim, None)
    }

    /// [`Self::with_generalization`], with an unset knob falling back to
    /// `preset`'s default instead of the core one (#822). A preset tunes
    /// what verbatim turns off, so the two are refused together.
    pub(crate) fn with_generalization_preset(
        mut self,
        overrides: &GeneralizationOverrides,
        verbatim: bool,
        preset: Option<super::config::Preset>,
    ) -> Result<Self, ConvertError> {
        if verbatim && preset.is_some() {
            return Err(super::config::ConfigError::invalid_spec(
                "--preset",
                "--preset cannot be combined with --verbatim: verbatim turns off the \
                 generalization a preset tunes"
                    .into(),
            )
            .into());
        }
        if verbatim && matches!(self.mode, Mode::Partitioning) {
            return Err(ConvertError::VerbatimPartitioningUnsupported);
        }
        // Q3: coalescing is on by default and silently inert in partitioning
        // mode (core logs it), but an EXPLICIT request is an error the
        // caller should hear about. Formerly a CLI-only check (#779).
        if overrides.coalesce_lines == Some(true) && matches!(self.mode, Mode::Partitioning) {
            return Err(super::config::ConfigError::CoalescePartitioningUnsupported.into());
        }
        let defaults = super::config::Preset::convert(preset, Self::default());
        let tuned = |explicit: Option<f64>, default: f64| {
            explicit.unwrap_or(if verbatim { 0.0 } else { default })
        };
        // With clustering, absorbed points are summarized (point_count), so
        // the sparser grid is the better look.
        let point_default = if self.cluster {
            super::assign::CLUSTER_POINT_THINNING_DEFAULT
        } else {
            defaults.assign.point_thinning
        };
        self.assign.point_thinning = tuned(overrides.point_thinning, point_default);
        self.assign.line_thinning = tuned(overrides.line_thinning, defaults.assign.line_thinning);
        self.assign.polygon_thinning =
            tuned(overrides.polygon_thinning, defaults.assign.polygon_thinning);
        self.assign.line_visibility =
            tuned(overrides.line_visibility, defaults.assign.line_visibility);
        self.assign.polygon_visibility = tuned(
            overrides.polygon_visibility,
            defaults.assign.polygon_visibility,
        );
        self.simplify.factor = overrides.simplify_factor.or(if verbatim {
            Some(0.0)
        } else {
            defaults.simplify.factor
        });
        self.density.enabled = overrides
            .density_drop
            .unwrap_or(!verbatim && defaults.density.enabled);
        self.coalesce_lines = overrides
            .coalesce_lines
            .unwrap_or(!verbatim && defaults.coalesce_lines);

        // Logged because "no features were dropped" is a surprising thing to
        // infer from a quiet run — and the message has to tell the truth about
        // a composed run, where an override means the output is NOT verbatim.
        if verbatim {
            if self.is_verbatim() {
                log::info!(
                    "[convert] verbatim: generalization off (no thinning, no \
                     visibility gates, no simplification, no density budget, no \
                     line coalescing); every level reproduces the input"
                );
            } else {
                log::info!(
                    "[convert] verbatim with overrides: generalization is off \
                     except where you set it explicitly, so some features or \
                     vertices may still be dropped"
                );
            }
        }
        Ok(self)
    }

    /// Whether this configuration generalizes nothing — the predicate form of
    /// [`Self::verbatim`], true for a config that reproduces its input at
    /// every level however it was reached (the flag, or the equivalent knobs
    /// set by hand).
    pub fn is_verbatim(&self) -> bool {
        // An entry-zoom ladder is not a generalization knob, but it does hold
        // features out of coarse levels — so a laddered run does NOT reproduce
        // its input at every level, whatever the knobs say. Reporting it as
        // verbatim would make the CLI's "every level reproduces the input"
        // line a lie on exactly the runs that combine the two (#364).
        self.generalization_is_off() && self.entry_zoom.is_none()
    }

    /// Whether every *generalization* knob is off, ignoring the entry-zoom
    /// ladder.
    ///
    /// This is the half that governs feature and vertex dropping, and it is
    /// what the mode guards test: a ladder gives laddered features a level to
    /// sit at, but unlabelled ones still collapse into the coarsest level
    /// under partitioning, so the guard has to fire either way.
    pub(crate) fn generalization_is_off(&self) -> bool {
        self.assign.point_thinning == 0.0
            && self.assign.line_thinning == 0.0
            && self.assign.polygon_thinning == 0.0
            && self.assign.line_visibility == 0.0
            && self.assign.polygon_visibility == 0.0
            && self.simplify.factor == Some(0.0)
            && !self.density.enabled
            && !self.coalesce_lines
    }
}

/// Explicitly set generalization knobs for
/// [`ConvertOptions::with_generalization`]; `None` means "not set", which
/// falls back to the normal default, or to off under verbatim (#445).
///
/// One field per CLI flag (`--point-thinning`, …, `--no-density-drop`,
/// `--no-coalesce-lines`) and per Python keyword argument.
#[derive(Debug, Clone, Copy, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
#[non_exhaustive]
pub struct GeneralizationOverrides {
    /// Point grid cell size in GSDs.
    pub point_thinning: Option<f64>,
    /// Line grid cell size in GSDs.
    pub line_thinning: Option<f64>,
    /// Polygon grid cell size in GSDs.
    pub polygon_thinning: Option<f64>,
    /// Smallest line bounding-box diagonal kept, in GSDs.
    pub line_visibility: Option<f64>,
    /// Smallest polygon bounding-box diagonal kept, in GSDs.
    pub polygon_visibility: Option<f64>,
    /// Simplification tolerance, in GSDs.
    pub simplify_factor: Option<f64>,
    /// Whether the per-level density budget applies.
    pub density_drop: Option<bool>,
    /// Whether touching same-class lines are joined at coarse levels.
    pub coalesce_lines: Option<bool>,
}

with_setters!(GeneralizationOverrides {
    with_point_thinning => point_thinning: Option<f64>,
    with_line_thinning => line_thinning: Option<f64>,
    with_polygon_thinning => polygon_thinning: Option<f64>,
    with_line_visibility => line_visibility: Option<f64>,
    with_polygon_visibility => polygon_visibility: Option<f64>,
    with_simplify_factor => simplify_factor: Option<f64>,
    with_density_drop => density_drop: Option<bool>,
    with_coalesce_lines => coalesce_lines: Option<bool>,
});

#[cfg(test)]
mod generalization_override_tests {
    use super::*;
    use crate::overview::assign::CLUSTER_POINT_THINNING_DEFAULT;

    fn knobs(o: &ConvertOptions) -> ([f64; 7], bool, bool) {
        (
            [
                o.assign.point_thinning,
                o.assign.line_thinning,
                o.assign.polygon_thinning,
                o.assign.line_visibility,
                o.assign.polygon_visibility,
                o.simplify.factor_for(false),
                o.simplify.factor_for(true),
            ],
            o.density.enabled,
            o.coalesce_lines,
        )
    }

    /// #964: the maintainer's picks for points, lines and polygons.
    #[test]
    fn the_generalization_defaults_are_the_picks_of_964() {
        let o = ConvertOptions::default();
        assert_eq!(
            (
                o.assign.point_thinning,
                o.density.drop_rate,
                o.density.gamma
            ),
            (2.0, 1.75, 1.0)
        );
        assert!(!o.density.kinds.lines && !o.density.kinds.polygons);
        assert_eq!(
            (o.assign.line_thinning, o.assign.line_visibility),
            (0.0, 12.0)
        );
        assert_eq!(
            (
                o.coalesce_snap,
                o.coalesce_junction_angle,
                o.coalesce_ceiling()
            ),
            (0.0, 60.0, 10_000_000)
        );
        assert_eq!(
            (o.assign.polygon_thinning, o.assign.polygon_visibility),
            (0.0, 2.0)
        );
    }

    #[test]
    fn no_overrides_and_no_verbatim_keeps_the_defaults() {
        let o = ConvertOptions::default()
            .with_generalization(&GeneralizationOverrides::default(), false)
            .unwrap();
        assert_eq!(knobs(&o), knobs(&ConvertOptions::default()));
    }

    #[test]
    fn verbatim_alone_matches_the_verbatim_preset() {
        let o = ConvertOptions::default()
            .with_generalization(&GeneralizationOverrides::default(), true)
            .unwrap();
        assert_eq!(knobs(&o), knobs(&ConvertOptions::default().verbatim()));
        assert!(o.is_verbatim());
    }

    #[test]
    fn an_explicit_knob_wins_over_verbatim() {
        let overrides = GeneralizationOverrides {
            polygon_thinning: Some(8.0),
            simplify_factor: Some(0.5),
            density_drop: Some(true),
            coalesce_lines: Some(true),
            ..GeneralizationOverrides::default()
        };
        let o = ConvertOptions::default()
            .with_generalization(&overrides, true)
            .unwrap();
        assert_eq!(o.assign.polygon_thinning, 8.0);
        assert_eq!(o.simplify.factor, Some(0.5));
        assert!(o.density.enabled);
        assert!(o.coalesce_lines);
        assert_eq!(o.assign.line_thinning, 0.0);
        assert!(!o.is_verbatim());
    }

    #[test]
    fn an_explicit_knob_wins_without_verbatim() {
        let overrides = GeneralizationOverrides {
            line_visibility: Some(0.0),
            density_drop: Some(false),
            ..GeneralizationOverrides::default()
        };
        let o = ConvertOptions::default()
            .with_generalization(&overrides, false)
            .unwrap();
        assert_eq!(o.assign.line_visibility, 0.0);
        assert!(!o.density.enabled);
        assert_eq!(
            o.assign.polygon_visibility,
            AssignConfig::default().polygon_visibility
        );
    }

    #[test]
    fn point_thinning_defaults_to_the_cluster_grid_with_cluster() {
        let clustered = ConvertOptions {
            cluster: true,
            ..ConvertOptions::default()
        };
        let o = clustered
            .clone()
            .with_generalization(&GeneralizationOverrides::default(), false)
            .unwrap();
        assert_eq!(o.assign.point_thinning, CLUSTER_POINT_THINNING_DEFAULT);
        let o = clustered
            .with_generalization(&GeneralizationOverrides::default(), true)
            .unwrap();
        assert_eq!(o.assign.point_thinning, 0.0);
    }

    #[test]
    fn sort_direction_and_other_fields_are_untouched() {
        let base = ConvertOptions {
            assign: AssignConfig {
                sort_direction: super::super::assign::SortDirection::Asc,
                ..AssignConfig::default()
            },
            gsd_base: 512.0,
            ..ConvertOptions::default()
        };
        let o = base
            .with_generalization(&GeneralizationOverrides::default(), true)
            .unwrap();
        assert_eq!(
            o.assign.sort_direction,
            super::super::assign::SortDirection::Asc
        );
        assert_eq!(o.gsd_base, 512.0);
    }

    /// Verbatim degenerates under partitioning (every feature lands in the
    /// coarsest level), so the flag is refused there even when an override
    /// leaves some generalization on — the CLI's `--verbatim` rule, now one
    /// rule for every caller.
    #[test]
    fn verbatim_is_refused_in_partitioning_mode_even_with_overrides() {
        let partitioning = ConvertOptions {
            mode: Mode::Partitioning,
            ..ConvertOptions::default()
        };
        for overrides in [
            GeneralizationOverrides::default(),
            GeneralizationOverrides {
                polygon_thinning: Some(8.0),
                ..GeneralizationOverrides::default()
            },
        ] {
            let err = partitioning
                .clone()
                .with_generalization(&overrides, true)
                .expect_err("verbatim + partitioning must be refused");
            assert!(
                matches!(err, ConvertError::VerbatimPartitioningUnsupported),
                "{err:?}"
            );
        }
        // Partitioning without verbatim is fine.
        assert!(partitioning
            .with_generalization(&GeneralizationOverrides::default(), false)
            .is_ok());
    }
}

#[cfg(test)]
impl ConvertOptions {
    /// The defaults before #964, which older tests' fixtures and pinned
    /// digests were worked out for.
    pub(crate) fn pre_964() -> Self {
        let mut o = Self::default();
        o.assign.point_thinning = 4.0;
        o.assign.line_thinning = 1.0;
        o.assign.line_visibility = 2.0;
        o.density.drop_rate = 2.5;
        o.density.gamma = 1.5;
        o.simplify.factor = Some(1.0);
        o.coalesce_snap = 1.0;
        o.coalesce_junction_angle = 0.0;
        o.coalesce_max_level_rows = Some(2_000_000);
        o
    }
}

impl Default for ConvertOptions {
    fn default() -> Self {
        Self {
            mode: Mode::Duplicating,
            levels: LevelPlan::ZoomRange {
                min_zoom: 0,
                max_zoom: 6,
            },
            auto_max_zoom: false,
            max_zoom_unset: false,
            thinning_base_zoom: None,
            assign: AssignConfig::default(),
            entry_zoom: None,
            sort_key: None,
            class_ranking: None,
            no_auto_rank: false,
            simplify: SimplifyOptions::default(),
            representation: Vec::new(),
            density: DensityBudgetConfig::default(),
            gsd_base: GSD_TILE_BASE,
            cogp_compat_key: false,
            max_row_group_size: super::writer::DEFAULT_MAX_ROW_GROUP_SIZE,
            row_group_size_policy: RowGroupSizePolicy::default(),
            full_column_stats: false,
            read_batch_size: DEFAULT_READ_BATCH_SIZE,
            profile: MemoryProfile::Auto,
            workers: None,
            memory_limit: None,
            in_flight_batches: IN_FLIGHT_BATCHES_AUTO,
            read_workers: READ_WORKERS_AUTO,
            cluster: false,
            accumulate: Vec::new(),
            cluster_categories: None,
            coalesce_lines: true,
            coalesce_snap: DEFAULT_SNAP_GSD_FACTOR,
            coalesce_max_level_rows: None,
            coalesce_junction_angle: DEFAULT_JUNCTION_ANGLE_DEG,
            bbox: None,
            mask: None,
            filter: None,
            properties: PropertySelection::default(),
            spill_dir: None,
            remote_staging: RemoteStaging::Auto,
            save_plan: None,
            plan: None,
            shard: None,
            shard_plan_digest: None,
            cell_bands: None,
            overview_codec: crate::OverviewCodec::Zstd,
            shard_buffer_margin_only: false,
            zoom_ceiling: None,
        }
    }
}

/// Per-level statistics in a [`ConvertReport`].
#[derive(Debug, Clone, PartialEq, Serialize)]
#[non_exhaustive]
pub struct LevelReport {
    /// Level index in the output file (0 = coarsest).
    pub level: usize,
    /// Ground sample distance in meters for this level.
    pub gsd: f64,
    /// Web Mercator zoom, if the level plan supplied one.
    pub zoom: Option<u8>,
    /// Number of features (rows) written at this level.
    pub feature_count: usize,
    /// Total geometry vertex (coordinate) count across the level's features.
    pub vertex_count: usize,
    /// Uncompressed size of the level's row groups (bytes).
    pub uncompressed_bytes: i64,
    /// Compressed on-disk size of the level's row groups (bytes).
    pub compressed_bytes: i64,
}

/// A planned level omitted from the output because it contained no rows
/// (#211 auto-clamp; spec §7.3 requires empty levels to be omitted and the
/// remaining levels renumbered).
///
/// The most common shape is a coarse prefix: e.g. country-scale buildings
/// where every feature is culled by the visibility gates at world zooms, so
/// the written pyramid starts at the first zoom with visible features.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[non_exhaustive]
pub struct SkippedLevelReport {
    /// Index of the level in the *planned* (requested) level range
    /// (0 = requested coarsest). NOT an index into the written file.
    pub planned_level: usize,
    /// Planned ground sample distance in meters.
    pub gsd: f64,
    /// Planned Web Mercator zoom, if the level plan supplied one.
    pub zoom: Option<u8>,
}

/// One WARN for the planned levels omitted because no feature is visible at
/// their scale (#211 auto-clamp). No-op when nothing was skipped.
pub(super) fn warn_plan_skipped_levels(
    skipped: &[SkippedLevelReport],
    input_features: usize,
    (first_written_gsd, first_written_zoom): (f64, Option<u8>),
    diagnostics: &crate::diagnostics::Diagnostics,
) {
    diagnostics.once(crate::diagnostics::Diagnostic::EmptyLevels {
        count: skipped.len(),
        levels: skipped.iter().map(|s| s.planned_level).collect(),
        gsd_max: skipped.iter().map(|s| s.gsd).fold(f64::MIN, f64::max),
        gsd_min: skipped.iter().map(|s| s.gsd).fold(f64::MAX, f64::min),
        input_features,
        first_written_gsd,
        first_written_zoom,
    });
}

/// Fold one [`OverviewWriter::write_level`] outcome into the driver
/// bookkeeping shared by both pipelines (#211): a written level appends a
/// [`LevelReport`] renumbered to the written count; an empty level (every
/// candidate collapsed during simplification) warns and records `planned` in
/// the skipped list instead.
///
/// A data shard does not warn about a level below its pivot (`floor`): it
/// exports none, and its share of one is routinely empty.
pub(super) fn record_level_outcome(
    outcome: LevelWriteOutcome,
    (planned, floor): (SkippedLevelReport, Option<u8>),
    counts: (usize, usize, usize),
    level_reports: &mut Vec<LevelReport>,
    skipped: &mut Vec<SkippedLevelReport>,
    diagnostics: &crate::diagnostics::Diagnostics,
) {
    let (candidates, rows, vertices) = counts;
    let owned = planned.zoom.zip(floor).is_none_or(|(z, f)| z >= f);
    match outcome {
        LevelWriteOutcome::SkippedEmpty if !owned => skipped.push(planned),
        LevelWriteOutcome::SkippedEmpty => {
            diagnostics.warn(format!(
                "level planned at GSD {:.2} m{} became empty after simplification \
                 (all {} candidate feature(s) collapsed); omitted from the output pyramid. \
                 {}",
                planned.gsd,
                planned
                    .zoom
                    .map_or_else(String::new, |z| format!(" (zoom {z})")),
                candidates,
                crate::diagnostics::EMPTY_LEVEL_ADVICE,
            ));
            skipped.push(planned);
        }
        LevelWriteOutcome::Written => level_reports.push(LevelReport {
            level: level_reports.len(),
            gsd: planned.gsd,
            zoom: planned.zoom,
            feature_count: rows,
            vertex_count: vertices,
            uncompressed_bytes: 0,
            compressed_bytes: 0,
        }),
    }
}

/// One planned level of a plan-only run (#560): what the level assignment
/// decided, before pass 2 has had a chance to collapse anything.
///
/// The counts are WINNER counts — the rows pass 2 would feed to the level —
/// not written rows, because a plan-only run never runs pass 2. A level whose
/// geometry all collapses at write time still appears here; it is the
/// assignment's view, which is exactly what a shard consuming the plan will
/// act on.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[non_exhaustive]
pub struct PlanLevelReport {
    /// Index in the PLANNED (requested) level range, 0 = coarsest. Planned
    /// levels with no winners are omitted (#211 auto-clamp) and listed in
    /// [`PlanReport::skipped_empty_levels`], so this can skip values.
    pub planned_level: usize,
    /// Ground sample distance in meters.
    pub gsd: f64,
    /// Web Mercator zoom, if the level plan supplied one.
    pub zoom: Option<u8>,
    /// Features the assignment placed at this level (cumulative across
    /// coarser levels in duplicating mode, matching the level's membership).
    pub feature_count: usize,
}

/// Result of a plan-only run ([`write_convert_plan`], `tiles --plan-only`,
/// #560): what the saved plan says, for an operator to sanity-check before
/// committing a fleet's shard hours to it.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[non_exhaustive]
pub struct PlanReport {
    /// Where the plan was written ([`ConvertOptions::save_plan`]).
    pub path: PathBuf,
    /// Size of the written plan artifact in bytes.
    pub plan_bytes: u64,
    /// Total input rows streamed, INCLUDING rows skipped for an unusable
    /// geometry — the domain of every row-indexed table in the plan.
    pub input_rows: usize,
    /// Features that survived the scan (a usable geometry, and inside
    /// `--bbox` / `--filter` when given).
    pub input_features: usize,
    /// Point features across the scan.
    pub points: usize,
    /// Line features across the scan.
    pub lines: usize,
    /// Polygon features across the scan.
    pub polygons: usize,
    /// The levels the assignment populated, coarse → fine.
    pub levels: Vec<PlanLevelReport>,
    /// Planned levels with no winners at all, omitted from the pyramid (#211
    /// auto-clamp). The most common shape is a coarse prefix.
    pub skipped_empty_levels: Vec<SkippedLevelReport>,
    /// How the cell-winner ranking was resolved (§3.5): explicit sort key,
    /// class ranking, an auto-detected well-known schema, or the size
    /// fallback. The one assignment input an operator most often gets by
    /// accident.
    pub ranking: RankingProvenance,
    /// The entry-zoom ladder spec the run was given (`--magnitude-ladder` and
    /// friends), rendered — the same canonical `Debug` form the plan's own
    /// options fingerprint records. `None` when no ladder was asked for.
    ///
    /// The ladder's *derived* rungs are baked into the plan's `min_levels`
    /// rather than stored verbatim (see the `plan_state` module docs), so this
    /// is the request, not the resolved rungs.
    pub entry_zoom: Option<String>,
    /// Row groups in the input, and how many were read (`--bbox` / `--filter`
    /// pruning).
    pub row_groups_total: usize,
    /// Input row groups actually read.
    pub row_groups_read: usize,
    /// Wall seconds of the pass-1 scan alone.
    pub pass1_secs: f64,
    /// Wall seconds of the level assignment.
    pub assign_secs: f64,
    /// Wall seconds of the whole plan-only run.
    pub duration_secs: f64,
    /// Remote-input fetch counters (#210), `None` for local inputs.
    pub remote_fetch: Option<crate::input::FetchStats>,
}

/// Result of a conversion, `Serialize` for JSON output (benchmark tasks).
#[derive(Debug, Clone, PartialEq, Serialize)]
#[non_exhaustive]
pub struct ConvertReport {
    /// Input rows read before filtering unusable geometries.
    pub input_rows: usize,
    /// Exact source losses, disjoint from any source emitted at that zoom.
    pub source_losses: crate::diagnostics::SourceLosses,
    /// Half-open original input row ranges read by this run. Footer-pruned
    /// groups are outside the accounting domain; exact gates record losses.
    pub source_row_ranges: Vec<(u64, u64)>,
    /// Aggregated diagnostics for this conversion only.
    pub diagnostics: Vec<crate::diagnostics::Diagnostic>,
    /// Level materialization mode used.
    pub mode: Mode,
    /// Per-level statistics, coarse→fine. `level` here is the index in the
    /// WRITTEN file, which is shifted down from the planned range when empty
    /// levels were skipped (see
    /// [`skipped_empty_levels`](Self::skipped_empty_levels)).
    pub levels: Vec<LevelReport>,
    /// Planned levels omitted because they contained no rows (#211
    /// auto-clamp), ordered by planned level. Empty when every planned level
    /// was written. The effective level range of the output is exactly
    /// [`levels`](Self::levels).
    pub skipped_empty_levels: Vec<SkippedLevelReport>,
    /// Number of source features read from the input.
    pub input_features: usize,
    /// Total rows written across all levels.
    pub total_rows: usize,
    /// Total vertices written across all levels.
    pub total_vertices: usize,
    /// Total compressed output size (bytes) across all levels.
    pub total_compressed_bytes: i64,
    /// Total row groups in the input file.
    pub row_groups_total: usize,
    /// Input row groups actually read. Less than
    /// [`row_groups_total`](Self::row_groups_total) only when
    /// [`ConvertOptions::bbox`] pruned row groups via the input's bbox
    /// covering statistics (#102).
    pub row_groups_read: usize,
    /// Features whose bbox spans more than 180° of longitude — almost
    /// certainly antimeridian-crossing geometry stored verbatim. Warned
    /// about (one aggregate `log::warn!`), never mutated; see
    /// `context/ANTIMERIDIAN.md` (issue #188).
    pub antimeridian_suspect_features: usize,
    /// Features whose bounding box falls outside the coordinate range the
    /// tiler can draw — beyond ±90° latitude or ±540° longitude for
    /// EPSG:4326, and the same multiples of the Web Mercator world extent for
    /// EPSG:3857. Longitude past ±180° but within one wrap is not counted:
    /// the export draws it at its wrapped position, as tippecanoe does
    /// (#342). The near-certain cause (when the values are large) is
    /// projected coordinates stored under CRS84 metadata; such features
    /// cannot be tiled and vanish at export. Warned about (one
    /// aggregate `log::warn!`); see
    /// [`unprojectable_features`](Self::unprojectable_features) for the
    /// companion loss and the shared failure gate (#429).
    // TODO(docs): for EPSG:3857 the y limit is latitude 89.9, not a multiple.
    pub out_of_range_features: usize,
    /// Features with valid lon/lat that nonetheless lie outside the Web
    /// Mercator tiling domain (`|lat| > 85.05°`) — an Arctic or Antarctic
    /// extract is legal CRS84 and still tiles to nothing, because the tiler
    /// clamps latitude and the tile-local clipping then discards the
    /// geometry. Disjoint from
    /// [`out_of_range_features`](Self::out_of_range_features). When the two
    /// together account for ≥99% of the input the conversion fails with
    /// [`ConvertError::AllFeaturesOutOfRange`] rather than writing an empty
    /// archive (#429).
    pub unprojectable_features: usize,
    /// The first few [`out_of_range_features`](Self::out_of_range_features)'
    /// rows and offending coordinates (#553), or empty when nothing was out
    /// of range, or when the run replayed a `--plan` artifact (whose saved
    /// totals do not carry exemplars).
    pub out_of_range_exemplars: Vec<OutOfRangeExemplar>,
    /// Features whose bbox reaches past ±180° longitude (past the Web
    /// Mercator world edge in x, for EPSG:3857) but stays within one wrap
    /// (#644). The export draws them at their wrapped position (#342), so
    /// they are not lost: a 0..360 dataset or a dateline cell counts here.
    /// Reported because a file in a projected CRS but labeled lon/lat, with
    /// `|x| ≤ 540`, would otherwise tile silently at the wrong place. One
    /// aggregate `log::info!` names the first few rows. Informational only:
    /// it never joins the #429 all-lost failure gate.
    pub wrapped_features: usize,
    /// Whether the input declared no CRS at all (no `geo` metadata, or an
    /// explicit `crs: null`) and the reader *assumed* WGS84 lon/lat (#451).
    /// `false` whenever the CRS was declared — including by the GeoParquet
    /// spec's "omitted `crs` means OGC:CRS84" rule. When `true`, a
    /// `log::warn!` naming the input was also emitted; this field keeps the
    /// assumption visible after the log has scrolled by.
    pub crs_assumed_wgs84: bool,
    /// The input's GeoParquet version verdict across all its parts (#708);
    /// see [`crate::resolved_schema::GeoVersion`] for the serialized shape.
    /// Anything but `known` also logged a warning.
    pub geo_version: crate::resolved_schema::GeoVersion,
    /// Wall-clock conversion duration in seconds.
    pub duration_secs: f64,
    /// Remote-input fetch counters (#210): range requests issued and bytes
    /// downloaded, against the total object size. `None` for local inputs.
    /// With [`ConvertOptions::bbox`], `bytes_fetched / object_size` is the
    /// fraction of the remote file actually moved.
    pub remote_fetch: Option<crate::input::FetchStats>,
    /// The row-group cap actually used, when the #507 preflight had to raise
    /// [`ConvertOptions::max_row_group_size`] to keep the projected row-group
    /// count under parquet's per-file ceiling. `None` when the requested cap
    /// was used verbatim (the common case).
    ///
    /// Recorded because the raise is otherwise invisible after the run: it
    /// changes the output file's row-group layout — and its peak write
    /// memory, which scales with the cap — while `--row-group-size` still
    /// reads as whatever the caller asked for.
    pub effective_max_row_group_size: Option<usize>,
}

impl ConvertReport {
    pub(crate) fn with_diagnostics(
        mut self,
        sink: &crate::diagnostics::Diagnostics,
    ) -> Result<Self, ConvertError> {
        use crate::diagnostics::Diagnostic;
        if let Some(cap) = self.effective_max_row_group_size {
            sink.once(Diagnostic::RowGroupAutoscaled { count: 1, cap });
        }
        self.diagnostics = sink.snapshot();
        self.source_losses = sink.source_losses()?;
        self.source_row_ranges = sink.source_row_ranges();
        self.antimeridian_suspect_features =
            sink.count(&Diagnostic::AntimeridianSuspect { count: 0 });
        self.out_of_range_features = sink.count(&Diagnostic::OutOfRange {
            context: None,
            count: 0,
            exemplars: Vec::new(),
        });
        self.unprojectable_features = sink.count(&Diagnostic::Unprojectable {
            context: None,
            count: 0,
        });
        self.wrapped_features = sink.count(&Diagnostic::Wrapped {
            exemplars: Vec::new(),
            context: None,
            count: 0,
        });
        Ok(self)
    }
}

/// Errors from [`convert_to_overviews`].
///
/// `#[non_exhaustive]`: new failure modes (like the #543 memory preflight)
/// are added without a breaking change; match with a wildcard arm.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum ConvertError {
    /// Source accounting spill or report exceeded its budget.
    #[error(transparent)]
    Accounting(#[from] crate::diagnostics::AccountingError),
    /// I/O error.
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    /// Opening the input failed (bad URL scheme, remote store error, ...).
    #[error("input error: {0}")]
    Input(#[from] crate::input::InputError),
    /// The property selection (#386) does not fit the input schema.
    #[error("property selection: {0}")]
    Properties(#[from] PropertySelectionError),
    /// Underlying parquet error (reading the input).
    #[error("parquet error: {}", crate::input::parquet_error_detail(.0))]
    // #437: hidden, so the third-party payload type is not stable API.
    #[doc(hidden)]
    Parquet(#[source] tylertoo_io::ParquetError),
    /// Arrow error (concat / take / batch build).
    #[error("arrow error: {0}")]
    // #437: hidden, so the third-party payload type is not stable API.
    #[doc(hidden)]
    Arrow(#[source] arrow_schema::ArrowError),
    /// A core-library error (geometry decode, CRS extraction).
    #[error("{0}")]
    Core(#[from] crate::Error),
    /// The overview writer failed.
    #[error("writer error: {0}")]
    Writer(#[from] WriterError),
    /// The input CRS is neither EPSG:4326 nor EPSG:3857, and names no EPSG
    /// code to reproject it from (#670).
    #[error(
        "unsupported CRS {crs:?} in {input}: tylertoo reprojects a CRS only from its EPSG code; \
         reproject the input to EPSG:4326 with gpio first"
    )]
    #[non_exhaustive]
    UnsupportedCrs {
        /// The rejected CRS identifier.
        crs: String,
        /// Display name of the input (#452).
        input: String,
    },
    /// All but a sliver (≥99%, `ALL_LOST_PERCENT`) of the input cannot be
    /// tiled (#429): the coordinates fall outside the declared CRS's range,
    /// or they are valid lon/lat outside the Web Mercator tiling domain.
    /// Either way the conversion used to "succeed" into an empty tile
    /// archive. The threshold is a share rather than 100% so a wrong-CRS file
    /// carrying a handful of `POINT(0 0)` placeholder rows still fails.
    #[error("{}", all_lost_message(.crs, .out_of_range, .unprojectable, .total, .max_abs))]
    #[non_exhaustive]
    AllFeaturesOutOfRange {
        /// The CRS the input's metadata declares.
        crs: Crs,
        /// Features outside that CRS's coordinate range.
        out_of_range: usize,
        /// Features valid for the CRS but outside the Web Mercator tiling
        /// domain (`|lat| > 85.05°`).
        unprojectable: usize,
        /// Total features scanned.
        total: usize,
        /// Largest `|coordinate|` among the out-of-range features; gates the
        /// projected-CRS diagnosis in the message.
        max_abs: f64,
    },
    /// The output cannot be written (#452: checked before any input is read).
    #[error(transparent)]
    Output(#[from] crate::atomic_output::OutputNotWritable),
    /// The input has no geometry column: neither the GeoParquet `geo`
    /// metadata's `primary_column` nor a recognized geometry column name.
    #[error("{input} has no geometry column")]
    #[non_exhaustive]
    NoGeometryColumn {
        /// Display name of the input (path, URL, or partition set).
        input: String,
    },
    /// The `--sort-key` column is not present in the input schema.
    #[error("sort-key column {name:?} not found in input schema")]
    #[non_exhaustive]
    SortKeyColumnMissing {
        /// The requested column name.
        name: String,
    },
    /// Both a numeric sort key and a categorical class ranking were supplied.
    #[error("--sort-key and --class-rank are mutually exclusive; supply at most one")]
    RankingConflict,
    /// The `--class-rank` column is not present in the input schema.
    #[error("class-rank column {name:?} not found in input schema")]
    #[non_exhaustive]
    ClassRankColumnMissing {
        /// The requested column name.
        name: String,
    },
    /// The `--class-rank` column is not a string (Utf8/LargeUtf8) column.
    #[error("class-rank column {name:?} is {data_type} but must be a string column")]
    #[non_exhaustive]
    ClassRankColumnNotString {
        /// The requested column name.
        name: String,
        /// The actual Arrow data type found.
        data_type: String,
    },
    /// The level plan is invalid (empty / non-monotonic / bad zoom range).
    #[error("invalid level specification: {0}")]
    InvalidLevels(String),
    /// A requested (or GSD-implied) zoom is above [`crate::tile::MAX_ZOOM`].
    ///
    /// Rejected at options validation, before any input is opened: past the
    /// ceiling the tile grid overflows 32-bit tile coordinates and the PMTiles
    /// Hilbert tile-id arithmetic, and the conversion would otherwise run for
    /// hours to produce a corrupt archive (#371).
    #[error(
        "{asked} is above the maximum supported zoom {ceiling}: beyond z{ceiling} the \
         tile grid overflows 32-bit tile coordinates and the PMTiles Hilbert tile-id \
         arithmetic"
    )]
    #[non_exhaustive]
    ZoomAboveCeiling {
        /// The knob that asked for it, already naming the zoom: `--max-zoom 33`,
        /// or `--gsd 5e-6 (…), which implies z33`. The zoom is not repeated by
        /// the message — for an explicit zoom that read `--max-zoom 33 … z33`.
        asked: String,
        /// The requested or GSD-implied zoom.
        zoom: i64,
        /// [`crate::tile::MAX_ZOOM`].
        ceiling: u8,
    },
    /// An option, or a combination of options, the convert refuses; the
    /// payload says which.
    #[error("invalid option: {0}")]
    InvalidConfig(InvalidOption),
    /// An option rule shared with the other frontends' options (#779),
    /// refused before any input is read.
    #[error(transparent)]
    Config(#[from] super::config::ConfigError),
    /// The attribute filter (#315) failed to parse or bind against the input
    /// schema (unknown column, type mismatch, unsupported column type).
    #[error(transparent)]
    Filter(#[from] super::filter::FilterError),
    /// `--cluster` was requested in partitioning mode. A partitioning row is
    /// read at MANY display zooms (prefix reads, §2.3) but exists at exactly
    /// one level, so a single stored `point_count` cannot reflect "that
    /// level's grid" for every zoom it is displayed at — and absorbed
    /// features reappear as their own rows at finer levels while remaining
    /// counted in coarser winners, double-counting every prefix sum.
    #[error(
        "--cluster requires duplicating mode: a partitioning-mode feature has one \
         row read across many zoom prefixes, so a per-level point_count cannot be \
         represented without double counting"
    )]
    ClusterPartitioningUnsupported,
    /// Verbatim tiling was requested in partitioning mode, where it degenerates.
    ///
    /// Partitioning places each feature at exactly its `min_level` (§2.3), and
    /// `min_level` is the coarsest level whose thinning grid the feature wins.
    /// With thinning off every feature wins at level 0, so the entire dataset
    /// lands in the coarsest level and every finer level is emitted empty —
    /// the opposite of "every level reproduces the input". Duplicating mode is
    /// what makes verbatim meaningful, because it writes each feature at every
    /// level it is visible at.
    #[error(
        "verbatim requires duplicating mode: partitioning places each feature at \
         exactly one level, so with thinning off every feature lands in the coarsest \
         level and every finer level is empty"
    )]
    VerbatimPartitioningUnsupported,
    /// `--accumulate-attribute` was supplied without `--cluster`.
    #[error("--accumulate-attribute requires --cluster")]
    AccumulateWithoutCluster,
    /// `--cluster-categories` was supplied without `--cluster`.
    #[error("--cluster-categories requires --cluster")]
    ClusterCategoriesWithoutCluster,
    /// The `--cluster-categories` column cannot be counted.
    #[error("--cluster-categories column {name:?} {problem}")]
    #[non_exhaustive]
    ClusterCategoriesColumn {
        /// The requested column name.
        name: String,
        /// What is wrong with it.
        problem: String,
    },
    /// An `--accumulate-attribute` column is not present in the input schema.
    #[error("accumulate-attribute column {name:?} not found in input schema")]
    #[non_exhaustive]
    AccumulateColumnMissing {
        /// The requested column name.
        name: String,
    },
    /// An `--accumulate-attribute` column is not numeric.
    #[error(
        "accumulate-attribute column {name:?} is {data_type} but must be numeric \
         (int/uint/float)"
    )]
    #[non_exhaustive]
    AccumulateColumnNotNumeric {
        /// The requested column name.
        name: String,
        /// The actual Arrow data type found.
        data_type: String,
    },
    /// The input already contains a `point_count` column (clustering enabled).
    #[error(
        "input already contains a '{POINT_COUNT_COLUMN}' column; rename it before \
         converting with --cluster"
    )]
    PointCountColumnPresent,
    /// The input already contains a `coalesced_count` column (coalescing
    /// enabled).
    #[error(
        "input already contains a '{COALESCED_COUNT_COLUMN}' column; rename it \
         before converting with --coalesce-lines"
    )]
    CoalescedCountColumnPresent,
    /// The input has no features, or every feature was dropped from every level.
    #[error("no output rows produced (empty input or all features dropped)")]
    NoData,
    /// `--max-zoom auto` (#444) with a `--min-zoom` above the auto ceiling
    /// ([`super::auto_zoom::AUTO_MAX_ZOOM_CEILING`]): no zoom satisfies both.
    #[error(
        "--max-zoom auto cannot honor --min-zoom {min_zoom}: auto never picks a zoom \
         above z{ceiling}. Lower --min-zoom, or pass an explicit --max-zoom"
    )]
    #[non_exhaustive]
    AutoZoomMinAboveCeiling {
        /// The requested minimum zoom.
        min_zoom: u8,
        /// The auto ceiling it exceeds.
        ceiling: u8,
    },
    /// `--max-zoom auto` (#444) found nothing to measure: fewer than two
    /// distinct feature locations and no feature with a measurable extent.
    /// tippecanoe's `-zg` refuses the same way ("Can't guess maxzoom (-zg)
    /// without at least two distinct feature locations").
    #[error(
        "can't guess --max-zoom auto: the {sampled} sampled features (of {rows} rows read) \
         have fewer than two distinct locations and no measurable extent. Pass an \
         explicit --max-zoom"
    )]
    #[non_exhaustive]
    AutoZoomNoSignal {
        /// Input rows the estimate read (after `--bbox`/`--filter` row-group
        /// pruning).
        rows: u64,
        /// Features that survived sampling and the per-feature filters.
        sampled: usize,
    },
    /// A [`ConvertOptions::zoom_ceiling`] left nothing to write (#541 review):
    /// the dataset has features, but none survive at any level at or coarser
    /// than the ceiling — every such level was auto-clamped away (#211) or
    /// emptied at write time. Distinct from [`Self::NoData`] because it is a
    /// legal outcome for the coarse job of a sharded build (small-feature data
    /// that first appears finer than the pivot), which the CLI turns into a
    /// valid empty archive exactly as it does for an empty data shard. Any
    /// `--save-plan` artifact has already been written when this is returned.
    #[error(
        "no output rows at or coarser than the zoom ceiling z{ceiling}: every feature first \
         appears at a finer zoom"
    )]
    #[non_exhaustive]
    NothingAtOrBelowCeiling {
        /// The ceiling that was applied.
        ceiling: u8,
    },
    /// The strict cluster accounting / sum invariant (spec §12.1) was
    /// violated while building the per-level cluster tables: a level's
    /// `point_count` values would not partition the source point set (or a
    /// clustered level thinned its points to zero with source points left
    /// to absorb). This is a producer bug guard — a conforming conversion
    /// can never trip it.
    #[error("cluster invariant violated (spec §12.1): {0}")]
    ClusterInvariant(String),
    /// Even after auto-scaling `--row-group-size` up, the projected output
    /// row-group count cannot be brought under the safety ceiling (#507).
    /// This only happens when the PLANNED level count itself exceeds the
    /// ceiling — no cap raise helps there, since every level holding rows
    /// always contributes at least one row group. In practice unreachable
    /// (levels are bounded by [`crate::tile::MAX_ZOOM`], far below the
    /// ceiling), but surfaced as an actionable error rather than silently
    /// producing a file the parquet writer will reject.
    #[error(
        "cannot fit {levels} planned overview level(s) under the {ceiling}-row-group \
         preflight safety ceiling (parquet's hard limit is 32,768 row groups per file) \
         even after auto-scaling --row-group-size; reduce the number of overview levels"
    )]
    #[non_exhaustive]
    RowGroupCeilingUnreachable {
        /// Levels the preflight expects to hold rows. Counted from pass 1's
        /// pre-simplification winner hints, so a level that ends up empty
        /// after simplification is still counted here — an upper bound, not
        /// the written level count.
        levels: usize,
        /// The safety ceiling checked against.
        ceiling: usize,
    },
    /// The level assignment's row state exceeds a hard cgroup limit.
    #[error("{}", pass1_memory_floor_message(Pass1Price::of(*streamed, *bytes_per_row), *rows, *estimated_bytes, *limit_bytes, *coalesce_max_level_rows))]
    #[non_exhaustive]
    Pass1MemoryExceeded {
        /// Exact footer row count.
        rows: u64,
        /// `rows × bytes_per_row`.
        estimated_bytes: u64,
        /// The per-row price of the level assignment path that would run.
        bytes_per_row: u64,
        /// Whether that path is the streamed one, not the feature table.
        streamed: bool,
        /// Probed hard cgroup limit.
        limit_bytes: u64,
        /// This run's line-coalescing ceiling, when enabled.
        coalesce_max_level_rows: Option<usize>,
    },
    /// A phase's required resident state exceeds the available memory.
    /// Scan failures name the same escape hatch as the footer preflight.
    #[error("{phase} needs {needed} bytes but only {available} bytes are available; use a bigger machine or reduce the input with --bbox/--filter.{}", skip_preflight_hint(phase))]
    #[non_exhaustive]
    BudgetExceeded {
        /// Pipeline stage that cannot fit.
        phase: &'static str,
        /// Estimated required bytes.
        needed: u64,
        /// Available bytes at conversion start.
        available: u64,
    },
}

/// Why [`ConvertError::InvalidConfig`] refused the options.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum InvalidOption {
    /// A numeric knob is NaN or infinite.
    #[error("{option} = {value} must be a finite value")]
    #[non_exhaustive]
    NotFinite {
        /// The knob.
        option: &'static str,
        /// Its value.
        value: f64,
    },
    /// A knob that must be positive is not.
    #[error("{option} = {value} must be a finite value > 0")]
    #[non_exhaustive]
    NotPositive {
        /// The knob.
        option: &'static str,
        /// Its value.
        value: f64,
    },
    /// A knob that must not be negative is.
    #[error("{option} = {value} must be a finite value >= 0")]
    #[non_exhaustive]
    Negative {
        /// The knob.
        option: &'static str,
        /// Its value.
        value: f64,
    },
    /// `read_batch_size` is outside `1..=1048576`.
    #[error("read-batch-size must be in {READ_BATCH_SIZE_MIN}..={READ_BATCH_SIZE_MAX} (a batch is fully resident)")]
    ReadBatchSize,
    /// `read_workers` is past twice this machine's cores.
    #[error("read-workers must be auto or 1..={ceiling} (2× this machine's cores)")]
    #[non_exhaustive]
    ReadWorkers {
        /// The largest accepted value.
        ceiling: usize,
    },
    /// The density budget's gamma is below 1.
    #[error(
        "--drop-gamma must be at least 1 (got {gamma}). Use 1 for a proportional cut, or \
         --no-density-drop to turn the density budget off."
    )]
    #[non_exhaustive]
    DropGamma {
        /// The refused gamma.
        gamma: f64,
    },
    /// A zoom ceiling together with a data shard range.
    #[error(
        "a convert-side zoom ceiling cannot be combined with a data shard range: \
         the shard owns the zooms at and past the pivot, the ceiling keeps only \
         those coarser than it"
    )]
    CeilingWithShardRange,
    /// A zoom ceiling in partitioning mode.
    #[error(
        "a convert-side zoom ceiling requires duplicating mode: in partitioning \
         mode each feature lives only at its coarsest level, so capping the levels \
         would drop features rather than levels"
    )]
    CeilingNeedsDuplicating,
    /// A zoom ceiling with an explicit GSD ladder.
    #[error(
        "a convert-side zoom ceiling needs a zoom-range level plan: an \
         explicit GSD ladder has no zoom to compare the ceiling against"
    )]
    CeilingNeedsZoomRange,
    /// A zoom ceiling coarser than the level plan's minimum zoom.
    #[error(
        "zoom ceiling z{ceiling} is coarser than the level plan's minimum \
         z{min_zoom}: nothing would be built"
    )]
    #[non_exhaustive]
    CeilingBelowMinZoom {
        /// The ceiling.
        ceiling: u8,
        /// The plan's minimum zoom.
        min_zoom: u8,
    },
    /// A zoom ceiling on a plan-only run.
    #[error(
        "a convert-side zoom ceiling has no meaning for a plan-only run: the \
         ceiling bounds the levels pass 2 materializes, and a plan-only run \
         materializes none. Drop it — the plan is full-range either way"
    )]
    CeilingInPlanOnly,
    /// A plan-only run without a plan path.
    #[error(
        "writing a convert plan requires --save-plan PATH: a plan-only run \
         produces no archive and no overview, so the plan is its only output"
    )]
    PlanOnlyWithoutSavePlan,
    /// A shard that would write a plan.
    #[error(
        "--shard and --save-plan are mutually exclusive: a shard reads a subset of the \
         input, so the plan it would write covers only that subset and is useless to the \
         rest of the fleet. The coarse job, which reads everything, is the run that writes \
         the plan."
    )]
    ShardWithSavePlan,
    /// A shard without a plan to consume.
    #[error(
        "--shard requires --plan: the level assignment is dataset-global (the density \
         budget water-fills a super-cell over every candidate of a level, the level walk \
         carries a running kept count, --magnitude-ladder dense-ranks the whole column), \
         so every shard of a fleet must consume ONE plan rather than recompute the \
         assignment over its own subset. Run the coarse job first with --save-plan, then \
         give every shard that plan with --plan."
    )]
    ShardWithoutPlan,
    /// `--max-zoom auto` with an explicit GSD ladder.
    #[error("--max-zoom auto needs a zoom-range level plan, not an explicit GSD list")]
    AutoMaxZoomNeedsZoomRange,
    /// Representation bands in partitioning mode.
    #[error(
        "representation bands require duplicating mode: partitioning places \
         each feature exactly once with geometry verbatim (spec §2.3), which \
         a point or square representation cannot satisfy"
    )]
    BandsNeedDuplicating,
    /// Representation bands with an explicit GSD ladder.
    #[error(
        "representation bands require a zoom-range level plan \
         (--min-zoom/--max-zoom); an explicit --gsd plan carries no \
         per-level zooms to band on"
    )]
    BandsNeedZoomRange,
    /// A representation band whose low zoom is past its high zoom.
    #[error("representation band {} must satisfy LO <= HI", band_spec(band))]
    #[non_exhaustive]
    BandInverted {
        /// The band.
        band: RepresentationBand,
    },
    /// A representation band outside the level plan.
    #[error(
        "representation band {} lies outside the level plan \
         ({plan_min}-{plan_max})",
        band_spec(band)
    )]
    #[non_exhaustive]
    BandOutsidePlan {
        /// The band.
        band: RepresentationBand,
        /// The plan's minimum zoom.
        plan_min: u8,
        /// The plan's maximum zoom.
        plan_max: u8,
    },
    /// A non-geometry representation band reaching the canonical level.
    #[error(
        "representation band {} must end before the plan's \
         max zoom ({plan_max}): the canonical (finest) level reproduces \
         source geometry verbatim (spec §2.4)",
        band_spec(band)
    )]
    #[non_exhaustive]
    BandCoversCanonical {
        /// The band.
        band: RepresentationBand,
        /// The plan's maximum zoom.
        plan_max: u8,
    },
    /// Two representation bands claim one zoom.
    #[error("representation bands overlap at zoom {zoom}")]
    #[non_exhaustive]
    BandsOverlap {
        /// The zoom.
        zoom: u8,
    },
    /// Point bands that do not start at the coarsest level.
    #[error(
        "point bands must start at the plan's min zoom and be \
         contiguous from the coarsest level: a coarser non-point \
         level would still receive the cascaded point"
    )]
    PointBandsNotPrefix,
    /// The entry-zoom column is not in the input.
    #[error("entry-zoom column {column:?} not found in the input schema")]
    #[non_exhaustive]
    EntryZoomColumnMissing {
        /// The column.
        column: String,
    },
    /// The entry-zoom ladder could not be built from the column.
    #[error("entry-zoom: {message}")]
    #[non_exhaustive]
    EntryZoomLadder {
        /// What is wrong.
        message: String,
    },
    /// The `--plan` file cannot be used for this run: unreadable, corrupt,
    /// from another format version, or saved for different input or options.
    #[error("{message}")]
    #[non_exhaustive]
    Plan {
        /// What is wrong, naming `--plan`.
        message: String,
    },
    /// The `--save-plan` target cannot be written.
    #[error("{message}")]
    #[non_exhaustive]
    SavePlan {
        /// What is wrong, naming `--save-plan`.
        message: String,
    },
}

impl InvalidOption {
    /// A [`Self::Plan`] refusal.
    pub(crate) fn plan(message: impl Into<String>) -> ConvertError {
        InvalidOption::Plan {
            message: message.into(),
        }
        .into()
    }

    /// A [`Self::SavePlan`] refusal.
    pub(crate) fn save_plan(message: impl Into<String>) -> ConvertError {
        InvalidOption::SavePlan {
            message: message.into(),
        }
        .into()
    }
}

/// A representation band as its spec spells it: `LO-HI:KIND`.
fn band_spec(band: &RepresentationBand) -> String {
    format!("{}-{}:{}", band.min_zoom, band.max_zoom, band.repr.as_str())
}

// Not `#[from]`: the reason's message is already this error's, so it is not
// also a `source()` the CLI would print a second time.
impl From<InvalidOption> for ConvertError {
    fn from(reason: InvalidOption) -> Self {
        ConvertError::InvalidConfig(reason)
    }
}

#[doc(hidden)]
impl From<arrow_schema::ArrowError> for ConvertError {
    fn from(e: arrow_schema::ArrowError) -> Self {
        ConvertError::Arrow(e)
    }
}

#[doc(hidden)]
impl From<tylertoo_io::ParquetError> for ConvertError {
    fn from(e: tylertoo_io::ParquetError) -> Self {
        ConvertError::Parquet(e)
    }
}

impl crate::error::Classify for ConvertError {
    /// [`ErrorKind::Usage`](crate::error::ErrorKind::Usage) is an option
    /// refused before any input was read ([`ConvertOptions::validate`]'s
    /// errors); [`ErrorKind::Input`](crate::error::ErrorKind::Input) a
    /// column or an input the tiler cannot work with; the #543 memory
    /// preflight is [`ErrorKind::Resource`](crate::error::ErrorKind::Resource).
    fn kind(&self) -> crate::error::ErrorKind {
        use crate::error::ErrorKind;
        match self {
            ConvertError::Config(_)
            | ConvertError::InvalidConfig(_)
            | ConvertError::InvalidLevels(_)
            | ConvertError::ZoomAboveCeiling { .. }
            | ConvertError::RankingConflict
            | ConvertError::ClusterPartitioningUnsupported
            | ConvertError::VerbatimPartitioningUnsupported
            | ConvertError::AccumulateWithoutCluster
            | ConvertError::ClusterCategoriesWithoutCluster
            | ConvertError::AutoZoomMinAboveCeiling { .. }
            | ConvertError::Filter(super::filter::FilterError::Parse(_)) => ErrorKind::Usage,
            // The box is too small for this input (#543).
            ConvertError::BudgetExceeded { .. } | ConvertError::Pass1MemoryExceeded { .. } => {
                ErrorKind::Resource
            }
            // The input itself is the problem, not the run (#429).
            ConvertError::AllFeaturesOutOfRange { .. }
            | ConvertError::UnsupportedCrs { .. }
            | ConvertError::SortKeyColumnMissing { .. }
            | ConvertError::ClassRankColumnMissing { .. }
            | ConvertError::ClassRankColumnNotString { .. }
            | ConvertError::AccumulateColumnMissing { .. }
            | ConvertError::AccumulateColumnNotNumeric { .. }
            | ConvertError::ClusterCategoriesColumn { .. }
            | ConvertError::AutoZoomNoSignal { .. }
            | ConvertError::Properties(_) => ErrorKind::Input,
            _ => crate::error::fallback_kind(self),
        }
    }
}

/// #541: [`ConvertOptions::zoom_ceiling`]'s up-front checks, split out of
/// [`validate_options`].
fn validate_zoom_ceiling(options: &ConvertOptions) -> Result<(), ConvertError> {
    // #541: the coarse job's convert-side level ceiling. Checked up front so a
    // ceiling that would leave nothing to build, or one against a level plan
    // that has no zooms to compare it with, fails in milliseconds rather than
    // after pass 1.
    let Some(ceiling) = options.zoom_ceiling else {
        return Ok(());
    };
    // #541 review: the ceiling is the COARSE job's knob. A data shard owns
    // only zooms at or finer than the pivot, so a ceiling on top of a
    // shard range keeps nothing either half would write.
    if options.shard.is_some() {
        return Err(InvalidOption::CeilingWithShardRange.into());
    }
    // Partitioning writes each feature once, at its coarsest level, so
    // truncating the ladder would silently drop every feature whose
    // coarsest level is finer than the ceiling — not a partial pyramid
    // but a lossy one. The CLI never pairs the two.
    if matches!(options.mode, Mode::Partitioning) {
        return Err(InvalidOption::CeilingNeedsDuplicating.into());
    }
    let LevelPlan::ZoomRange { min_zoom, .. } = options.levels else {
        return Err(InvalidOption::CeilingNeedsZoomRange.into());
    };
    if ceiling < min_zoom {
        return Err(InvalidOption::CeilingBelowMinZoom { ceiling, min_zoom }.into());
    }
    Ok(())
}

/// Convert a GeoParquet file into a multi-resolution overview GeoParquet file.
///
/// See the module documentation for the pipeline. Returns a [`ConvertReport`]
/// describing the levels written.
/// Validate the numeric conversion knobs (H4 hostile-input hardening).
///
/// A NaN, infinite, or non-positive thinning factor (or GSD base) silently
/// degenerates the assignment grid — every cell-winner pass would skip every
/// feature — so nonsensical values are rejected up front with a clear error
/// instead of producing an "everything at the canonical level" file.
pub(super) fn validate_options(options: &ConvertOptions) -> Result<(), ConvertError> {
    options.check_finite_numbers()?;
    let positive = |option: &'static str, value: f64| {
        if value <= 0.0 {
            return Err(ConvertError::from(InvalidOption::NotPositive {
                option,
                value,
            }));
        }
        Ok(())
    };
    let non_negative = |option: &'static str, value: f64| {
        if value < 0.0 {
            return Err(ConvertError::from(InvalidOption::Negative {
                option,
                value,
            }));
        }
        Ok(())
    };
    if !(READ_BATCH_SIZE_MIN..=READ_BATCH_SIZE_MAX).contains(&options.read_batch_size) {
        return Err(InvalidOption::ReadBatchSize.into());
    }
    let ceiling = read_workers_ceiling();
    if options.read_workers > ceiling {
        return Err(InvalidOption::ReadWorkers { ceiling }.into());
    }
    // #371: the zoom ceiling is checked FIRST, before the input is opened or
    // any pass runs — `--max-zoom 33` used to be accepted and spin forever.
    options.levels.check_zoom_ceiling()?;
    // Q1: a numeric sort key and a categorical class ranking would both drive
    // `AssignFeature::sort_key`. Formerly also checked by the CLI and the
    // Python bindings (#779); this is the one copy.
    if options.sort_key.is_some() && options.class_ranking.is_some() {
        return Err(ConvertError::RankingConflict);
    }
    // #428 (b8fa58a): `ClassRanking::new` refuses a NaN rank, but the fields
    // are public, so a struct literal could still carry one.
    if let Some(ranking) = &options.class_ranking {
        super::config::check_class_ranking(ranking)?;
    }
    // Option combinations no pipeline can honour (cluster or verbatim in
    // partitioning mode, accumulation without clustering): checked here, with
    // the other option rules, so every entry point refuses them before any
    // input is read (#779).
    check_mode_combinations(options)?;
    positive("gsd-base", options.gsd_base)?;
    // Thinning factors accept 0 as the documented OFF switch (#345/#360):
    // every feature is its own cell, so nothing is thinned. Negative and
    // non-finite values remain meaningless.
    non_negative("point-thinning", options.assign.point_thinning)?;
    non_negative("line-thinning", options.assign.line_thinning)?;
    non_negative("polygon-thinning", options.assign.polygon_thinning)?;
    non_negative("line-visibility", options.assign.line_visibility)?;
    non_negative("polygon-visibility", options.assign.polygon_visibility)?;
    non_negative(
        "simplify-factor",
        options.simplify.factor.unwrap_or_default(),
    )?;
    // Below 1 the budget used to clamp silently to 1; refuse it instead.
    if options.density.enabled && options.density.gamma < 1.0 {
        return Err(InvalidOption::DropGamma {
            gamma: options.density.gamma,
        }
        .into());
    }
    if let Some(bb) = options.bbox {
        if bb.iter().any(|v| !v.is_finite()) || bb[0] > bb[2] || bb[1] > bb[3] {
            return Err(super::config::ConfigError::InvalidBbox { bbox: bb }.into());
        }
    }
    // `--mask` (#826): readable, polygonal and not empty, before any input
    // is opened. The CRS check needs the input, so it runs at preflight.
    if let Some(m) = &options.mask {
        super::mask::load(m)?;
    }
    // Attribute filter (#315): fail fast on a syntactically invalid
    // expression, before any input is opened. Binding (unknown column /
    // type mismatch) happens later, once the schema is known.
    if let Some(f) = &options.filter {
        super::filter::parse_filter(f)?;
    }
    // Convert plan artifact: writing one and replaying one are opposite ends
    // of the same run.
    if options.save_plan.is_some() && options.plan.is_some() {
        return Err(super::config::ConfigError::SavePlanWithPlan.into());
    }
    validate_zoom_ceiling(options)?;
    // #513, in the spirit of the #272 spill-dir block below: both plan paths
    // are touched LONG after the expensive work. `--save-plan` is written
    // only once pass 1 and the assignment are complete, so an unwritable
    // target used to cost the whole scan and then leave no overview either;
    // `--plan` is opened after the preflight, which for remote inputs
    // includes pass-0 staging.
    if let Some(path) = &options.plan {
        preflight_plan_readable(path)?;
    }
    if let Some(path) = &options.save_plan {
        preflight_save_plan_writable(path)?;
    }
    // #498: a shard MUST consume one global plan. The assignment threads
    // dataset-wide fold state (the density budget's water-fill, the level
    // walk's running kept count, the ladder's global dense rank, the ranking
    // auto-detection's vocabulary scan), so a shard that recomputed it over
    // its own row groups would reach a different answer and its pyramid would
    // disagree with its siblings' at the seams. Refused here rather than
    // producing a plausible-looking archive that is quietly wrong.
    if options.shard.is_some() && options.save_plan.is_some() {
        return Err(InvalidOption::ShardWithSavePlan.into());
    }
    if options.shard.is_some() && options.plan.is_none() {
        return Err(InvalidOption::ShardWithoutPlan.into());
    }

    // #517 S2: the `TYLERTOO_PROFILE_JSON` dump is appended once, at the very
    // end of a possibly multi-hour run. Probe its path here, with the other
    // path preflights, so a typo'd or unwritable target is loud immediately.
    // Non-fatal by design: a diagnostics-only knob never gates output.
    // Zoom-band representation selector (#317 / #279).
    if !options.representation.is_empty() {
        if matches!(options.mode, Mode::Partitioning)
            && options
                .representation
                .iter()
                .any(|b| b.repr != Representation::Geometry)
        {
            return Err(InvalidOption::BandsNeedDuplicating.into());
        }
        let (plan_min, plan_max) = match &options.levels {
            LevelPlan::ZoomRange { min_zoom, max_zoom } => (*min_zoom, *max_zoom),
            LevelPlan::Gsds(_) => {
                return Err(InvalidOption::BandsNeedZoomRange.into());
            }
        };
        for band in &options.representation {
            let (lo, hi, repr) = (band.min_zoom, band.max_zoom, band.repr);
            if lo > hi {
                return Err(InvalidOption::BandInverted { band: *band }.into());
            }
            if lo < plan_min || hi > plan_max {
                return Err(InvalidOption::BandOutsidePlan {
                    band: *band,
                    plan_min,
                    plan_max,
                }
                .into());
            }
            if repr != Representation::Geometry && hi >= plan_max {
                return Err(InvalidOption::BandCoversCanonical {
                    band: *band,
                    plan_max,
                }
                .into());
            }
        }
        // Overlap: each zoom may be claimed by at most one band.
        let mut claimed: Vec<Option<Representation>> =
            vec![None; plan_max as usize - plan_min as usize + 1];
        for band in &options.representation {
            for z in band.min_zoom..=band.max_zoom {
                let slot = &mut claimed[(z - plan_min) as usize];
                if slot.is_some() {
                    return Err(InvalidOption::BandsOverlap { zoom: z }.into());
                }
                *slot = Some(band.repr);
            }
        }
        // Point-prefix rule: every zoom coarser than a point zoom is a point
        // zoom. The cascade fold's point passes through coarser levels
        // untouched whatever they declare, so anything else would silently
        // not do what the spec string says.
        let mut seen_non_point_coarser = false;
        for slot in &claimed {
            match slot {
                Some(Representation::Point) => {
                    if seen_non_point_coarser {
                        return Err(InvalidOption::PointBandsNotPrefix.into());
                    }
                }
                _ => seen_non_point_coarser = true,
            }
        }
    }
    // in_flight_batches == 0 is the IN_FLIGHT_BATCHES_AUTO sentinel (resolved
    // to available parallelism at pass-2 setup), not an error. Any explicit
    // positive value is honoured verbatim, so there is nothing to reject here.
    // #272: fail fast on a bad spill dir — the spill is best-effort, so a
    // mid-convert creation failure would only surface as a silent degrade
    // to network re-fetch.
    super::config::check_spill_dir(options.spill_dir.as_deref())?;
    Ok(())
}

/// #513: `--plan PATH` must be readable *now*, not after the preflight (and,
/// for a remote input, after pass-0 staging) has already run.
fn preflight_plan_readable(path: &Path) -> Result<(), ConvertError> {
    if path.is_dir() {
        return Err(InvalidOption::plan(format!(
            "--plan {} is a directory, not a convert plan file",
            path.display()
        )));
    }
    let mut file = std::fs::File::open(path).map_err(|e| {
        InvalidOption::plan(format!("--plan {} cannot be read: {e}", path.display()))
    })?;
    // The 8 magic bytes alone are enough to say "that is not a plan" before
    // anything expensive happens; the checksum in the other 8 header bytes,
    // and the payload it covers, are verified at load, where the whole file
    // is read anyway.
    let mut magic = [0u8; 8];
    if std::io::Read::read_exact(&mut file, &mut magic).is_err()
        || !magic.starts_with(super::plan_state::PLAN_MAGIC_PREFIX)
    {
        return Err(InvalidOption::plan(format!(
            "--plan {} is not a tylertoo convert plan (bad magic bytes). Plans written \
             by an older tylertoo must be re-created with --save-plan.",
            path.display()
        )));
    }
    // The last magic byte is the format version. Matching on the PREFIX and
    // reading that byte separately means a plan from a FUTURE tylertoo says
    // so — "plan format v4" — instead of being reported as a corrupt file
    // with "bad magic bytes", which sends the reader looking for the wrong
    // problem entirely.
    let version = magic[super::plan_state::PLAN_MAGIC_PREFIX.len()];
    if version != super::plan_state::PLAN_FORMAT_VERSION_BYTE {
        return Err(InvalidOption::plan(format!(
            "--plan {} is a tylertoo convert plan in format v{version}, but this tylertoo \
             reads v{}. Re-create it with --save-plan.",
            path.display(),
            super::plan_state::PLAN_FORMAT_VERSION_BYTE,
        )));
    }
    Ok(())
}

/// #513: `--save-plan PATH` is written only once pass 1 AND the assignment
/// are complete — `--save-plan /mnt/scratch/x.plan` onto an unmounted
/// `/mnt/scratch` used to scan for hours and then die with a bare, pathless
/// `No such file or directory`, with no overview written either. Probe the
/// parent directory for real (a `create` + `remove` of a uniquely named
/// sibling), because "the directory exists" is not "I may write in it".
///
/// **Clobber semantics:** an existing plan is overwritten, with a log line.
/// That matches how `overview`/`tiles` treat their own outputs; only
/// `pyramid`, which merges several archives, gates overwrites behind
/// `-f/--force`.
fn preflight_save_plan_writable(path: &Path) -> Result<(), ConvertError> {
    let bad = |what: String| Err(InvalidOption::save_plan(what));
    if path.is_dir() {
        return bad(format!(
            "--save-plan {} is a directory; give the plan a file path",
            path.display()
        ));
    }
    // `Path::parent` yields `Some("")` for a bare file name: that is `.`.
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    if !parent.is_dir() {
        return bad(format!(
            "--save-plan {}: its parent directory {} does not exist",
            path.display(),
            parent.display(),
        ));
    }
    if let Err(e) = crate::atomic_output::probe_directory(parent) {
        return bad(format!(
            "--save-plan {}: its parent directory {} is not writable: {e}",
            path.display(),
            parent.display(),
        ));
    }
    if path.exists() {
        // #513 follow-up: a writable parent says nothing about an existing
        // file inside it — `--save-plan` onto a mode-444 (or root-owned)
        // plan passed this preflight and then died after the whole scan,
        // which is the exact failure #513 exists to prevent. Probe the file
        // the way `write_plan_file` will open it, minus `truncate`, so a
        // preflight that merely observes cannot destroy the old plan.
        if let Err(e) = std::fs::OpenOptions::new().write(true).open(path) {
            return bad(format!(
                "--save-plan {} exists and is not writable: {e}",
                path.display(),
            ));
        }
        log::info!(
            "[convert] --save-plan {} already exists and will be overwritten",
            path.display()
        );
    }
    Ok(())
}

/// One zoom band of the representation selector (#317 / #279): levels whose
/// zoom lies in `min_zoom..=max_zoom` (inclusive) take `repr`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[non_exhaustive]
pub struct RepresentationBand {
    /// Coarsest zoom of the band (inclusive).
    pub min_zoom: u8,
    /// Finest zoom of the band (inclusive).
    pub max_zoom: u8,
    /// Representation applied at the band's levels.
    pub repr: Representation,
}

impl RepresentationBand {
    /// `repr` at the levels whose zoom lies in `min_zoom..=max_zoom`.
    pub fn new(min_zoom: u8, max_zoom: u8, repr: Representation) -> Self {
        Self {
            min_zoom,
            max_zoom,
            repr,
        }
    }
}

/// The [`Representation`] for a zoom under a set of bands (unclaimed zooms
/// default to [`Representation::Geometry`]).
pub(super) fn representation_for_zoom(
    bands: &[RepresentationBand],
    zoom: Option<u8>,
) -> Representation {
    let Some(z) = zoom else {
        return Representation::Geometry;
    };
    bands
        .iter()
        .find(|b| b.min_zoom <= z && z <= b.max_zoom)
        .map(|b| b.repr)
        .unwrap_or_default()
}

/// Parse a representation spec string (#317 / #279).
///
/// The spec is comma-separated `LO-HI:KIND` (or `Z:KIND`) entries, e.g. `0-7:point,8-14:geom` or
/// `0-5:square`. KIND is one of `geom` (alias `geometry`), `point`,
/// `square`. Shared by the CLI and the Python bindings so the grammar has a
/// single definition; structural validity against the level plan is checked
/// later by convert-entry validation.
///
/// # Errors
///
/// Returns a description of the problem if the spec has no entries, or if an
/// entry is not `LO-HI:KIND` or `Z:KIND`, names an unknown KIND, or has a zoom
/// that does not parse as an integer from 0 to 255.
pub fn parse_representation_spec(spec: &str) -> Result<Vec<RepresentationBand>, String> {
    let mut bands = Vec::new();
    for part in spec.split(',') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        let (range, kind) = part.split_once(':').ok_or_else(|| {
            format!("representation entry {part:?} must be LO-HI:KIND (e.g. 0-7:point)")
        })?;
        let repr = match kind.trim() {
            "geom" | crate::resolved_schema::DEFAULT_GEOMETRY_COLUMN => Representation::Geometry,
            "point" => Representation::Point,
            "square" => Representation::Square,
            other => {
                return Err(format!(
                    "unknown representation {other:?} (expected geom, point, or square)"
                ))
            }
        };
        let range = range.trim();
        let (lo, hi) = match range.split_once('-') {
            Some((lo, hi)) => (lo.trim(), hi.trim()),
            None => (range, range),
        };
        let parse_zoom = |s: &str| {
            s.parse::<u8>()
                .map_err(|_| format!("invalid zoom {s:?} in representation entry {part:?}"))
        };
        bands.push(RepresentationBand {
            min_zoom: parse_zoom(lo)?,
            max_zoom: parse_zoom(hi)?,
            repr,
        });
    }
    if bands.is_empty() {
        return Err("representation spec is empty".to_string());
    }
    Ok(bands)
}

/// Parse an `--entry-zoom` spec: `COLUMN:VALUE=ZOOM,VALUE=ZOOM,...` (#364).
///
/// Mirrors [`parse_class_rank`]'s grammar so the two read alike; the payload
/// is explicit rungs rather than ranks. Lives in core, next to
/// [`parse_representation_spec`], so the CLI and every binding share the
/// validation and the error messages (#439).
///
/// # Errors
///
/// Returns a description of the problem if the spec has no `:`, an empty
/// column name, no `VALUE=ZOOM` pairs, or a value/zoom that does not parse.
pub fn parse_entry_zoom(spec: &str) -> Result<crate::overview::ladder::EntryZoomSpec, String> {
    use crate::overview::ladder::{EntryZoomKind, EntryZoomSpec};

    let (column, rest) = spec.split_once(':').ok_or_else(|| {
        format!(
            "--entry-zoom {spec:?}: expected COLUMN:VALUE=ZOOM,VALUE=ZOOM,... \
             (e.g. \"level:0.5=8,0.2=12\")"
        )
    })?;
    if column.is_empty() {
        return Err(format!("--entry-zoom {spec:?}: empty column name"));
    }
    let mut rungs = Vec::new();
    for pair in rest.split(',').filter(|p| !p.trim().is_empty()) {
        let (value, zoom) = pair
            .split_once('=')
            .ok_or_else(|| format!("--entry-zoom {spec:?}: expected VALUE=ZOOM, got {pair:?}"))?;
        let raw = value.trim();
        let value: f64 = raw
            .parse()
            .map_err(|_| format!("--entry-zoom {spec:?}: {raw:?} is not a number"))?;
        // #428, same rule as `parse_class_rank`: `f64::from_str` accepts
        // `nan` and `inf`. A NaN rung is not ordered against any column
        // value, and an `inf` rung snaps the match to the SMALLEST observed
        // value — the exact inverse of the ladder this flag documents.
        if !value.is_finite() {
            return Err(format!(
                "--entry-zoom {spec:?}: {raw:?} is not a finite number (NaN and infinity \
                 cannot be ordered against the column's values)"
            ));
        }
        let zoom: u8 = zoom
            .trim()
            .parse()
            .map_err(|_| format!("--entry-zoom {spec:?}: {zoom:?} is not a zoom level"))?;
        rungs.push((value, zoom));
    }
    if rungs.is_empty() {
        return Err(format!("--entry-zoom {spec:?}: no VALUE=ZOOM pairs"));
    }
    Ok(EntryZoomSpec {
        column: column.to_string(),
        kind: EntryZoomKind::Explicit(rungs),
    })
}

/// Parse a `--class-rank` spec: `COLUMN:VALUE=RANK,VALUE=RANK,...`.
///
/// `unknown_rank` (the priority for present-but-unlisted values) is derived as
/// `min(listed ranks) - 1.0`, so unknown classes always lose to every listed
/// value while still beating null/missing values (which lose to any rank).
///
/// Ranks must be finite (#428). `f64::from_str` happily accepts `nan` and
/// `inf`, and either one breaks this flag's contract: a NaN is not ordered
/// (the ranking comparator answers "does not beat" in both directions, so the
/// cell incumbent silently keeps the cell), and `min(ranks)` computed with
/// `f64::min` *ignores* NaN — one `nan` entry would leave `unknown_rank` at
/// `+inf - 1.0 = +inf`, making unlisted values outrank every named class,
/// the exact inverse of what this flag documents.
///
/// # Errors
///
/// Returns a description of the problem if the spec has no `:`, an empty
/// column name, no `VALUE=RANK` entries, an empty value, or a rank that does
/// not parse as a finite number.
pub fn parse_class_rank(spec: &str) -> Result<ClassRanking, String> {
    let (column, rest) = spec.split_once(':').ok_or_else(|| {
        format!("invalid --class-rank '{spec}': expected COLUMN:VALUE=RANK,... (missing ':')")
    })?;
    let column = column.trim();
    if column.is_empty() {
        return Err(format!("invalid --class-rank '{spec}': empty column name"));
    }

    let mut ranks: Vec<(String, f64)> = Vec::new();
    for pair in rest.split(',') {
        let pair = pair.trim();
        if pair.is_empty() {
            continue;
        }
        let (value, rank) = pair
            .split_once('=')
            .ok_or_else(|| format!("invalid --class-rank entry '{pair}': expected VALUE=RANK"))?;
        let value = value.trim();
        if value.is_empty() {
            return Err(format!("invalid --class-rank entry '{pair}': empty value"));
        }
        let rank: f64 = rank
            .trim()
            .parse()
            .map_err(|e| format!("invalid rank in '{pair}': {e}"))?;
        ranks.push((value.to_string(), rank));
    }
    if ranks.is_empty() {
        return Err(format!(
            "invalid --class-rank '{spec}': no VALUE=RANK entries"
        ));
    }

    // The shared rules: finite ranks (#428), and unknown values losing to
    // every named class but beating nulls.
    ClassRanking::new(column, ranks, None).map_err(|e| e.to_string())
}

/// Parse an `--accumulate-attribute` spec: `COL:OP` with OP one of
/// `sum`, `max`, `min`, `mean` (case-insensitive).
///
/// # Errors
///
/// Returns a description of the problem if the spec has no `:`, an empty
/// column name, or an unknown op.
pub fn parse_accumulate(spec: &str) -> Result<crate::overview::cluster::AccumulateSpec, String> {
    use crate::overview::cluster::{AccumulateOp, AccumulateSpec};

    let (column, op) = spec.rsplit_once(':').ok_or_else(|| {
        format!("invalid --accumulate-attribute '{spec}': expected COL:OP (missing ':')")
    })?;
    let column = column.trim();
    if column.is_empty() {
        return Err(format!(
            "invalid --accumulate-attribute '{spec}': empty column name"
        ));
    }
    let op = AccumulateOp::parse(op.trim()).ok_or_else(|| {
        format!(
            "invalid --accumulate-attribute '{spec}': unknown op {:?} \
             (expected sum, max, min, or mean)",
            op.trim()
        )
    })?;
    Ok(AccumulateSpec {
        column: column.to_string(),
        op,
    })
}

/// Per-level [`Representation`] (#317 / #279), parallel to `level_specs`
/// (the resolved plan). Levels without a zoom (explicit-GSD plans) are never
/// banded; [`validate_options`] rejects that combination up front.
pub(super) fn level_representations(
    level_specs: &[(f64, Option<u8>)],
    bands: &[RepresentationBand],
) -> Vec<Representation> {
    level_specs
        .iter()
        .map(|&(_, zoom)| representation_for_zoom(bands, zoom))
        .collect()
}

/// Write the convert plan artifact ([`ConvertOptions::save_plan`]) and stop —
/// pass 1 and the level assignment run in full, pass 2 and the output file are
/// skipped entirely (#560).
///
/// # Why this exists
///
/// The coarse job of a sharded fleet does two jobs: it exports the zooms
/// coarser than the pivot, and it writes the plan every data shard consumes
/// (the assignment is dataset-global — see the `plan_state` module docs — so
/// no shard can recompute it). In an *aggregate-into-fields handover* build,
/// where an externally produced archive owns the coarse zooms and tylertoo
/// owns the fine ones, the coarse job's TILES ARE DISCARDED: it runs purely as
/// a plan writer. This is that run, without the export nobody reads.
///
/// # The invariant
///
/// The artifact is **byte-identical** to the one a full (or `zoom_ceiling`-
/// capped, #541) run of the same options over the same input writes. Pass 1
/// and the assignment are reached through the same code path
/// (`stream::run_front_half`), and nothing about "only the plan is wanted"
/// enters the plan's options fingerprint. The oracle asserts it with
/// `fs::read(a) == fs::read(b)`, in this module and in `shard_merge_parity`.
///
/// # Requirements
///
/// [`ConvertOptions::save_plan`] must be set — it is the only output — and
/// [`ConvertOptions::zoom_ceiling`] must not be, since there is no pass 2 to
/// cap. Everything `--save-plan` already refuses is refused here too: a
/// [`ConvertOptions::plan`] to replay, a data-shard
/// [`ConvertOptions::shard`] range (whose plan would cover only that shard's
/// rows).
///
/// EPSG:4326 and EPSG:3857 input is read directly. Other CRSs are
/// reprojected to EPSG:4326 as they are read when they name an EPSG code
/// (PROJJSON `id`, `EPSG:n` string, or Parquet `srid:n`) with a usable proj4
/// definition. A directory, list, or `--files-from` input can mix these CRSs.
/// EPSG:3857 parts are reprojected to EPSG:4326 when mixed with other CRSs.
/// An all-EPSG:3857 input is read directly. Unsupported CRSs are refused;
/// the error points to `gpio convert reproject` to reproject the input first.
///
/// Reprojection uses no grid shifts. A datum change uses the definition's
/// proj4 `towgs84` Helmert parameters, so results can differ from PROJ/pyproj
/// by metres (around 100 m at the edge of EPSG:27700's area). Same-datum
/// projections, such as UTM and ETRS89 LAEA (EPSG:3035), match to under a
/// centimetre.
///
/// # Errors
///
/// Returns a [`ConvertError`] if the input cannot be resolved, if the options
/// break any of the requirements above or fail validation, or if reading the
/// input or writing the plan fails.
pub fn write_convert_plan(
    input_path: impl AsRef<Path>,
    options: &ConvertOptions,
) -> Result<PlanReport, ConvertError> {
    options.validate()?;
    let source = ConvertSource::resolve_path(input_path.as_ref())?;
    write_convert_plan_sources(&source, options)
}

/// [`write_convert_plan`] over an already-resolved [`ConvertSource`].
///
/// This is the entry point for a `--files-from` manifest, an explicit input list, or a
/// custom object store, exactly as [`convert_to_overviews_sources`] is.
///
/// # Errors
///
/// Returns a [`ConvertError`] in the cases [`write_convert_plan`] does, except
/// input resolution.
pub fn write_convert_plan_sources(
    source: &ConvertSource,
    options: &ConvertOptions,
) -> Result<PlanReport, ConvertError> {
    options.validate()?;
    let diagnostics = &crate::diagnostics::Diagnostics::default();
    source.record_diagnostics(diagnostics);

    // The plan IS the output: without a target there is nothing for this run
    // to produce, and silently doing the whole scan for nothing is the one
    // outcome worth refusing outright.
    if options.save_plan.is_none() {
        return Err(InvalidOption::PlanOnlyWithoutSavePlan.into());
    }
    // #541's ceiling truncates what PASS 2 materializes, and pass 2 does not
    // run here. Refused rather than ignored: an operator who caps a plan-only
    // run has misunderstood which half they skipped.
    if options.zoom_ceiling.is_some() {
        return Err(InvalidOption::CeilingInPlanOnly.into());
    }
    let inert_options: ConvertOptions;
    let options: &ConvertOptions = match normalize_convert_options(source, options, diagnostics)? {
        Some(adjusted) => {
            inert_options = adjusted;
            &inert_options
        }
        None => options,
    };
    // #517's rule, applied to the other run that writes no dump: the profile
    // covers pass 2 and the export, neither of which a plan-only run reaches.
    // Said up front rather than exiting 0 with an empty (or untouched) file.
    if std::env::var_os("TYLERTOO_PROFILE_JSON").is_some_and(|v| !v.is_empty()) {
        diagnostics.warn(
            "[profile] TYLERTOO_PROFILE_JSON is set but the profile dump only \
             covers a full convert; a plan-only run writes no dump"
                .to_owned(),
        );
    }
    super::stream::write_plan_streaming(source, &options.validate()?, diagnostics)
}

/// Convert a GeoParquet input into a multi-resolution overview file.
///
/// `input_path` is resolved by [`ConvertSource::resolve_path`]: a local file,
/// a directory or glob of partitions, or a remote URL or prefix. The overview
/// file is written to `output_path`, and the returned [`ConvertReport`]
/// describes every level written.
///
/// # Errors
///
/// Returns a [`ConvertError`] if the input cannot be resolved or read, if
/// the options are invalid or conflict with the input (for example a missing
/// or mistyped column, an unsupported CRS, or an input almost entirely
/// outside the tiling range), if the pass-1 memory preflight fails, or if
/// writing the output fails.
pub fn convert_to_overviews(
    input_path: impl AsRef<Path>,
    output_path: impl AsRef<Path>,
    options: &ConvertOptions,
) -> Result<ConvertReport, ConvertError> {
    // Local path, remote URL (s3://, https://, gs:// — #210), or a
    // multi-partition directory / glob pattern (v0.7): directories and
    // globs resolve to an ordered, validated set of local partitions read
    // as one logical dataset; remote objects are read with byte-range
    // requests through the same sync parquet plumbing, composing with the
    // bbox row-group pruning below so pruned row groups are never
    // downloaded at all.
    options.validate()?;
    let source = ConvertSource::resolve_path(input_path.as_ref())?;
    convert_to_overviews_source_strategy(
        &source,
        output_path.as_ref(),
        options,
        super::stream::Pass2Strategy::product(options),
    )
}

/// [`convert_to_overviews`] over an already-resolved [`ConvertSource`].
///
/// This is the entry point for callers that build the (possibly multi-partition)
/// source themselves: a `--files-from` manifest
/// ([`ConvertSource::from_manifest`]), an explicit input list
/// ([`ConvertSource::from_input_list`]), or custom object stores.
///
/// A source is single-use once a property selection (`options.properties`,
/// #386) has been applied to it: the column projection lives on the
/// `ConvertSource`, so a second conversion through the same source is an
/// error — with any selection, the default included.
///
/// # Errors
///
/// Returns a [`ConvertError`] in the cases [`convert_to_overviews`] does,
/// except input resolution, and if a property selection was already applied to
/// `source`.
pub fn convert_to_overviews_sources(
    source: &ConvertSource,
    output_path: &Path,
    options: &ConvertOptions,
) -> Result<ConvertReport, ConvertError> {
    convert_to_overviews_source_strategy(
        source,
        output_path,
        options,
        super::stream::Pass2Strategy::product(options),
    )
}

/// [`convert_to_overviews`] over an already-resolved [`InputSource`] — the
/// entry point for callers that construct the source themselves (custom
/// object stores, tests over in-memory stores).
///
/// # Errors
///
/// Returns a [`ConvertError`] in the cases [`convert_to_overviews`] does,
/// except input resolution.
pub fn convert_to_overviews_source(
    source: &InputSource,
    output_path: &Path,
    options: &ConvertOptions,
) -> Result<ConvertReport, ConvertError> {
    // `InputSource` clones are cheap handles sharing caches and counters.
    convert_to_overviews_sources(&ConvertSource::single(source.clone()), output_path, options)
}

/// [`convert_to_overviews`] over a path with an explicit pass-2
/// [`Pass2Strategy`] — tests pin the serial reference strategy through the
/// exact production setup.
///
/// [`Pass2Strategy`]: super::stream::Pass2Strategy
#[cfg(test)]
pub(crate) fn convert_to_overviews_strategy(
    input_path: impl AsRef<Path>,
    output_path: impl AsRef<Path>,
    options: &ConvertOptions,
    strategy: super::stream::Pass2Strategy,
) -> Result<ConvertReport, ConvertError> {
    options.validate()?;
    let source = ConvertSource::resolve_path(input_path.as_ref())?;
    convert_to_overviews_source_strategy(&source, output_path.as_ref(), options, strategy)
}

/// Why the requested line coalescing will not run, or `None` when it will or
/// was not asked for.
fn coalescing_inert(options: &ConvertOptions) -> Option<&'static str> {
    // Q3 / #364: coalescing replaces source lines with merged chains and
    // re-derives their features, so a chain has no entry zoom to inherit and
    // the coalescer's own gate would re-drop the lines a ladder promoted.
    // Partitioning cannot represent a merged chain at all (§2.3).
    match options.mode {
        _ if !options.coalesce_lines => None,
        Mode::Partitioning => Some(
            "line coalescing is inert in partitioning mode (feature-once / \
             geometry-verbatim contract); converting without it",
        ),
        _ if options.entry_zoom.is_some() => Some(
            "line coalescing is inert with an entry-zoom ladder (a merged chain \
             has no entry zoom to inherit, and coalescing would re-gate the \
             lines the ladder promoted); converting without it",
        ),
        _ => None,
    }
}

/// Adjustments both pipelines make before converting, or `None` to use the
/// options as given.
///
/// These are silent-by-default traps, so each one logs. They are applied here
/// rather than in the CLI so that every caller gets them — the Python bindings
/// and direct library users included, where the untouched defaults delete the
/// features a ladder has just promoted.
pub(crate) fn adjusted_for_ladder_and_mode(options: &ConvertOptions) -> Option<ConvertOptions> {
    let coalescing_off = coalescing_inert(options)
        .inspect(|why| log::info!("{why}"))
        .is_some();

    // #364: a promoted feature is, by construction, below its new level's
    // simplification tolerance, so the drop default deletes it again at exactly
    // the levels it was promoted to — and a level left with nothing is omitted
    // from the file entirely.
    let collapse_to_point = options.entry_zoom.is_some()
        && matches!(
            options.simplify.collapse,
            CollapseMode::Drop | CollapseMode::Auto
        );
    if collapse_to_point {
        log::info!(
            "an entry-zoom ladder implies collapse-to-point: a promoted feature is \
             usually below its level's simplification tolerance and would be deleted \
             there instead of drawn. Coarse levels therefore carry representative \
             POINTS for those features — style them with a circle layer, or ask for \
             --collapse-square to keep polygons."
        );
    }

    // #384: partitioning levels are verbatim, so neither the tiny-polygon
    // accumulator (a carrier is a second appearance of a feature) nor the
    // write-time dither ever runs there. Say so rather than silently
    // producing the same file the flag was meant to change.
    if matches!(options.mode, Mode::Partitioning)
        && matches!(options.simplify.collapse, CollapseMode::Square)
    {
        log::info!(
            "collapse-square has no effect in partitioning mode (levels are verbatim: \
             no polygon is dropped or collapsed, so there is nothing to stand in for)"
        );
    }

    if !coalescing_off && !collapse_to_point {
        return None;
    }
    Some(ConvertOptions {
        coalesce_lines: options.coalesce_lines && !coalescing_off,
        simplify: SimplifyOptions {
            collapse: if collapse_to_point {
                CollapseMode::Point
            } else {
                options.simplify.collapse
            },
            ..options.simplify
        },
        ..options.clone()
    })
}

#[cfg(test)]
mod sortedness_tests {
    use super::*;

    /// Hilbert index of cell `(x, y)` on an `n`×`n` grid (`n` a power of 2).
    fn hilbert(n: usize, mut x: usize, mut y: usize) -> usize {
        let (mut d, mut s) = (0, n / 2);
        while s > 0 {
            let (rx, ry) = (usize::from(x & s > 0), usize::from(y & s > 0));
            d += s * s * ((3 * rx) ^ ry);
            if ry == 0 {
                if rx == 1 {
                    (x, y) = (n - 1 - x, n - 1 - y);
                }
                (x, y) = (y, x);
            }
            s /= 2;
        }
        d
    }

    /// A fixed pseudo-random key, standing in for an id in no spatial order.
    fn scramble(i: usize) -> u64 {
        (i as u64)
            .wrapping_mul(0x9E37_79B9_7F4A_7C15)
            .rotate_left(29)
    }

    /// The pass-1 row-order statistic of unit squares visited in this order.
    fn row_order(cells: &[(usize, usize)]) -> Option<f64> {
        let mut tally = BboxTally::default();
        for (i, &(x, y)) in cells.iter().enumerate() {
            let (x, y) = (x as f64, y as f64);
            tally.observe(
                &[x, y, x + 1.0, y + 1.0],
                &[x, y, x + 1.0, y + 1.0],
                Crs::Epsg4326,
                i,
            );
        }
        tally
            .finish(cells.len(), Crs::Epsg4326, &|i| (None, i))
            .unwrap()
            .row_order
    }

    /// #768: Hilbert order scores low; the same cells in banded id order
    /// (west-to-east bands, no order inside a band) and shuffled score high.
    #[test]
    fn row_order_tells_hilbert_from_banded_and_shuffled() {
        let n = 64;
        let mut cells: Vec<(usize, usize)> = (0..n * n).map(|i| (i % n, i / n)).collect();
        cells.sort_by_key(|&(x, y)| hilbert(n, x, y));
        let sorted = row_order(&cells).unwrap();
        assert!(sorted < UNSORTED_ROW_ORDER / 2.0, "hilbert {sorted}");

        cells.sort_by_key(|&(x, y)| (x / 8, scramble(y * n + x)));
        let banded = row_order(&cells).unwrap();
        assert!(banded > UNSORTED_ROW_ORDER * 2.0, "banded {banded}");

        cells.sort_by_key(|&(x, y)| scramble(y * n + x));
        let shuffled = row_order(&cells).unwrap();
        assert!(shuffled > banded, "shuffled {shuffled} vs banded {banded}");
    }

    /// Too few rows, or an extent with no area, cannot be judged.
    #[test]
    fn row_order_needs_enough_rows_and_an_area() {
        let few: Vec<_> = (0..10).map(|i| (i, i)).collect();
        assert_eq!(row_order(&few), None);
        let line: Vec<_> = (0..5000)
            .map(|i| (scramble(i) as usize % 1000, 0))
            .collect();
        let mut tally = BboxTally::default();
        for (i, &(x, _)) in line.iter().enumerate() {
            let x = x as f64;
            tally.observe(&[x, 0.0, x, 0.0], &[x, 0.0, x, 0.0], Crs::Epsg4326, i);
        }
        let t = tally
            .finish(line.len(), Crs::Epsg4326, &|i| (None, i))
            .unwrap();
        assert_eq!(t.row_order, None);
    }

    /// Chunks scan in parallel: no gap spans a chunk boundary.
    #[test]
    fn row_order_merge_adds_no_gap_across_chunks() {
        let mut a = BboxTally::default();
        let mut b = BboxTally::default();
        for i in 0..2000 {
            let x = (i % 40) as f64;
            let y = (i / 40) as f64;
            a.observe(
                &[x, y, x + 1.0, y + 1.0],
                &[x, y, x + 1.0, y + 1.0],
                Crs::Epsg4326,
                i,
            );
            b.observe(
                &[x + 100.0, y, x + 101.0, y + 1.0],
                &[x + 100.0, y, x + 101.0, y + 1.0],
                Crs::Epsg4326,
                i,
            );
        }
        let mut merged = BboxTally::default();
        merged.merge(&a, 0);
        merged.merge(&b, 2000);
        assert_eq!(merged.order.gaps, a.order.gaps + b.order.gaps);
        assert_eq!(merged.order.gap_sum, a.order.gap_sum + b.order.gap_sum);
    }
}

#[cfg(test)]
mod ladder_adjustment_tests {
    use super::*;

    fn with_ladder() -> ConvertOptions {
        ConvertOptions {
            entry_zoom: Some(crate::overview::ladder::EntryZoomSpec {
                column: "level".to_string(),
                kind: crate::overview::ladder::EntryZoomKind::DenseRank { step: 1 },
            }),
            ..Default::default()
        }
    }

    /// #364: the implication lives in core, so the CLI is not the only caller
    /// that gets it. The Python bindings previously lost the whole coarsest
    /// level to the drop default, taking the features the ladder had just
    /// promoted with it.
    #[test]
    fn ladder_implies_collapse_to_point() {
        let adjusted = adjusted_for_ladder_and_mode(&with_ladder())
            .expect("a ladder must trigger an adjustment");
        assert_eq!(adjusted.simplify.collapse, CollapseMode::Point);
    }

    /// An explicit choice is never overridden.
    #[test]
    fn an_explicit_collapse_square_survives_the_implication() {
        let mut o = with_ladder();
        o.simplify.collapse = CollapseMode::Square;
        let adjusted = adjusted_for_ladder_and_mode(&o);
        assert!(adjusted.is_none_or(|a| a.simplify.collapse == CollapseMode::Square));
    }

    /// Coalescing replaces lines with merged chains that carry no entry zoom,
    /// which made the ladder a silent no-op for line features.
    #[test]
    fn ladder_turns_line_coalescing_off() {
        let mut o = with_ladder();
        o.coalesce_lines = true;
        let adjusted = adjusted_for_ladder_and_mode(&o).expect("adjusted");
        assert!(!adjusted.coalesce_lines);
    }

    /// Without a ladder nothing is adjusted, so default output is untouched.
    #[test]
    fn no_ladder_means_no_adjustment() {
        assert!(adjusted_for_ladder_and_mode(&ConvertOptions::default()).is_none());
    }
}

/// Option combinations that no pipeline can honour, checked once for both.
///
/// These are rejections rather than silent adjustments: each one would
/// otherwise produce a structurally valid file that is not what was asked for,
/// which is harder to notice than an error.
fn check_mode_combinations(options: &ConvertOptions) -> Result<(), ConvertError> {
    // Q4: a partitioning-mode feature has one row read across many zoom
    // prefixes, so a per-level point_count cannot be represented.
    if options.cluster && matches!(options.mode, Mode::Partitioning) {
        return Err(ConvertError::ClusterPartitioningUnsupported);
    }
    // Verbatim degenerates in partitioning mode rather than doing nothing:
    // every feature wins level 0, and partitioning writes it there and nowhere
    // else. Rejecting beats emitting a pyramid whose finer levels are all
    // empty and whose warning blames the visibility gates.
    if options.generalization_is_off() && matches!(options.mode, Mode::Partitioning) {
        return Err(ConvertError::VerbatimPartitioningUnsupported);
    }
    // Aggregation is meaningless without clustering.
    if !options.accumulate.is_empty() && !options.cluster {
        return Err(ConvertError::AccumulateWithoutCluster);
    }
    if options.cluster_categories.is_some() && !options.cluster {
        return Err(ConvertError::ClusterCategoriesWithoutCluster);
    }
    Ok(())
}

/// Columns the tuning knobs read, paired with the knob that reads them —
/// these must survive the property selection (#386).
///
/// `--filter` columns resolve against `schema` exactly as the filter binder
/// resolves them ([`super::filter::resolve_column`]: exact match, then a
/// unique case-insensitive fallback, #401), so `--filter "NAME > 0"` guards
/// the `name` column. A name the binder cannot resolve is passed through
/// unchanged, and the binder reports it.
pub(super) fn knob_columns(options: &ConvertOptions, schema: &Schema) -> Vec<(String, String)> {
    let mut out = Vec::new();
    if let Some(c) = &options.sort_key {
        out.push((c.clone(), "--sort-key".to_string()));
    }
    if let Some(r) = &options.class_ranking {
        out.push((r.column.clone(), "--class-rank".to_string()));
    }
    if let Some(e) = &options.entry_zoom {
        out.push((
            e.column.clone(),
            "--magnitude-ladder / --entry-zoom".to_string(),
        ));
    }
    for a in &options.accumulate {
        out.push((a.column.clone(), "--accumulate-attribute".to_string()));
    }
    if let Some(c) = &options.cluster_categories {
        out.push((c.clone(), "--cluster-categories".to_string()));
    }
    if let Some(f) = &options.filter {
        // Syntax was validated by `validate_options`; a parse failure here
        // would already have been reported, so an unparsable filter simply
        // contributes no required columns.
        if let Ok(expr) = super::filter::parse_filter(f) {
            for c in expr.column_names() {
                let c = super::filter::resolve_column(schema, &c)
                    .map_or(c, |i| schema.field(i).name().clone());
                out.push((c, "--filter".to_string()));
            }
        }
    }
    out
}

/// Every column auto-rank probes (Q1 tier 3, as [`super::stream`]'s rank
/// plan and the shared ranking stage probe them), in probe order, with its tier:
/// each Overture road-class candidate in schema order, then the first places
/// `confidence` column. Schema-level only: the data gates (road vocabulary
/// overlap, point majority) decide at ranking time which one, if any, ranks.
fn auto_rank_candidates(schema: &Schema) -> Vec<(usize, &'static str)> {
    let fields = || schema.fields().iter().enumerate();
    fields()
        .filter(|(_, f)| is_road_class_candidate(f))
        .map(|(i, _)| (i, "Overture road classes"))
        .chain(
            fields()
                .find(|(_, f)| is_confidence_candidate(f))
                .map(|(i, _)| (i, "Overture places confidence")),
        )
        .collect()
}

/// Whether `field` is an auto-rank road-class candidate (`road_class` or
/// `class`, any case, string-typed).
pub(super) fn is_road_class_candidate(field: &arrow_schema::Field) -> bool {
    let lname = field.name().to_ascii_lowercase();
    (lname == "road_class" || lname == "class")
        && matches!(field.data_type(), DataType::Utf8 | DataType::LargeUtf8)
}

/// Whether `field` is an auto-rank places-confidence candidate
/// (`confidence`, any case, float-typed).
pub(super) fn is_confidence_candidate(field: &arrow_schema::Field) -> bool {
    field.name().eq_ignore_ascii_case("confidence")
        && matches!(field.data_type(), DataType::Float32 | DataType::Float64)
}

/// The one-line note for when the property selection excludes a column
/// auto-rank probes (#401): excluding `class` / `road_class` / `confidence`
/// could otherwise change the ranking silently. `None` when auto-rank is not
/// in play (`no_auto_rank`, or an explicit `--sort-key` / `--class-rank`
/// outranks it) or no candidate is excluded.
///
/// The note names the candidates still in play but claims no tier. Which
/// candidate ranks depends on the data gates, and an excluded column is
/// never read, so this cannot tell whether it would have passed them (an
/// Overture buildings `class` never does). The `overview ranking:` line
/// reports what ran. Only when no candidate is left is the outcome certain.
fn auto_rank_exclusion_note(
    schema: &Schema,
    keep: &[usize],
    options: &ConvertOptions,
) -> Option<String> {
    if options.no_auto_rank || options.sort_key.is_some() || options.class_ranking.is_some() {
        return None;
    }
    let (left, excluded): (Vec<_>, Vec<_>) = auto_rank_candidates(schema)
        .into_iter()
        .partition(|(i, _)| keep.contains(i));
    if excluded.is_empty() {
        return None;
    }
    let name = |i: usize| format!("{:?}", schema.field(i).name());
    let it = if excluded.len() == 1 { "it" } else { "them" };
    let excluded = excluded
        .iter()
        .map(|&(i, _)| name(i))
        .collect::<Vec<_>>()
        .join(", ");
    let rest = if left.is_empty() {
        "no candidate column is left, so ranking falls back to feature size".to_string()
    } else {
        let left = left
            .iter()
            .map(|&(i, tier)| format!("{} ({tier})", name(i)))
            .collect::<Vec<_>>()
            .join(", ");
        format!(
            "it still considers {left}; the \"overview ranking:\" line names the column \
             that ranks, if any"
        )
    };
    Some(format!(
        "auto-rank: the property selection excludes {excluded}, so auto-rank cannot rank \
         on {it}; {rest}"
    ))
}

/// Apply `options.properties` (#386) to `source`: resolve the selection
/// against the file schema and restrict every later read to the kept
/// columns. A no-op for the default (keep everything).
///
/// The projection lives on the source, so a source that already carries
/// one is refused whatever the new selection — the default included, which
/// would otherwise silently produce a file narrowed to the earlier call's
/// columns. One rule: a `ConvertSource` is single-use once a selection has
/// been applied.
pub(super) fn apply_property_selection(
    source: &ConvertSource,
    options: &ConvertOptions,
    diagnostics: &crate::diagnostics::Diagnostics,
) -> Result<(), ConvertError> {
    if source.column_projection().is_some() {
        return Err(
            crate::input::InputError::Arrow(arrow_schema::ArrowError::SchemaError(
                "column restriction already applied to this source; a ConvertSource is \
                 single-use once a property selection has been applied"
                    .to_string(),
            ))
            .into(),
        );
    }
    let schema = source.file_schema()?;
    // A feature-once overview read as ordinary data: the columns its format
    // added are no part of that data (#840).
    let any_own = (schema.fields().iter()).any(|f| super::levels::is_own_column(f));
    if options.properties.is_identity() && !any_own {
        return Ok(());
    }
    let geom_idx = source.resolved_schema()?.geometry_index().ok_or_else(|| {
        ConvertError::NoGeometryColumn {
            input: source.display_name(),
        }
    })?;
    let mut warn = |msg: String| diagnostics.warn(format!("[convert] {msg}"));
    let keep = options.properties.resolve(
        &schema,
        geom_idx,
        &knob_columns(options, &schema),
        &mut warn,
    )?;
    if let Some(note) = auto_rank_exclusion_note(&schema, &keep, options) {
        log::info!("[convert] {note}");
    }
    log::info!(
        "[convert] {}",
        property_selection_summary(&schema, geom_idx, &keep)
    );
    source.restrict_columns(keep)?;
    Ok(())
}

/// The one-line summary of a resolved selection: how many of the schema's
/// property columns ([`super::properties::property_indices`]: neither the
/// geometry nor its covering) `keep` retains, which ones, and how many it
/// drops.
fn property_selection_summary(schema: &Schema, geom_idx: usize, keep: &[usize]) -> String {
    let properties = super::properties::property_indices(schema, geom_idx);
    let kept_names: Vec<&str> = keep
        .iter()
        .filter(|i| properties.contains(i))
        .map(|&i| schema.field(i).name().as_str())
        .collect();
    let dropped = properties.len() - kept_names.len();
    format!(
        "property selection: keeping {} of {} property column(s) ({}), dropping {dropped}",
        kept_names.len(),
        properties.len(),
        if kept_names.is_empty() {
            "none — geometry only".to_string()
        } else {
            kept_names
                .iter()
                .map(|n| format!("{n:?}"))
                .collect::<Vec<_>>()
                .join(", ")
        }
    )
}

#[cfg(test)]
mod property_selection_tests {
    use super::*;
    use arrow_schema::Field;

    fn schema(fields: &[(&str, DataType)]) -> Schema {
        let mut v: Vec<Field> = fields
            .iter()
            .map(|(n, t)| Field::new(*n, t.clone(), true))
            .collect();
        v.push(Field::new(
            crate::resolved_schema::DEFAULT_GEOMETRY_COLUMN,
            DataType::Binary,
            false,
        ));
        Schema::new(v)
    }

    /// #401: `--filter` binds a column through a unique case-insensitive
    /// fallback, so the knob check must resolve it the same way; otherwise
    /// `--filter "NAME > 0" --exclude-property name` slips past the friendly
    /// error and fails later at bind.
    #[test]
    fn knob_columns_resolve_filter_columns_case_insensitively() {
        let s = schema(&[("name", DataType::Float64)]);
        let options = ConvertOptions {
            filter: Some("NAME > 0".to_string()),
            ..Default::default()
        };
        assert_eq!(
            knob_columns(&options, &s),
            vec![("name".to_string(), "--filter".to_string())]
        );
    }

    /// An exact match wins over the fallback, and an ambiguous fallback
    /// resolves to nothing, exactly as the binder treats them: the binder
    /// then reports the unknown column itself.
    #[test]
    fn knob_columns_follow_the_binder_on_exact_and_ambiguous_names() {
        let s = schema(&[("Name", DataType::Float64), ("name", DataType::Float64)]);
        let exact = ConvertOptions {
            filter: Some("Name > 0".to_string()),
            ..Default::default()
        };
        assert_eq!(
            knob_columns(&exact, &s),
            vec![("Name".to_string(), "--filter".to_string())]
        );
        let ambiguous = ConvertOptions {
            filter: Some("NAME > 0".to_string()),
            ..Default::default()
        };
        assert_eq!(
            knob_columns(&ambiguous, &s),
            vec![("NAME".to_string(), "--filter".to_string())]
        );
    }

    fn keep_without(s: &Schema, dropped: &[&str]) -> Vec<usize> {
        (0..s.fields().len())
            .filter(|&i| !dropped.contains(&s.field(i).name().as_str()))
            .collect()
    }

    /// #401: excluding a column auto-rank would consider is logged once,
    /// naming the excluded candidates and the ones still in play. The note
    /// cannot know which candidate the data gates pick (an excluded column
    /// is never read), so it claims no tier: it points at the
    /// `overview ranking:` line instead.
    #[test]
    fn excluding_an_auto_rank_candidate_names_what_is_left() {
        let s = schema(&[
            ("class", DataType::Utf8),
            ("road_class", DataType::Utf8),
            ("confidence", DataType::Float64),
        ]);
        let options = ConvertOptions::default();

        let note = auto_rank_exclusion_note(&s, &keep_without(&s, &["class"]), &options)
            .expect("a candidate is excluded");
        assert!(note.contains("excludes \"class\""), "{note}");
        assert!(
            note.contains("\"road_class\" (Overture road classes)"),
            "{note}"
        );
        assert!(
            note.contains("\"confidence\" (Overture places confidence)"),
            "{note}"
        );
        assert!(note.contains("overview ranking:"), "{note}");
        assert!(!note.contains("now uses"), "{note}");

        // `class` comes first, but on non-road data (an Overture buildings
        // `class`) the vocabulary gate skips it and `road_class` ranks, so
        // excluding `road_class` can change the ranking. It is logged.
        let note = auto_rank_exclusion_note(&s, &keep_without(&s, &["road_class"]), &options)
            .expect("a candidate is excluded");
        assert!(note.contains("excludes \"road_class\""), "{note}");
        assert!(note.contains("\"class\" (Overture road classes)"), "{note}");

        let note =
            auto_rank_exclusion_note(&s, &keep_without(&s, &["class", "road_class"]), &options)
                .expect("candidates are excluded");
        assert!(
            note.contains("excludes \"class\", \"road_class\""),
            "{note}"
        );
        assert!(
            note.contains("\"confidence\" (Overture places confidence)"),
            "{note}"
        );

        // With no candidate left, the outcome is certain: no auto-rank.
        let only_conf = schema(&[("confidence", DataType::Float32)]);
        let note = auto_rank_exclusion_note(
            &only_conf,
            &keep_without(&only_conf, &["confidence"]),
            &options,
        )
        .expect("a candidate is excluded");
        assert!(note.contains("excludes \"confidence\""), "{note}");
        assert!(note.contains("no candidate column is left"), "{note}");
        assert!(note.contains("feature size"), "{note}");
    }

    /// No note when no candidate is excluded or auto-rank is not in play.
    #[test]
    fn auto_rank_note_only_when_a_candidate_is_excluded() {
        let s = schema(&[
            ("class", DataType::Utf8),
            ("confidence", DataType::Float64),
            ("other", DataType::Utf8),
        ]);
        let none = ConvertOptions::default();
        assert_eq!(
            auto_rank_exclusion_note(&s, &keep_without(&s, &["other"]), &none),
            None
        );
        // Only the first `confidence` column (any case) is ever probed, so
        // excluding a second one changes nothing.
        let two_conf = schema(&[
            ("confidence", DataType::Float64),
            ("Confidence", DataType::Float64),
        ]);
        assert_eq!(
            auto_rank_exclusion_note(&two_conf, &keep_without(&two_conf, &["Confidence"]), &none),
            None
        );
        // A non-string `class` was never a candidate.
        let numeric = schema(&[("class", DataType::Int64)]);
        assert_eq!(
            auto_rank_exclusion_note(&numeric, &keep_without(&numeric, &["class"]), &none),
            None
        );
        // Auto-rank switched off, or outranked by an explicit ranking.
        let off = ConvertOptions {
            no_auto_rank: true,
            ..Default::default()
        };
        let sorted = ConvertOptions {
            sort_key: Some("confidence".to_string()),
            ..Default::default()
        };
        let ranked = ConvertOptions {
            class_ranking: Some(overture_road_ranking("other".to_string())),
            ..Default::default()
        };
        for o in [&off, &sorted, &ranked] {
            assert_eq!(
                auto_rank_exclusion_note(&s, &keep_without(&s, &["class"]), o),
                None
            );
        }
    }

    /// The note's pronoun follows the number of excluded candidates.
    #[test]
    fn auto_rank_note_pronoun_matches_the_excluded_count() {
        let s = schema(&[
            ("class", DataType::Utf8),
            ("road_class", DataType::Utf8),
            ("confidence", DataType::Float64),
        ]);
        let none = ConvertOptions::default();
        let one = auto_rank_exclusion_note(&s, &keep_without(&s, &["class"]), &none).unwrap();
        assert!(one.contains("cannot rank on it;"), "{one}");
        let two = auto_rank_exclusion_note(&s, &keep_without(&s, &["class", "road_class"]), &none)
            .unwrap();
        assert!(two.contains("cannot rank on them;"), "{two}");
    }

    /// Both halves of each candidate predicate are required: the name
    /// (any case) and the type.
    #[test]
    fn auto_rank_candidate_predicates_need_name_and_type() {
        use arrow_schema::Field;
        let f = |n: &str, t: DataType| Field::new(n, t, true);

        assert!(is_confidence_candidate(&f("confidence", DataType::Float32)));
        assert!(is_confidence_candidate(&f("Confidence", DataType::Float64)));
        assert!(!is_confidence_candidate(&f("confidence", DataType::Int64)));
        assert!(!is_confidence_candidate(&f("confidence", DataType::Utf8)));
        assert!(!is_confidence_candidate(&f("score", DataType::Float64)));

        assert!(is_road_class_candidate(&f("class", DataType::Utf8)));
        assert!(is_road_class_candidate(&f(
            "ROAD_CLASS",
            DataType::LargeUtf8
        )));
        assert!(!is_road_class_candidate(&f("class", DataType::Int64)));
        assert!(!is_road_class_candidate(&f("subclass", DataType::Utf8)));
    }

    /// The summary counts property columns only: the geometry and the bbox
    /// covering are neither kept nor dropped properties.
    #[test]
    fn property_selection_summary_counts_properties_only() {
        let float = |n: &str| Field::new(n, DataType::Float64, true);
        let s = Schema::new(vec![
            Field::new("id", DataType::Int64, false),
            Field::new("name", DataType::Utf8, true),
            Field::new("extra", DataType::Utf8, true),
            Field::new(
                crate::resolved_schema::DEFAULT_GEOMETRY_COLUMN,
                DataType::Binary,
                false,
            ),
            Field::new(
                "bbox",
                DataType::Struct(
                    vec![float("xmin"), float("ymin"), float("xmax"), float("ymax")].into(),
                ),
                true,
            ),
        ]);
        assert_eq!(
            property_selection_summary(&s, 3, &[1, 3]),
            "property selection: keeping 1 of 3 property column(s) (\"name\"), dropping 2"
        );
        assert_eq!(
            property_selection_summary(&s, 3, &[3]),
            "property selection: keeping 0 of 3 property column(s) (none — geometry only), \
             dropping 3"
        );
        assert_eq!(
            property_selection_summary(&s, 3, &[0, 1, 3]),
            "property selection: keeping 2 of 3 property column(s) (\"id\", \"name\"), \
             dropping 1"
        );
    }

    /// The in-memory confidence tier: the first `confidence` candidate in
    /// schema order, only on a point majority (ties count as a majority),
    /// and never on an empty layer.
    #[test]
    fn find_confidence_column_needs_a_point_majority() {
        use geo::{polygon, Point};
        let s = schema(&[
            ("name", DataType::Utf8),
            ("confidence", DataType::Float64),
            ("Confidence", DataType::Float64),
        ]);
        let pt = || Geometry::Point(Point::new(0.0, 0.0));
        let poly =
            || Geometry::Polygon(polygon![(x: 0.0, y: 0.0), (x: 1.0, y: 0.0), (x: 1.0, y: 1.0)]);

        assert_eq!(
            find_confidence_column(&s, &[pt(), pt(), poly()]),
            Some((1, "confidence".to_string()))
        );
        assert_eq!(
            find_confidence_column(&s, &[pt(), poly()]),
            Some((1, "confidence".to_string()))
        );
        assert_eq!(find_confidence_column(&s, &[pt(), poly(), poly()]), None);
        assert_eq!(find_confidence_column(&s, &[]), None);
        let no_conf = schema(&[("score", DataType::Float64)]);
        assert_eq!(find_confidence_column(&no_conf, &[pt()]), None);
    }
}

/// Build the cluster tables (Q4) and check the §12.1 sum invariant.
///
/// `acc_values` holds one vector per accumulate spec, indexed by position in
/// `features` (not by input row).
pub(super) fn build_verified_cluster_tables(
    features: &FeatureTable,
    min_levels: &[u8],
    level_gsds: &[f64],
    acc_values: &[Vec<Option<f64>>],
    categories: Option<&[u32]>,
    options: &ConvertOptions,
) -> Result<ClusterTables, ConvertError> {
    let ops: Vec<_> = options.accumulate.iter().map(|s| s.op).collect();
    let tables = build_cluster_tables_summing(
        features,
        min_levels,
        level_gsds,
        &options.assign,
        ClusterSums {
            values: acc_values,
            ops: &ops,
            categories,
        },
    );
    // Strict §12.1 accounting: Σ point_count per level == source point count,
    // and no clustered level thins its points to zero.
    verify_sum_invariant(features, min_levels, &tables).map_err(ConvertError::ClusterInvariant)?;
    Ok(tables)
}

/// Set where `source` spills what it stages (#219, #272; no-op for local
/// inputs, which never spill), before its first read, and an explicit choice
/// of rolling staging or not. `auto` waits for [`prepare_staging`]: weighing
/// it reads the footer of every part it covers (#815), so it needs the row
/// groups first.
pub(super) fn place_staging(source: &ConvertSource, options: &ConvertOptions) {
    source.set_spill_dir(options.spill_dir.as_deref());
    if options.remote_staging != RemoteStaging::Auto {
        set_staging(source, rolling_stage_window(source, None, options));
    }
}

/// [`place_staging`], and `auto` resolved for a read of `row_groups` (`None`
/// = all). Each read that stages calls it once its row groups, and for the
/// passes the property projection, are known.
pub(super) fn prepare_staging(
    source: &ConvertSource,
    row_groups: Option<&crate::input_set::RowGroupSelection>,
    options: &ConvertOptions,
) {
    source.set_spill_dir(options.spill_dir.as_deref());
    set_staging(source, rolling_stage_window(source, row_groups, options));
}

fn set_staging(source: &ConvertSource, window: Option<u64>) {
    if window.is_some() && source.rolling_stage_window().is_none() {
        // Rolling reads free only their own windows, so what an earlier read
        // staged in full (the auto-zoom sample) goes first.
        source.release_spills(0..source.parts().len());
    }
    source.set_rolling_stage_window(window);
}

/// The rolling-staging window [`ConvertOptions::remote_staging`] resolves
/// to for `row_groups` of `source`: `None` for local input or full staging. `auto` stages in
/// full only when the projected footprint fits the spill volume's free
/// space (with a 5% margin); an unknown footprint or free space keeps full
/// staging, the established behaviour. (A sharded coarse job's `auto` was
/// already made `rolling` by the `tiles` facade.)
pub(super) fn rolling_stage_window(
    source: &ConvertSource,
    row_groups: Option<&crate::input_set::RowGroupSelection>,
    options: &ConvertOptions,
) -> Option<u64> {
    if !source.is_remote() {
        return None;
    }
    match options.remote_staging {
        RemoteStaging::Full => None,
        RemoteStaging::Rolling => Some(rolling_window_bytes()),
        RemoteStaging::Auto => {
            // What an earlier read staged no longer needs free space.
            let staged = source.staging_plan(row_groups).ok()?.bytes_to_fetch();
            let dir = options.spill_dir.clone().unwrap_or_else(std::env::temp_dir);
            let free = fs4::available_space(&dir).ok()?;
            #[cfg(test)]
            let free = TEST_FREE_SPACE.get().unwrap_or(free);
            (staged.saturating_add(staged / 20) > free).then(|| {
                log::info!(
                    "[convert] staging remote input in rolling windows: the full staging \
                     ({staged} B) would not fit the {free} B free in {}",
                    dir.display()
                );
                rolling_window_bytes()
            })
        }
    }
}

#[cfg(test)]
thread_local! {
    /// Test seam: a rolling window small enough that a tiny input spans
    /// several windows.
    pub(super) static TEST_ROLLING_WINDOW: std::cell::Cell<Option<u64>> =
        const { std::cell::Cell::new(None) };
    /// Test seam: the spill volume's free bytes, as `auto` staging sees them.
    pub(super) static TEST_FREE_SPACE: std::cell::Cell<Option<u64>> =
        const { std::cell::Cell::new(None) };
}

/// [`ROLLING_STAGE_WINDOW`], or [`ROLLING_WINDOW_ENV`] (bytes) when
/// set to a positive integer, or the test override.
pub(super) fn rolling_window_bytes() -> u64 {
    #[cfg(test)]
    if let Some(w) = TEST_ROLLING_WINDOW.get() {
        return w;
    }
    std::env::var(ROLLING_WINDOW_ENV)
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|&w| w > 0)
        .unwrap_or(ROLLING_STAGE_WINDOW)
}

/// The option normalization every conversion entry point runs before any
/// input is read: knob sanity, the property projection, the spill directory,
/// the mode-combination checks, and the ladder/mode rewrites.
///
/// Returns `Some(adjusted)` when a rewrite applied, `None` to use the options
/// as given. Shared by [`convert_to_overviews_source_strategy`] and
/// [`write_convert_plan_sources`] (#560) so a plan-only run reaches pass 1
/// through exactly the options a full run would — which is what makes the
/// plan artifact byte-identical.
pub(super) fn normalize_convert_options(
    source: &ConvertSource,
    options: &ConvertOptions,
    diagnostics: &crate::diagnostics::Diagnostics,
) -> Result<Option<ConvertOptions>, ConvertError> {
    // Knob sanity (H4), shared by both pipelines.
    validate_options(options)?;
    // Before the `auto` estimate, whose staged sample lands in the same spill.
    place_staging(source, options);
    // #444: `--max-zoom auto` estimates over this same source, before the
    // property selection narrows it (the estimate reads the covering or the
    // geometry, which the selection may drop).
    let resolved = super::auto_zoom::resolve_auto_max_zoom(source, options)?;
    let options = resolved.as_ref().unwrap_or(options);
    // #386: narrow the source to the requested property columns before any
    // schema index is derived, so both pipelines see the projected layout.
    apply_property_selection(source, options, diagnostics)?;
    // Coalescing is INERT in partitioning mode (Q3, spec §13.5): a merged
    // chain is a new geometry replacing several source rows, which the
    // feature-once/verbatim contract of §2.3 cannot represent, and removing
    // merged members from finer bands would break prefix reads. Coalescing
    // is on by default, so partitioning conversions silently proceed
    // without it (no column, no provenance); the CLI rejects an EXPLICIT
    // request instead.
    Ok(adjusted_for_ladder_and_mode(options).or(resolved))
}

pub(crate) fn convert_to_overviews_source_strategy(
    source: &ConvertSource,
    output_path: &Path,
    options: &ConvertOptions,
    strategy: super::stream::Pass2Strategy,
) -> Result<ConvertReport, ConvertError> {
    convert_to_overviews_source_diagnostics(
        source,
        output_path,
        options,
        strategy,
        &crate::diagnostics::Diagnostics::default(),
        None,
    )
}

/// [`convert_to_overviews`] for a caller that exports the result to `archive`
/// while the intermediate still exists (a pyramid band), so the disk preflight
/// prices that archive, whose tiles have `extent` units.
pub(crate) fn convert_to_overviews_for_archive(
    input: &Path,
    (output_path, extent): (&Path, u32),
    options: &ConvertOptions,
    archive: &Path,
) -> Result<ConvertReport, ConvertError> {
    options.validate()?;
    convert_to_overviews_source_diagnostics(
        &ConvertSource::resolve_path(input)?,
        output_path,
        options,
        super::stream::Pass2Strategy::of(options, false, extent),
        &crate::diagnostics::Diagnostics::default(),
        Some(archive),
    )
}

pub(crate) fn convert_to_overviews_source_diagnostics(
    source: &ConvertSource,
    output_path: &Path,
    options: &ConvertOptions,
    strategy: super::stream::Pass2Strategy,
    diagnostics: &crate::diagnostics::Diagnostics,
    archive: Option<&Path>,
) -> Result<ConvertReport, ConvertError> {
    options.validate()?;
    // Before the normalization, which may open the input.
    crate::atomic_output::check_writable(output_path)?;
    let adjusted = normalize_convert_options(source, options, diagnostics)?;
    let options = adjusted.as_ref().unwrap_or(options);
    let validated = options.validate()?;
    convert_to_overviews_validated(
        source,
        output_path,
        &validated,
        strategy,
        diagnostics,
        archive,
    )
}

fn convert_to_overviews_validated(
    source: &ConvertSource,
    output_path: &Path,
    config: &super::config::ValidatedConfig<'_, ConvertOptions>,
    strategy: super::stream::Pass2Strategy,
    diagnostics: &crate::diagnostics::Diagnostics,
    archive: Option<&Path>,
) -> Result<ConvertReport, ConvertError> {
    source.record_diagnostics(diagnostics);
    super::stream::run_stages(source, output_path, config, strategy, diagnostics, archive)
}

/// Snapshot (and `log::info!`) the remote fetch counters at the end of a
/// conversion; `None` (and silent) when no part of the input is remote.
/// Multi-part sources report counters summed over their remote parts.
pub(super) fn log_remote_fetch(source: &ConvertSource) -> Option<crate::input::FetchStats> {
    let stats = source.fetch_stats()?;
    let pct = if stats.object_size > 0 {
        100.0 * stats.bytes_fetched as f64 / stats.object_size as f64
    } else {
        0.0
    };
    log::info!(
        "remote input: {} range requests, {:.2} MiB fetched of a {:.2} MiB object ({:.1}%)",
        stats.requests,
        stats.bytes_fetched as f64 / (1024.0 * 1024.0),
        stats.object_size as f64 / (1024.0 * 1024.0),
        pct
    );
    Some(stats)
}

// ============================================================================
// Helpers
// ============================================================================

/// Detect the input CRS from parsed parquet key-value metadata and map it to
/// [`Crs`]. Supported EPSG codes read as EPSG:4326 after reprojection;
/// other CRSs are rejected.
/// Metadata-only so remote inputs (#210) pay no extra footer fetch.
/// `input` names the file in the error (#452).
#[cfg(any(test, feature = "fuzzing"))]
pub(crate) fn detect_crs_from_kv(
    kv: Option<&Vec<tylertoo_io::KeyValue>>,
    input: &str,
    diagnostics: &crate::diagnostics::Diagnostics,
) -> Result<Crs, ConvertError> {
    detect_crs_from_kv_assumed(kv, input, diagnostics).map(|(crs, _)| crs)
}

/// [`detect_crs_from_kv`], also reporting whether the WGS84 answer was the
/// missing-metadata *assumption* rather than a declaration (#451 — see
/// [`crate::quality::CrsInfo::assumed_wgs84`]), so the convert paths can
/// warn naming the input and record the assumption on the [`ConvertReport`].
#[cfg(any(test, feature = "fuzzing"))]
pub(crate) fn detect_crs_from_kv_assumed(
    kv: Option<&Vec<tylertoo_io::KeyValue>>,
    input: &str,
    diagnostics: &crate::diagnostics::Diagnostics,
) -> Result<(Crs, bool), ConvertError> {
    use crate::quality::CrsKind;

    let info = crate::quality::crs_info_from_kv_metadata(kv, diagnostics)?;
    // Ask the shared classifier what the declaration IS, rather than
    // substring-matching here (#518 — the duplicated matcher in
    // `crate::covering` read EPSG:3857's "WGS 84 / Pseudo-Mercator"
    // PROJJSON as WGS84; #519 — export kept a fourth copy).
    //
    // No `.or(info.name)` fallback: `crs_info_from_kv_metadata` sets
    // `identifier` to the id string *or else* the name for a PROJJSON `crs`,
    // and leaves `name` unset for every other shape, so `identifier: None`
    // implies `name: None`. The branch was unreachable.
    match crate::quality::classify_crs_info(&info) {
        CrsKind::Wgs84 => Ok((Crs::Epsg4326, info.assumed_wgs84)),
        CrsKind::WebMercator => Ok((Crs::Epsg3857, false)),
        // As `ResolvedSchema::crs`: a reprojected CRS reads as lon/lat (#670).
        CrsKind::Unknown if crate::reproject::ToLonLat::for_crs(&info).is_some() => {
            Ok((Crs::Epsg4326, false))
        }
        CrsKind::Unknown => Err(ConvertError::UnsupportedCrs {
            crs: info
                .identifier
                .or(info.name)
                .unwrap_or_else(|| "unknown".to_string()),
            input: input.to_string(),
        }),
    }
}

/// Temporary engine adapter until F1 carries the descriptor through all stages.
pub(crate) fn crs_from_resolved(
    schema: &crate::resolved_schema::ResolvedSchema,
    input: &str,
    diagnostics: &crate::diagnostics::Diagnostics,
) -> Result<(Crs, bool), ConvertError> {
    schema.record_diagnostics(diagnostics);
    let info = schema.crs_info();
    schema
        .crs()
        .map(|crs| (crs, info.assumed_wgs84))
        .ok_or_else(|| ConvertError::UnsupportedCrs {
            crs: info
                .identifier
                .clone()
                .or_else(|| info.name.clone())
                .unwrap_or_else(|| "unknown".to_string()),
            input: input.to_string(),
        })
}

/// #451: tell the user, BY NAME, that this input's CRS is an assumption. The
/// per-run warnings in [`crate::quality`] describe the exact
/// metadata quirk; this one names the file and the consequence, once per
/// conversion, from both pipelines.
pub(super) fn warn_assumed_wgs84(
    source: &ConvertSource,
    diagnostics: &crate::diagnostics::Diagnostics,
) {
    diagnostics.once(crate::diagnostics::Diagnostic::CrsAssumed {
        count: 1,
        input: source.display_name(),
        root: source.root_path(),
    });
}

/// Fuzz hook (#633): run one GeoParquet `geo` key-value string through every
/// reader of it, as an input file's footer hands it over verbatim.
///
/// Covers CRS detection ([`detect_crs_from_kv`] →
/// [`crate::quality::crs_info_from_kv_metadata`] and the shared classifiers,
/// #518), the bbox covering parse with and without a named column, the
/// `primary_column` lookup in [`crate::resolved_schema::ResolvedSchema::geometry_index`], and the bare
/// identifier classifier that a GeoParquet 2.0 `LogicalType::Geometry(crs)`
/// string reaches. Only the `fuzz/` crate calls this; the `fuzzing` feature
/// is never on in a normal build.
#[cfg(feature = "fuzzing")]
#[doc(hidden)]
pub fn fuzz_geo_metadata(geo_json: &str) -> Result<Crs, ConvertError> {
    let _ = crate::covering::parse_covering_metadata(geo_json, None);
    let _ = crate::covering::parse_covering_metadata(
        geo_json,
        Some(crate::resolved_schema::DEFAULT_GEOMETRY_COLUMN),
    );
    let _ = crate::quality::classify_crs_identifier(geo_json);
    let schema = Schema::new_with_metadata(
        [
            crate::resolved_schema::DEFAULT_GEOMETRY_COLUMN,
            "geom_shape",
            "centroid",
            "bbox",
        ]
        .map(|name| Field::new(name, DataType::Binary, true))
        .to_vec(),
        [("geo".to_string(), geo_json.to_string())].into(),
    );
    let _ = crate::resolved_schema::ResolvedSchema::resolve(&schema)
        .ok()
        .and_then(|s| s.geometry_index());
    let kv = vec![tylertoo_io::KeyValue::new(
        "geo".to_string(),
        geo_json.to_string(),
    )];
    detect_crs_from_kv(
        Some(&kv),
        "fuzz input",
        &crate::diagnostics::Diagnostics::default(),
    )
}

use crate::tile::WEBMERC_HALF_M;

/// One world width in Web Mercator meters.
pub(crate) const WORLD_WIDTH_M: f64 = 2.0 * WEBMERC_HALF_M;

/// A [`ConvertOptions::bbox`] query in Web Mercator meters, with its copies
/// shifted one world width west and east (#643).
///
/// Export draws a feature within ±540° at its wrapped position (#342), so a
/// feature matches when it, or its copy shifted ±360°, intersects the bbox. Shifting the query box instead of
/// each feature is the same test. Export's wave read builds the same three
/// boxes (`collect_wave`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct BboxQuery {
    /// The bbox as given, then shifted one world width west, then east.
    boxes: [[f64; 4]; 3],
}

impl BboxQuery {
    /// Build the query from a lon/lat-degree bbox.
    pub(crate) fn new(bbox_deg: &[f64; 4]) -> Self {
        Self::in_mercator(Crs::Epsg4326.bbox_to_mercator(*bbox_deg))
    }

    /// Build the query from a bbox already in meters (`--mask`, #826).
    pub(crate) fn in_mercator(base: [f64; 4]) -> Self {
        let shift = |dx: f64| [base[0] + dx, base[1], base[2] + dx, base[3]];
        Self {
            boxes: [base, shift(-WORLD_WIDTH_M), shift(WORLD_WIDTH_M)],
        }
    }

    /// The three boxes to test, in meters.
    pub(crate) fn boxes(&self) -> &[[f64; 4]; 3] {
        &self.boxes
    }

    /// Whether a feature bbox, or its copy one world width away, intersects
    /// the query ([`bboxes_intersect`] semantics).
    pub(crate) fn intersects(&self, fbbox: &[f64; 4]) -> bool {
        self.boxes.iter().any(|b| bboxes_intersect(fbbox, b))
    }
}

/// Closed-interval AABB intersection of two `[xmin, ymin, xmax, ymax]` boxes
/// (touching edges count as intersecting, matching
/// [`crate::covering::RowGroupBounds::intersects`]).
pub(super) fn bboxes_intersect(a: &[f64; 4], b: &[f64; 4]) -> bool {
    a[0] <= b[2] && a[2] >= b[0] && a[1] <= b[3] && a[3] >= b[1]
}

/// Row groups of the input whose bbox statistics intersect any of `boxes`
/// (`[xmin, ymin, xmax, ymax]` in Web Mercator meters). A [`BboxQuery`]
/// passes its bbox and the bbox shifted one world width each way (#643).
///
/// `boxes[0]` is the box as given; the rest are its wrapped copies. A row
/// group whose statistics wrap the antimeridian (`xmin > xmax`, #497) is
/// tested against `boxes[0]` alone: its two lobes are unbounded in x, so a
/// copy shifted one world width always reaches one of them and would keep
/// every such group, while the box as given already reaches a lobe whenever
/// a copy reaches the lobe's true extent.
///
/// Statistics-only: operates purely on the parsed parquet footer, tiered
/// (#497) between GeoParquet 1.1 covering-column stats and GeoParquet 2.0
/// native geo statistics
/// ([`crate::covering::extract_row_group_bounds_tiered`]); no data pages
/// are touched. Row groups with no usable statistics from either tier are
/// conservatively KEPT (graceful degradation — the exact per-feature bbox
/// filter downstream guarantees correctness either way).
///
/// The file's CRS is re-derived from `metadata` itself
/// (footer-metadata-only, no I/O) so its statistics can be projected and tier 2 can refuse to
/// prune when the geometry column's declared CRS doesn't agree with it
/// (never guess). An undetectable CRS here (shouldn't happen — the pipeline
/// already errored out earlier if so) just skips tier 2, same as any other
/// "can't tell" case.
///
/// The geometry column is resolved the same way
/// ([`crate::resolved_schema::ResolvedSchema::geometry_name`], the footer twin of
/// [`crate::resolved_schema::ResolvedSchema::geometry_index`]) and threaded into tier 2, so a file with more
/// than one geometry column can never be pruned on an envelope the reader
/// will not read (#518).
#[cfg(test)]
pub(crate) fn select_input_row_groups_any(
    metadata: &tylertoo_io::ParquetMetaData,
    boxes: &[[f64; 4]],
) -> Vec<usize> {
    crate::resolved_schema::ResolvedSchema::from_metadata(metadata)
        .map(|schema| schema.select_row_groups(boxes))
        .unwrap_or_else(|_| (0..metadata.num_row_groups()).collect())
}

/// [`select_input_row_groups_any`] for a single box in the file's units.
#[cfg(test)]
pub(crate) fn select_input_row_groups(
    metadata: &tylertoo_io::ParquetMetaData,
    bbox_units: &[f64; 4],
) -> Vec<usize> {
    let crs = crate::resolved_schema::ResolvedSchema::from_metadata(metadata)
        .ok()
        .and_then(|s| s.crs())
        .unwrap_or(Crs::Epsg4326);
    select_input_row_groups_any(metadata, &[crs.bbox_to_mercator(*bbox_units)])
}

/// A [`RowOrder::ratio`] above this reads as input in no spatial order
/// (#768). Hilbert-sorted inputs score at most about 1.2 (1 for uniform
/// points); the banded NZ parcels of #768 score 5.3, shuffled input hundreds.
/// The calibration table is in `context/ARCHITECTURE.md`.
pub(super) const UNSORTED_ROW_ORDER: f64 = 2.5;

/// Gaps a [`RowOrder`] needs before it judges the input.
const MIN_ROW_ORDER_GAPS: usize = 500;

/// Warn when pass 1 found the rows in no spatial order (#768). tylertoo
/// keeps file order, which the size valves read as spatial: merge takes each
/// feature's gap from the row before it, and drop ranks a point by its row's
/// place in the input, which spreads the kept points evenly only over
/// spatially sorted rows. Pooled
/// over every part of a multi-part input.
pub(super) fn warn_if_unsorted(
    source: &ConvertSource,
    row_order: Option<f64>,
    diagnostics: &crate::diagnostics::Diagnostics,
) {
    log::debug!("[convert] row order {row_order:?} (unsorted above {UNSORTED_ROW_ORDER})");
    if let Some(ratio) = row_order.filter(|r| *r > UNSORTED_ROW_ORDER) {
        diagnostics.once(crate::diagnostics::Diagnostic::UnsortedInput {
            count: 1,
            input: source.root_path(),
            parts: source.parts().len(),
            ratio,
        });
    }
}

/// Parse + bind [`ConvertOptions::filter`] (#315) against the (possibly
/// reserved-renamed, #288) input schema. `Ok(None)` when no filter is set.
pub(super) fn bind_attribute_filter(
    options: &ConvertOptions,
    input_schema: &Schema,
    renames: &[(String, String)],
) -> Result<Option<super::filter::BoundFilter>, ConvertError> {
    let Some(src) = options.filter.as_deref() else {
        return Ok(None);
    };
    let expr = super::filter::parse_filter(src)?;
    Ok(Some(super::filter::BoundFilter::bind(
        &expr,
        input_schema,
        renames,
    )?))
}

/// Log label for the active footer-statistics prunings.
pub(super) fn pruning_label(bbox: bool, mask: bool, filter: bool) -> String {
    [(bbox, "bbox"), (mask, "mask"), (filter, "attribute")]
        .into_iter()
        .filter_map(|(on, name)| on.then_some(name))
        .collect::<Vec<_>>()
        .join("+")
}

/// `[xmin, ymin, xmax, ymax]` of a geometry (`[0;4]` when the bbox is undefined).
pub(super) fn geometry_bbox(g: &Geometry<f64>) -> [f64; 4] {
    match g.bounding_rect() {
        Some(r) => [r.min().x, r.min().y, r.max().x, r.max().y],
        None => [0.0, 0.0, 0.0, 0.0],
    }
}

/// Whether a feature bbox is antimeridian-suspect: wider than 180° of
/// longitude. A real feature that wide is essentially impossible; the near
/// certain cause is an antimeridian-crossing geometry stored verbatim, whose
/// min/max bbox inflates to ~360° (see `context/ANTIMERIDIAN.md`, #188).
/// Detection only — geometry is never mutated.
pub(super) fn bbox_antimeridian_suspect(bbox: &[f64; 4], crs: Crs) -> bool {
    bbox[2] - bbox[0] > crs_coordinate_range(crs).max_x
}

/// The coordinate range a [`Crs`] admits, plus the words a message needs for
/// it. Feeds the #429 out-of-range gate and every message derived from it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct CrsRange {
    /// Largest legal `|x|` (longitude degrees, or Web Mercator meters).
    pub max_x: f64,
    /// Largest legal `|y|` (latitude degrees, or Web Mercator meters: what
    /// 89.9° latitude projects to, so polar data past the square world is
    /// unprojectable, as in lon/lat, not out of range).
    pub max_y: f64,
    /// The CRS as the file's own metadata declares it.
    pub label: &'static str,
    /// The legal range, spelled out for a user-facing message.
    pub text: &'static str,
}

/// [`crate::world::lnglat_to_metres`] of 89.9° latitude, rounded up.
pub(crate) const MERCATOR_MAX_Y_M: f64 = 44_927_335.43;

/// The coordinate range `crs` admits (#429).
pub(crate) fn crs_coordinate_range(crs: Crs) -> CrsRange {
    match crs {
        Crs::Epsg4326 => CrsRange {
            max_x: 180.0,
            max_y: 90.0,
            label: "OGC:CRS84 / EPSG:4326",
            text: "±180° longitude / ±90° latitude",
        },
        Crs::Epsg3857 => CrsRange {
            max_x: WEBMERC_HALF_M,
            max_y: MERCATOR_MAX_Y_M,
            label: "EPSG:3857",
            text: "±20037508.34 m in x, ±44927335.43 m (89.9° latitude) in y",
        },
    }
}

/// Largest `|x|` the export still draws: one world width past either edge
/// (±540° for EPSG:4326). The export tiles a feature as stored and shifted
/// ±360°, tippecanoe's world-edge copies (#342), so an x overhang up to here
/// lands at its wrapped position instead of being lost.
fn wrapped_max_x(r: &CrsRange) -> f64 {
    3.0 * r.max_x
}

/// Whether a feature bbox lies (even partly) outside the coordinate range the
/// tiler can draw for its CRS (#429): beyond ±90° latitude or ±540° longitude
/// for EPSG:4326, and the same multiples of the Web Mercator world extent for
/// EPSG:3857.
///
/// Longitude gets one world width of slack on each side because the export
/// wraps it (#342): an a5 dateline cell stored as `x: 178 … 181`, or a whole
/// dataset on the 0..360 convention, is drawn where it belongs, so counting
/// it as lost would be a false warning, and on a 0..360 file a false failure.
///
/// The bounds are INCLUSIVE: a feature touching exactly ±90° (a pole) is
/// legitimate and must not be counted. Only a coordinate strictly beyond the
/// edge — the signature of projected meters stored under geographic
/// metadata — trips it.
pub(super) fn bbox_out_of_crs_range(bbox: &[f64; 4], crs: Crs) -> bool {
    let r = crs_coordinate_range(crs);
    let max_x = wrapped_max_x(&r);
    bbox[0] < -max_x || bbox[2] > max_x || bbox[1] < -r.max_y || bbox[3] > r.max_y
}

/// Whether a feature bbox reaches past ±180° longitude (the Web Mercator
/// world edge in x, for EPSG:3857), so the export draws it, or part of it,
/// at its wrapped position (#342, #644).
///
/// Wrapped data is valid input (a 0..360 dataset, a dateline cell at
/// `x: 178 … 181`), but so is nothing else that looks like it: a file in a
/// projected CRS labeled lon/lat, with `|x| ≤ 540`, lands here too. The
/// convert reports it rather than gating on it. Only meaningful for a bbox
/// [`bbox_out_of_crs_range`] passes; [`BboxTally::observe`] asks it of
/// nothing else.
pub(super) fn bbox_wraps(bbox: &[f64; 4], crs: Crs) -> bool {
    let r = crs_coordinate_range(crs);
    bbox[0] < -r.max_x || bbox[2] > r.max_x
}

/// The coordinate of a [`bbox_wraps`] bbox that lies past the world edge,
/// by the larger overhang when it reaches past both (#644).
fn wrapped_coordinate(bbox: &[f64; 4], crs: Crs) -> (&'static str, f64) {
    let r = crs_coordinate_range(crs);
    let axis = match crs {
        Crs::Epsg4326 => "lon",
        Crs::Epsg3857 => "x",
    };
    let (west, east) = ((-r.max_x) - bbox[0], bbox[2] - r.max_x);
    (axis, if east >= west { bbox[2] } else { bbox[0] })
}

/// Whether a bbox is legal for its CRS yet lies wholly outside the Web
/// Mercator TILING domain (#429, review S1-3).
///
/// The out-of-range check above is about the CRS's own range; this one is
/// about what the tiler can actually reach. `lng_lat_to_tile` clamps latitude
/// to the Mercator limit and the tile-local clipping then discards the
/// geometry, so an Arctic or Antarctic extract confined to `|lat| > 85.05°` is
/// perfectly valid CRS84 and still tiles to nothing — the exact #429 symptom
/// with a counter that reads zero.
///
/// Only a bbox ENTIRELY beyond the limit counts: a feature straddling it
/// (Svalbard, an ice-shelf polygon reaching the pole) still puts geometry in
/// tiles and is merely clipped.
///
/// The threshold is the projection's own limit ([`crate::tile::MAX_LATITUDE`],
/// 85.0511°) rather than the slightly tighter ±85.05° the tiler clamps to, so
/// the count never overstates: a feature in that 0.001° sliver is clamped to
/// the world's top edge, not counted as lost.
///
pub(super) fn bbox_unprojectable(bbox: &[f64; 4], crs: Crs) -> bool {
    let edge = match crs {
        Crs::Epsg3857 => WEBMERC_HALF_M,
        Crs::Epsg4326 => crate::tile::MAX_LATITUDE,
    };
    bbox[1] > edge || bbox[3] < -edge
}

/// Largest `|coordinate|` in a bbox. Distinguishes a stray 0–360°-convention
/// longitude (≈360) from projected meters (≈10⁶) so the diagnosis can be
/// gated on magnitude (review S2-2).
fn bbox_max_abs(bbox: &[f64; 4]) -> f64 {
    bbox.iter().fold(0.0f64, |m, v| m.max(v.abs()))
}

/// `|coordinate|` above which out-of-range values stop looking like a data
/// quirk and start looking like another CRS's units. A 0–360° longitude tops
/// out at 360; Web Mercator meters start in the millions (review S2-2).
const PROJECTED_COORD_MAGNITUDE: f64 = 1000.0;

/// Whether the out-of-range coordinates are big enough to diagnose as "this
/// file is in a projected CRS" rather than as stray values. For a file whose
/// metadata ALREADY declares a projected CRS, any excess beyond the world
/// extent is pathological, so the diagnosis always applies there.
fn looks_projected(crs: Crs, max_abs: f64) -> bool {
    match crs {
        Crs::Epsg3857 => true,
        Crs::Epsg4326 => max_abs > PROJECTED_COORD_MAGNITUDE,
    }
}

/// The `gpio` reprojection advice for a file whose coordinates do not fit its
/// declared CRS (#429, review S2-3). Honest for both a 4326-labeled file
/// holding projected coordinates and a file that already declares a projected
/// CRS but overflows its world extent.
pub(crate) fn reprojection_advice(crs: Crs, max_abs: f64) -> String {
    if !looks_projected(crs, max_abs) {
        return String::new();
    }
    let diagnosis = match crs {
        Crs::Epsg4326 => {
            "The coordinates look like a projected CRS (e.g. EPSG:3857 meters) while the \
             file's metadata says OGC:CRS84 / EPSG:4326, so the metadata is probably wrong."
        }
        Crs::Epsg3857 => {
            "The file's metadata says EPSG:3857 but the coordinates fall outside the Web \
             Mercator world extent, so they are probably in some other projected CRS."
        }
    };
    format!(
        " {diagnosis} Confirm the real CRS with `gpio inspect <input>`, then reproject with \
         geoparquet-io:\n  gpio convert reproject <input> reprojected.parquet -d EPSG:4326"
    )
}

/// One #429 out-of-range feature's row and offending coordinate (#553).
///
/// This is the exemplar a summary points investigators at instead of a bare count.
/// Root-causing a real out-of-range case used to require a separate DuckDB
/// query against the input; this is what lets the message name the answer up
/// front. (#553's own case, a5 grid cells 0.6° past ±180°, is no longer out
/// of range: the export wraps it, #342.)
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
#[non_exhaustive]
pub struct OutOfRangeExemplar {
    /// Index of the input part (file) holding the feature, in the source's
    /// read order; `None` when the input is a single file.
    pub part: Option<usize>,
    /// The feature's row within that file: its position in the whole file,
    /// counting row groups `--bbox`/`--filter`/`--shard` pruned, so it can
    /// be looked up directly (DuckDB's `file_row_number`, for example).
    pub row: usize,
    /// Which coordinate tripped the range check: `"lon"`/`"lat"` for
    /// EPSG:4326, `"x"`/`"y"` for EPSG:3857.
    pub axis: &'static str,
    /// The offending coordinate's value.
    pub value: f64,
}

impl<'de> serde::Deserialize<'de> for OutOfRangeExemplar {
    fn deserialize<D: serde::Deserializer<'de>>(de: D) -> Result<Self, D::Error> {
        #[derive(serde::Deserialize)]
        struct Owned {
            part: Option<usize>,
            row: usize,
            axis: String,
            value: f64,
        }
        let value = Owned::deserialize(de)?;
        let axis = match value.axis.as_str() {
            "lon" => "lon",
            "lat" => "lat",
            "x" => "x",
            "y" => "y",
            _ => return Err(serde::de::Error::custom("unknown coordinate axis")),
        };
        Ok(Self {
            part: value.part,
            row: value.row,
            axis,
            value: value.value,
        })
    }
}

/// At most this many out-of-range exemplars are kept (#553): enough to show
/// a pattern (e.g. "every offender near +180°") without holding a growing
/// `Vec` for a run where millions of features are out of range.
pub(super) const OUT_OF_RANGE_EXEMPLAR_CAP: usize = 3;

/// Which of a bbox's four coordinates trips [`bbox_out_of_crs_range`] worst,
/// and its value (#553). Picks the largest excess so a feature that is only
/// slightly over one edge but wildly over another reports the edge that
/// actually explains the loss.
///
/// Only called on a bbox [`bbox_out_of_crs_range`] already confirmed is out
/// of range, so a candidate is always found; the fallback exists only to
/// keep the function total.
fn out_of_range_coordinate(bbox: &[f64; 4], crs: Crs) -> (&'static str, f64) {
    let r = crs_coordinate_range(crs);
    let (lon, lat) = match crs {
        Crs::Epsg4326 => ("lon", "lat"),
        Crs::Epsg3857 => ("x", "y"),
    };
    let max_x = wrapped_max_x(&r);
    let candidates = [
        (lon, bbox[0], (-max_x) - bbox[0]),
        (lon, bbox[2], bbox[2] - max_x),
        (lat, bbox[1], (-r.max_y) - bbox[1]),
        (lat, bbox[3], bbox[3] - r.max_y),
    ];
    candidates
        .into_iter()
        .filter(|&(_, _, excess)| excess > 0.0)
        .max_by(|a, b| a.2.total_cmp(&b.2))
        .map(|(axis, value, _)| (axis, value))
        .unwrap_or((lon, bbox[0]))
}

/// Share of the input that must be lost before a conversion is a failure
/// rather than a warning (#429, review S2-1). Exactly 100% let a million-row
/// wrong-CRS file sail through on a dozen `POINT(0 0)` placeholder rows.
pub(super) const ALL_LOST_PERCENT: usize = 99;

/// One-pass pass-1 bbox tallies: #188 antimeridian suspects plus the #429
/// losses. Fused into a single traversal of the feature list (review S3b).
#[derive(Debug, Default, Clone, PartialEq)]
pub(super) struct BboxTallies {
    /// Features whose bbox spans more than 180° of longitude (#188).
    pub antimeridian_suspect: usize,
    /// Features outside their CRS's coordinate range (#429).
    pub out_of_range: usize,
    /// Features valid for the CRS but outside the Web Mercator tiling
    /// domain (#429, review S1-3). Disjoint from `out_of_range`.
    pub unprojectable: usize,
    /// Largest `|coordinate|` among the out-of-range features, for the
    /// magnitude-gated diagnosis.
    pub max_abs_out_of_range: f64,
    /// The first [`OUT_OF_RANGE_EXEMPLAR_CAP`] out-of-range features' rows
    /// and offending coordinates (#553).
    pub out_of_range_exemplars: Vec<OutOfRangeExemplar>,
    /// Features past ±180° longitude but within one wrap, which the export
    /// draws wrapped (#644). Disjoint from the losses and outside
    /// [`Self::lost`]: wrapped data is valid input.
    pub wrapped: usize,
    /// The first [`OUT_OF_RANGE_EXEMPLAR_CAP`] wrapped features' rows and
    /// the coordinate past the edge.
    pub wrapped_exemplars: Vec<OutOfRangeExemplar>,
    /// #768: [`RowOrder::ratio`] over the scan; `None` when it cannot tell.
    pub row_order: Option<f64>,
}
impl BboxTallies {
    pub(super) fn record(
        &self,
        total: usize,
        crs: Crs,
        diagnostics: &crate::diagnostics::Diagnostics,
    ) {
        use crate::diagnostics::{Diagnostic, RangeContext};
        let context = Some(RangeContext {
            total,
            crs,
            max_abs: self.max_abs_out_of_range,
        });
        diagnostics.once(Diagnostic::AntimeridianSuspect {
            count: self.antimeridian_suspect,
        });
        diagnostics.once(Diagnostic::OutOfRange {
            count: self.out_of_range,
            exemplars: self.out_of_range_exemplars.clone(),
            context,
        });
        diagnostics.once(Diagnostic::Unprojectable {
            count: self.unprojectable,
            context,
        });
        diagnostics.once(Diagnostic::Wrapped {
            exemplars: self.wrapped_exemplars.clone(),
            count: self.wrapped,
            context,
        });
    }
}

impl BboxTallies {
    /// Features that cannot be tiled at all, by either cause.
    pub(super) fn lost(&self) -> usize {
        self.out_of_range + self.unprojectable
    }
}

/// The message body of [`ConvertError::AllFeaturesOutOfRange`]: how much was
/// lost, to which cause, and what to do about it.
fn all_lost_message(
    crs: &Crs,
    out_of_range: &usize,
    unprojectable: &usize,
    total: &usize,
    max_abs: &f64,
) -> String {
    let (out_of_range, unprojectable, total) = (*out_of_range, *unprojectable, *total);
    let lost = out_of_range + unprojectable;
    let pct = if total == 0 {
        0.0
    } else {
        lost as f64 / total as f64 * 100.0
    };
    let range = crs_coordinate_range(*crs);
    let mut causes = Vec::new();
    if out_of_range > 0 {
        causes.push(format!(
            "{out_of_range} reach beyond the {} coordinate range ({})",
            range.label, range.text
        ));
    }
    if unprojectable > 0 {
        causes.push(format!(
            "{unprojectable} have valid coordinates but lie outside the Web Mercator tiling \
             domain (|lat| > 85.05°)"
        ));
    }
    format!(
        "nothing left to tile: {lost} of {total} feature(s) ({pct:.1}%) cannot be tiled — {}.{}",
        causes.join("; "),
        reprojection_advice(*crs, *max_abs)
    )
}

/// Build the ≥99%-lost failure for a pass-1 tally, or `None` when the
/// conversion still has something to tile (#429, review S2-1).
pub(super) fn all_lost_error(t: &BboxTallies, total: usize, crs: Crs) -> Option<ConvertError> {
    let lost = t.lost();
    if lost == 0 || total == 0 || lost * 100 < total * ALL_LOST_PERCENT {
        return None;
    }
    Some(ConvertError::AllFeaturesOutOfRange {
        crs,
        out_of_range: t.out_of_range,
        unprojectable: t.unprojectable,
        total,
        max_abs: t.max_abs_out_of_range,
    })
}

/// Streaming accumulator for the pass-1 bbox tallies: #188 antimeridian
/// suspects plus the #429 losses, folded one kept feature at a time as the
/// scan produces it.
///
/// Before #543 this was `tally_feature_bboxes`, one serial pass over the
/// retained `Vec<AssignFeature>` after the scan. The pass-1 table is now
/// column-major and keeps only what assignment needs
/// ([`super::assign::FeatureTable`]) — the raw `[f64; 4]` bbox is gone by
/// then, so the tally moved to where the bbox still exists. Same predicates,
/// same warnings, same all-lost verdict; only the traversal changed.
#[derive(Debug, Default, Clone, PartialEq)]
pub(super) struct BboxTally {
    antimeridian_suspect: usize,
    out_of_range: usize,
    unprojectable: usize,
    max_abs_out_of_range: f64,
    /// `(feature index, axis, value)` for the first
    /// [`OUT_OF_RANGE_EXEMPLAR_CAP`] out-of-range features. The index is
    /// resolved to a `(part, file row)` pair by [`BboxTally::finish`], once,
    /// at the end of the scan — the row locator is not available (nor
    /// thread-safe to call) inside a scan task.
    exemplars: Vec<(usize, &'static str, f64)>,
    /// Features past ±180° but within the wrap (#644).
    wrapped: usize,
    /// `(feature index, axis, value)` for the first
    /// [`OUT_OF_RANGE_EXEMPLAR_CAP`] wrapped features, resolved like
    /// `exemplars`.
    wrapped_exemplars: Vec<(usize, &'static str, f64)>,
    /// #768: how far apart consecutive rows lie.
    pub(super) order: RowOrder,
}

/// #768: the spacing of consecutive rows, folded during the pass-1 scan. Its
/// [`Self::ratio`] is the mean distance between consecutive bbox centres
/// over `sqrt(extent area / rows)`, the spacing of evenly spread rows: near
/// 1 or below for spatially sorted input, far above it when rows jump.
/// The mean, not the median: id-ordered rows are mostly neighbours, and it
/// is their jumps that skew the size valves.
#[derive(Debug, Default, Clone, PartialEq)]
pub(super) struct RowOrder {
    /// The previous kept row's centre in this chunk; chunks scan in
    /// parallel, so no gap spans two of them.
    prev: Option<[f64; 2]>,
    pub(super) gap_sum: f64,
    pub(super) gaps: usize,
    /// The union of the kept bboxes.
    extent: Option<[f64; 4]>,
}

impl RowOrder {
    fn observe(&mut self, b: &[f64; 4]) {
        let c = [(b[0] + b[2]) / 2.0, (b[1] + b[3]) / 2.0];
        if let Some(p) = self.prev {
            self.gap_sum += (c[0] - p[0]).hypot(c[1] - p[1]);
            self.gaps += 1;
        }
        self.prev = Some(c);
        self.grow(b);
    }

    fn grow(&mut self, b: &[f64; 4]) {
        self.extent = Some(self.extent.map_or(*b, |e| {
            [
                e[0].min(b[0]),
                e[1].min(b[1]),
                e[2].max(b[2]),
                e[3].max(b[3]),
            ]
        }));
    }

    fn merge(&mut self, other: &Self) {
        self.gap_sum += other.gap_sum;
        self.gaps += other.gaps;
        if let Some(e) = &other.extent {
            self.grow(e);
        }
    }

    /// `None` with too few gaps or an extent with no area.
    fn ratio(&self, rows: usize) -> Option<f64> {
        let e = self.extent?;
        let area = (e[2] - e[0]) * (e[3] - e[1]);
        (self.gaps >= MIN_ROW_ORDER_GAPS && area > 0.0 && area.is_finite())
            .then(|| self.gap_sum / self.gaps as f64 / (area / rows as f64).sqrt())
    }
}

impl BboxTally {
    /// Fold one kept feature's bbox in. Called **while the bbox is in hand**,
    /// during the scan (#543): the pass-1 feature table no longer retains
    /// bboxes, so there is nothing to make a second pass over afterwards.
    /// `bbox` is in the input's own units, which the ranges and exemplars
    /// speak; `mercator` is the same box as convert uses it.
    pub(super) fn observe(&mut self, bbox: &[f64; 4], mercator: &[f64; 4], crs: Crs, index: usize) {
        self.order.observe(mercator);
        if bbox_antimeridian_suspect(bbox, crs) {
            self.antimeridian_suspect += 1;
        }
        if bbox_out_of_crs_range(bbox, crs) {
            self.out_of_range += 1;
            self.max_abs_out_of_range = self.max_abs_out_of_range.max(bbox_max_abs(bbox));
            if self.exemplars.len() < OUT_OF_RANGE_EXEMPLAR_CAP {
                let (axis, value) = out_of_range_coordinate(bbox, crs);
                self.exemplars.push((index, axis, value));
            }
        } else if bbox_unprojectable(bbox, crs) {
            self.unprojectable += 1;
        } else if bbox_wraps(bbox, crs) {
            self.wrapped += 1;
            if self.wrapped_exemplars.len() < OUT_OF_RANGE_EXEMPLAR_CAP {
                let (axis, value) = wrapped_coordinate(bbox, crs);
                self.wrapped_exemplars.push((index, axis, value));
            }
        }
    }

    /// Merge a chunk's tally, rebasing its chunk-local exemplar indices by
    /// `index_base`. Counts are sums and the magnitude is a max, so those are
    /// order-independent; the exemplars are not, so callers must merge **in
    /// ascending chunk order** to keep "the first N out-of-range features"
    /// meaning what it did when one serial pass collected them.
    pub(super) fn merge(&mut self, other: &BboxTally, index_base: usize) {
        self.antimeridian_suspect += other.antimeridian_suspect;
        self.out_of_range += other.out_of_range;
        self.unprojectable += other.unprojectable;
        self.max_abs_out_of_range = self.max_abs_out_of_range.max(other.max_abs_out_of_range);
        self.wrapped += other.wrapped;
        self.order.merge(&other.order);
        for (mine, theirs) in [
            (&mut self.exemplars, &other.exemplars),
            (&mut self.wrapped_exemplars, &other.wrapped_exemplars),
        ] {
            let room = OUT_OF_RANGE_EXEMPLAR_CAP.saturating_sub(mine.len());
            mine.extend(
                theirs
                    .iter()
                    .take(room)
                    .map(|&(index, axis, value)| (index + index_base, axis, value)),
            );
        }
    }

    /// Resolve the exemplars, emit the aggregate warnings, and fail when all
    /// but a sliver of the input cannot be tiled (#188, #429).
    ///
    /// `locate` turns a feature's index (its position in the pruned read
    /// stream) into the `(part, file row)` an exemplar names (#553); it is
    /// called at most twice [`OUT_OF_RANGE_EXEMPLAR_CAP`] times (out-of-range
    /// and wrapped exemplars). Wrapped features (#644) get one `log::info!`
    /// and never count toward the all-lost failure.
    ///
    /// DIVERGENCE FROM THE TICKET'S WORDING: the all-lost check fires at the
    /// end of pass 1 rather than "at the end of convert". Pass 1 already knows
    /// the answer, and failing here costs no second pass and leaves no
    /// half-written overview behind (see `context/ARCHITECTURE.md`).
    pub(super) fn finish(
        self,
        total: usize,
        crs: Crs,
        locate: &dyn Fn(usize) -> (Option<usize>, usize),
    ) -> Result<BboxTallies, ConvertError> {
        let resolve = |exemplars: Vec<(usize, &'static str, f64)>| -> Vec<OutOfRangeExemplar> {
            exemplars
                .into_iter()
                .map(|(index, axis, value)| {
                    let (part, row) = locate(index);
                    OutOfRangeExemplar {
                        part,
                        row,
                        axis,
                        value,
                    }
                })
                .collect()
        };
        let t = BboxTallies {
            antimeridian_suspect: self.antimeridian_suspect,
            out_of_range: self.out_of_range,
            unprojectable: self.unprojectable,
            max_abs_out_of_range: self.max_abs_out_of_range,
            out_of_range_exemplars: resolve(self.exemplars),
            wrapped: self.wrapped,
            wrapped_exemplars: resolve(self.wrapped_exemplars),
            row_order: self.order.ratio(total),
        };
        match all_lost_error(&t, total, crs) {
            Some(e) => Err(e),
            None => Ok(t),
        }
    }
}

/// Object-size threshold above which a *full-file* remote convert emits the
/// #267 download-first nudge. Below ~1 GiB the local spill footprint and the
/// second-pass disk read are cheap enough not to warrant a warning.
pub(super) const FULL_FILE_REMOTE_WARN_BYTES: u64 = 1 << 30;

/// #267 decision + message (pure, so it is unit-testable without capturing
/// logs). Returns the one-line nudge to emit, or `None` to stay quiet.
///
/// Fires only for a *whole-file* remote convert of a large object: the disk
/// spill (#219) already bounds network traffic to ≈1× the object, but a
/// full-file remote convert still stages ≈the object's bytes under `$TMPDIR`
/// and re-reads them from disk on the second pass. For a region of interest,
/// `--bbox` fetches only the covering row groups and skips the spill entirely,
/// so we point the user there (or to a download-first workflow). Stays quiet
/// for local inputs (OS page cache), for effective bbox extracts (fewer row
/// groups read than the file holds), and for objects below the threshold.
pub(super) fn full_file_remote_warning(
    remote_parts: usize,
    row_groups_read: usize,
    row_groups_total: usize,
    object_size: u64,
) -> Option<String> {
    if remote_parts == 0
        || row_groups_read < row_groups_total
        || object_size < FULL_FILE_REMOTE_WARN_BYTES
    {
        return None;
    }
    let gib = object_size as f64 / (1024.0 * 1024.0 * 1024.0);
    // Multi-partition sources (v0.7) sum object_size over their remote
    // parts, so name the part count: 20 × 600 MB partitions trip the same
    // ≥1 GiB total-transfer threshold as one 12 GiB object.
    let what = if remote_parts > 1 {
        format!("{remote_parts} remote partitions totalling {gib:.1} GiB")
    } else {
        format!("a {gib:.1} GiB object")
    };
    Some(format!(
        "full-file remote convert of {what}: the input is fetched once over \
         the network (≈1× — the local spill keeps later passes off the network, \
         #219) and staged under $TMPDIR. For a region of interest pass --bbox to \
         fetch only the covering row groups (and skip the spill); otherwise \
         downloading first (e.g. `aws s3 cp`) and converting locally avoids the \
         second-pass disk read. Point --spill-dir (or $TMPDIR) at fast local disk \
         with room for it, not a small tmpfs.",
    ))
}

/// Emit the #267 nudge for a full-file remote convert, if warranted. Thin
/// logging wrapper over [`full_file_remote_warning`] (for a multi source,
/// `object_size` is summed over the remote parts and the part count is
/// named in the message).
pub(super) fn warn_full_file_remote(
    source: &ConvertSource,
    row_groups_read: usize,
    row_groups_total: usize,
    diagnostics: &crate::diagnostics::Diagnostics,
) {
    let object_size = source.fetch_stats().map_or(0, |s| s.object_size);
    let remote_parts = source.parts().iter().filter(|p| p.is_remote()).count();
    if let Some(msg) =
        full_file_remote_warning(remote_parts, row_groups_read, row_groups_total, object_size)
    {
        diagnostics.warn(msg);
    }
}

/// Bytes the pass-1 feature table ([`FeatureTable`]) costs per input row,
/// resident from pass 1's scan through the level assignment (#543 — see
/// [`super::stream`]'s module doc for the phase this spans).
///
/// Equal to [`FeatureTable::MAX_BYTES_PER_ROW`], pinned by the
/// `pass1_bytes_per_row_matches_the_feature_table` test below (which reads it
/// back off the allocated capacity of a table filled the way the streaming
/// engine fills one): `index` (8 bytes) + `center_x` + `center_y` + `diag_sq`
/// (8 each) + `kind` (1) + `sort_key` (8) + `entry_level` (1). It is the
/// **worst case** on purpose: the last two columns are allocated only when the
/// job actually has a sort key (`--sort-key`/`--class-rank`, or a ranking
/// auto-detected from the schema) or an entry-zoom ladder (`--entry-zoom`), so
/// a convert with neither carries 33 B/row and one with only a sort key 41 —
/// but a preflight that under-estimates is worse than useless, so this warns
/// against the figure a job *could* reach.
///
/// #543 item 2 cut this from 64. The array-of-`AssignFeature` table it
/// replaced stored the raw `[f64; 4]` bbox (assignment wants only its center
/// and squared diagonal), paid 16 bytes for an `Option<f64>` sort key (`f64`
/// has no spare bit pattern to steal a niche from, so the discriminant cost a
/// full 8-byte-aligned word) and 2 for an `Option<u8>`, and then rounded the
/// whole struct up to a 64-byte, 8-byte-aligned record. Columns pay no
/// per-row padding, sentinels replace both discriminants, and the two derived
/// geometry values are computed once at scan time instead of on every level's
/// pass. Every assignment is bit-identical; see [`FeatureTable`] for the
/// precision argument and for what was deliberately left at `f64`.
///
/// This is a **lower bound** on the scan-time peak, not the whole of it:
/// other per-row vectors coexist with the table during the scan — the
/// ranking-key candidates (`explicit_keys` / `confidence_keys`, 16 B/row
/// each while live), accumulate-column values, entry-zoom ladder values,
/// polygon areas (#384) and the coalesce line geometries — sized by which
/// options are on. Cross-check against the #543 field incident: a 1.58B-row
/// coarse job logged `[rss] pass1 scan: 96836 MiB` right after the pass-1
/// scan (the OOM kill came later, during the winner-grid wave build):
/// `96,836 MiB × 1,048,576 B/MiB ÷ 1,580,000,000 rows ≈ 64.3 B/row`, i.e.
/// the table dominated there, but the whole job needed well over 2× that —
/// see [`PASS1_RECOMMENDED_FACTOR`]. That same table is 61.8 GiB at today's
/// 42 B/row (48.5 GiB carrying neither optional column): 32–46 GiB less.
///
/// **Line coalescing is not in this estimate** (nor in the ×
/// [`PASS1_RECOMMENDED_FACTOR`] total): with coalescing on (the default), a
/// line input within the coalescing limits also holds its line geometry
/// in the pass-1 scratch, up to the resolved candidate limit times
/// [`COALESCE_NOMINAL_BYTES_PER_LINE`] modelled (5.12 GB, ≈4.77 GiB at
/// the default ceiling, with higher resident memory). Above 2,000,000 lines
/// or 1.024 GB modelled, the default guard also checks the chain-stage need
/// against the run's memory allowance. A user-set limit or `--profile speed`
/// skips that check. The chain stage can peak at a large multiple of the
/// retained geometry (#570). The preflight does not include this: the scratch
/// size depends on the line count and vertex counts, which the footers do
/// not carry, and a row-count-derived upper bound would warn on every small
/// line input. The preflight message prints the sizing calculation;
/// <https://geoparquet-io.github.io/tylertoo/reference/tuning/#memory>
/// explains the remedies.
pub(super) const PASS1_BYTES_PER_ROW: u64 = FeatureTable::MAX_BYTES_PER_ROW;

/// The realistic whole-job need as a multiple of the pass-1 feature-table
/// floor (`rows ×` [`PASS1_BYTES_PER_ROW`]): the table plus the transient
/// per-row scan vectors, the level-assignment winner grids (#306) and pass
/// 2's buffered output. Crossing it warns; it never fails a run.
///
/// The calibration is an **absolute** figure, expressed as a multiple. The
/// #543 incident is the only billion-row evidence there is: 1.58B rows OOM'd
/// at 192 GiB and ran at 360 GiB, which brackets the whole job's need between
/// ≈130 and ≈245 B/row. `2.5 × 64 B/row` = 160 B/row sat inside that bracket
/// and is what the original factor encoded.
///
/// **Re-derived by #543 item 2, because the denominator moved.** Shrinking the
/// feature table takes at least 22 B/row out of the whole-job need (64 → 42;
/// 31 for a job with neither optional column, 64 → 33) and leaves every other
/// term of it untouched — the winner grids, the per-row scan vectors and pass
/// 2's buffers do not care how the table is laid out. Which optional columns
/// the incident job carried is not recorded, so the saving it would see is
/// only known to be in that 22–31 B/row range. Taking the smallest saving
/// gives the largest, i.e. most conservative, *absolute* recommendation:
/// ≈138 B/row (160 − 22). The multiple must RISE to keep saying the same
/// thing: `138 / 42 ≈ 3.3`. Leaving it at 2.5 would have quietly cut the
/// recommendation from 160 to 105 B/row and stopped warning about the very
/// job that motivated the ticket (1.58B rows under 192 GiB:
/// `61.8 GiB × 2.5 = 155 GiB`, which "fits"). At 3.3 that job warns again —
/// `61.8 × 3.3 = 204 GiB` > 192 — and the 360 GiB box that worked still
/// passes quietly, which is the behaviour #543 asked for and the behaviour
/// `pass1_memory_verdict_warns_for_the_field_incident` pins.
///
/// (#565's removal of the density budget's 40 B/feature `Vec<Priority>` is
/// *not* folded in here for the same reason it was not folded in then: it
/// makes the figure more conservative, not less, and moving a number that
/// warns needs a fresh billion-row run, not arithmetic.)
const PASS1_RECOMMENDED_FACTOR: f64 = 3.3;

/// What the #543 preflight prices an input row at: the per-row floor the
/// level assignment path keeps resident, the whole-job multiple over it, and
/// what the floor holds (for the messages).
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Pass1Price {
    pub(super) bytes_per_row: u64,
    /// The part of `bytes_per_row` the path cannot run without. Only this
    /// refuses a run; the rest is an estimate, which only warns.
    pub(super) required_per_row: u64,
    pub(super) factor: f64,
    pub(super) holds: &'static str,
}

impl Pass1Price {
    /// The table path: the pass-1 feature table, × [`PASS1_RECOMMENDED_FACTOR`].
    pub(super) const TABLE: Self = Self {
        bytes_per_row: PASS1_BYTES_PER_ROW,
        required_per_row: PASS1_BYTES_PER_ROW,
        factor: PASS1_RECOMMENDED_FACTOR,
        holds: "the first-pass feature table",
    };

    /// The streamed path (#928) at its per-row floor
    /// (`assign_stream::streamed_bytes_per_row`). The table path's multiple
    /// covers the winner grids and the per-row scan vectors on top of the
    /// table; the streamed path keeps neither, and pass 2's buffers are
    /// bounded by the memory budget rather than by the row count. Its
    /// multiple is headroom only: no billion-row run has calibrated it.
    /// `required_per_row` is its row tables alone.
    pub(super) fn streamed(bytes_per_row: u64, required_per_row: u64) -> Self {
        Self {
            bytes_per_row,
            required_per_row,
            factor: 1.5,
            holds: "the streamed level assignment's row tables and working maps",
        }
    }

    /// The price a [`ConvertError::Pass1MemoryExceeded`] was refused at.
    fn of(streamed: bool, bytes_per_row: u64) -> Self {
        if streamed {
            Self::streamed(bytes_per_row, bytes_per_row)
        } else {
            Self::TABLE
        }
    }

    fn floor(self, rows: u64) -> u64 {
        rows.saturating_mul(self.bytes_per_row)
    }

    /// The whole job's modelled bytes per row: the floor × the multiple.
    pub(super) fn whole_job_per_row(self) -> f64 {
        self.bytes_per_row as f64 * self.factor
    }

    /// The realistic whole-job need: the floor × the multiple.
    fn recommended_total_bytes(self, estimated_bytes: u64) -> u64 {
        (estimated_bytes as f64 * self.factor) as u64
    }
}

/// Escape hatch (#543): downgrades the pass-1 memory-floor hard error to a
/// warning, for setups where the estimate or the probe is known to be wrong
/// for this box. On for `1`, `true`, `yes` or `on` (trimmed,
/// case-insensitive); anything else — including empty, `0` and `false` —
/// leaves the check on.
pub(crate) const SKIP_MEMORY_PREFLIGHT_ENV: &str = "TYLERTOO_SKIP_MEMORY_PREFLIGHT";

fn env_flag_enabled(value: &str) -> bool {
    matches!(
        value.trim().to_ascii_lowercase().as_str(),
        "1" | "true" | "yes" | "on"
    )
}

/// Sizing-guidance doc named in both the warning and the hard error.
pub(crate) const MEMORY_SIZING_DOC: &str =
    "https://geoparquet-io.github.io/tylertoo/reference/tuning/#memory";

/// What the #543 preflight concluded, for the `TYLERTOO_PROFILE_JSON` record
/// (#626 item 4).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum Pass1MemoryOutcome {
    /// The check never ran: a `--plan` replay builds no feature table, so the
    /// floor it models does not apply.
    #[default]
    NotChecked,
    /// The whole job's modelled need fits under the probed figure.
    Fits,
    /// Warned: the realistic need is over the figure, or the floor is over an
    /// advisory one.
    Warned,
    /// The floor is over a hard limit, but [`SKIP_MEMORY_PREFLIGHT_ENV`]
    /// downgraded the error. A verdict that actually failed the run never
    /// reaches a profile dump — there is no run left to dump.
    ExceededButForced,
}

impl Pass1MemoryOutcome {
    /// How this verdict is spelled in the profile JSON.
    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::NotChecked => "not_checked",
            Self::Fits => "fits",
            Self::Warned => "warned",
            Self::ExceededButForced => "exceeded_but_forced",
        }
    }
}

/// The #543 preflight's verdict plus the numbers behind it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Pass1MemoryReport {
    pub(super) outcome: Pass1MemoryOutcome,
    /// Footer-counted input rows the verdict was formed from.
    pub(super) rows: u64,
    /// `rows × bytes_per_row`.
    pub(super) estimated_bytes: u64,
    /// The per-row price of the level assignment path that runs (#928):
    /// [`PASS1_BYTES_PER_ROW`] on the table path.
    pub(super) bytes_per_row: u64,
    /// The probed figure and which term supplied it; `None` when nothing
    /// could be probed.
    pub(super) limit_bytes: Option<u64>,
    pub(super) limit_source: Option<&'static str>,
}

/// #543 decision (pure). `limit = None` (nothing could be probed, e.g.
/// non-Linux without the override) always fits: a preflight must never turn
/// "unknown" into a wrong failure.
///
/// - `Exceeds` (hard error): the floor alone is over a **hard** cgroup limit
///   and the row count is exact (no per-feature `--bbox`/`--filter`, which can
///   drop most of the footer-counted rows at scan time).
/// - `Warn`: the realistic need (floor × [`PASS1_RECOMMENDED_FACTOR`]) is
///   over the figure — or the floor is over an advisory one.
#[derive(Debug, PartialEq)]
enum Pass1MemoryVerdict {
    Fits,
    Warn {
        estimated_bytes: u64,
        limit: MemoryLimit,
    },
    Exceeds {
        estimated_bytes: u64,
        limit_bytes: u64,
    },
}

fn pass1_memory_verdict(
    price: Pass1Price,
    rows: u64,
    limit: Option<MemoryLimit>,
    per_feature_filter_active: bool,
) -> Pass1MemoryVerdict {
    let Some(limit) = limit else {
        return Pass1MemoryVerdict::Fits;
    };
    let estimated_bytes = price.floor(rows);
    let required_bytes = rows.saturating_mul(price.required_per_row);
    if required_bytes > limit.bytes && limit.source.is_hard() && !per_feature_filter_active {
        Pass1MemoryVerdict::Exceeds {
            estimated_bytes,
            limit_bytes: limit.bytes,
        }
    } else if price.recommended_total_bytes(estimated_bytes) > limit.bytes {
        Pass1MemoryVerdict::Warn {
            estimated_bytes,
            limit,
        }
    } else {
        Pass1MemoryVerdict::Fits
    }
}

/// The #543 warning body (pure, so its wording is unit-testable).
fn pass1_memory_warn_message(
    price: Pass1Price,
    rows: u64,
    estimated_bytes: u64,
    limit: MemoryLimit,
    per_feature_filter_active: bool,
    coalesce_max_level_rows: Option<usize>,
) -> String {
    let floor_over = if estimated_bytes > limit.bytes {
        format!(" Memory for {} alone is over it.", price.holds)
    } else {
        String::new()
    };
    let upper_bound = if per_feature_filter_active {
        " The row count is an upper bound: --bbox or --filter can drop rows during the scan."
    } else {
        " The row count is exact."
    };
    format!(
        "[convert] Memory warning. The recommended total exceeds the limit. \
         The run will continue but may run out of memory.{floor_over}{upper_bound} {}",
        pass1_memory_calculation(price, rows, estimated_bytes, limit, coalesce_max_level_rows),
    )
}

/// Shared arithmetic and remedies for both preflight outcomes. Keep the
/// values unrounded so even a small input's estimate can be checked.
fn pass1_memory_calculation(
    price: Pass1Price,
    rows: u64,
    estimated_bytes: u64,
    limit: MemoryLimit,
    coalesce_max_level_rows: Option<usize>,
) -> String {
    let coalescing = coalesce_max_level_rows.map_or_else(String::new, |ceiling| {
        let bytes = (ceiling as u64).saturating_mul(COALESCE_NOMINAL_BYTES_PER_LINE);
        format!(
            " For line inputs, coalescing is excluded from this estimate and can add up to \
             --coalesce-max-level-rows ({ceiling}) × {COALESCE_NOMINAL_BYTES_PER_LINE} \
             bytes/line = {} of modeled line scratch. Chaining can use more. \
             Use --no-coalesce-lines to turn it off.",
            human_bytes(bytes)
        )
    });
    format!(
        "{rows} rows × {} bytes/row = {} for {}; × {} = {} recommended for the whole job. \
         Limit: {} ({}). Use a bigger machine, or replay with --plan to skip the first \
         pass. Create the plan on a machine with enough memory: a sharded build does not \
         help, because its coarse job runs the same first pass. If the detected limit is \
         wrong, set --memory-limit. Set {SKIP_MEMORY_PREFLIGHT_ENV}=true to downgrade a \
         preflight failure to a warning.{coalescing} See {MEMORY_SIZING_DOC}.",
        price.bytes_per_row,
        human_bytes(estimated_bytes),
        price.holds,
        price.factor,
        human_bytes(price.recommended_total_bytes(estimated_bytes)),
        human_bytes(limit.bytes),
        limit.source.describe(),
    )
}

/// Name the escape hatch only for a scan budget failure. The footer
/// preflight itself uses [`ConvertError::Pass1MemoryExceeded`].
fn skip_preflight_hint(phase: &str) -> String {
    if phase == super::memory::MemoryPhase::Scan.name() {
        format!(" Set {SKIP_MEMORY_PREFLIGHT_ENV}=true to attempt the scan anyway.")
    } else {
        String::new()
    }
}

/// The message body of [`ConvertError::Pass1MemoryExceeded`].
fn pass1_memory_floor_message(
    price: Pass1Price,
    rows: u64,
    estimated_bytes: u64,
    limit_bytes: u64,
    coalesce_max_level_rows: Option<usize>,
) -> String {
    format!(
        "Memory preflight failed. The row count is exact. Memory for {} alone \
         exceeds the hard cgroup limit, so this run cannot fit. {}",
        price.holds,
        pass1_memory_calculation(
            price,
            rows,
            estimated_bytes,
            MemoryLimit {
                bytes: limit_bytes,
                source: MemoryLimitSource::CgroupMax,
            },
            coalesce_max_level_rows
        ),
    )
}

/// Render the preflight advice for frontend documentation checks.
#[doc(hidden)]
pub fn pass1_memory_messages_for_docs() -> [String; 2] {
    let rows = 1_000;
    let estimated_bytes = super::memory::MemoryBudget::with_available(None).estimate(
        super::memory::MemoryPhase::Scan,
        rows,
        None,
    );
    let limit = MemoryLimit {
        bytes: 1,
        source: MemoryLimitSource::CgroupMax,
    };
    [
        pass1_memory_warn_message(
            Pass1Price::TABLE,
            rows,
            estimated_bytes,
            limit,
            true,
            Some(DEFAULT_COALESCE_MAX_LEVEL_ROWS),
        ),
        pass1_memory_floor_message(
            Pass1Price::TABLE,
            rows,
            estimated_bytes,
            limit.bytes,
            Some(DEFAULT_COALESCE_MAX_LEVEL_ROWS),
        ),
    ]
}

/// #543 preflight: warn or fail fast when the pass-1 feature table (and the
/// job around it) cannot fit. Everything is a parameter so tests never read
/// the environment or a real probe; production passes
/// [`super::pipeline::probe_preflight_memory_limit`] and
/// [`skip_memory_preflight_from_env`] through the shared preflight.
///
/// Returns the verdict on the paths that survive it (#626 item 4): the
/// streaming driver carries it into the `TYLERTOO_PROFILE_JSON` dump, so a job
/// that was warned about and then OOM-killed anyway leaves the warning in the
/// machine-readable record and not only in a log nobody kept.
pub(super) fn preflight_pass1_memory(
    price: Pass1Price,
    rows: u64,
    limit: Option<MemoryLimit>,
    skip_on_exceed: bool,
    per_feature_filter_active: bool,
    coalesce_max_level_rows: Option<usize>,
    diagnostics: &crate::diagnostics::Diagnostics,
) -> Result<Pass1MemoryReport, ConvertError> {
    let report = |outcome, estimated_bytes| Pass1MemoryReport {
        outcome,
        rows,
        estimated_bytes,
        bytes_per_row: price.bytes_per_row,
        limit_bytes: limit.map(|l| l.bytes),
        limit_source: limit.map(|l| l.source.describe()),
    };
    match pass1_memory_verdict(price, rows, limit, per_feature_filter_active) {
        Pass1MemoryVerdict::Fits => Ok(report(Pass1MemoryOutcome::Fits, price.floor(rows))),
        Pass1MemoryVerdict::Warn {
            estimated_bytes,
            limit,
        } => {
            diagnostics.warn(pass1_memory_warn_message(
                price,
                rows,
                estimated_bytes,
                limit,
                per_feature_filter_active,
                coalesce_max_level_rows,
            ));
            Ok(report(Pass1MemoryOutcome::Warned, estimated_bytes))
        }
        Pass1MemoryVerdict::Exceeds {
            estimated_bytes,
            limit_bytes,
        } => {
            if skip_on_exceed {
                diagnostics.warn(format!(
                    "[convert] {SKIP_MEMORY_PREFLIGHT_ENV} set: downgrading the memory \
                     preflight failure to a warning. {}",
                    pass1_memory_floor_message(
                        price,
                        rows,
                        estimated_bytes,
                        limit_bytes,
                        coalesce_max_level_rows
                    ),
                ));
                Ok(report(
                    Pass1MemoryOutcome::ExceededButForced,
                    estimated_bytes,
                ))
            } else {
                Err(ConvertError::Pass1MemoryExceeded {
                    rows,
                    estimated_bytes,
                    bytes_per_row: price.bytes_per_row,
                    streamed: price != Pass1Price::TABLE,
                    limit_bytes,
                    coalesce_max_level_rows,
                })
            }
        }
    }
}

/// Whether [`SKIP_MEMORY_PREFLIGHT_ENV`] is set to an "on" value.
pub(super) fn skip_memory_preflight_from_env() -> bool {
    std::env::var(SKIP_MEMORY_PREFLIGHT_ENV).is_ok_and(|v| env_flag_enabled(&v))
}

/// Whether a decoded geometry can participate in level assignment: it must
/// carry at least one coordinate and every coordinate must be finite.
///
/// Rows failing this check (alongside null-geometry rows) are **skipped with
/// a warning** rather than converted: an empty geometry has no location to
/// thin against, and a NaN/infinite coordinate would silently collapse into
/// grid cell `(0, 0)` (H4 hostile-input hardening).
#[cfg(test)]
pub(super) fn usable_geometry(g: &Geometry<f64>) -> bool {
    use geo::coords_iter::CoordsIter;
    let mut any = false;
    for c in g.coords_iter() {
        if !c.x.is_finite() || !c.y.is_finite() {
            return false;
        }
        any = true;
    }
    any
}

/// Map a geometry to the [`FeatureKind`] used for thinning / visibility.
pub(super) fn feature_kind(g: &Geometry<f64>) -> FeatureKind {
    match g {
        Geometry::Point(_) | Geometry::MultiPoint(_) => FeatureKind::Point,
        Geometry::LineString(_) | Geometry::MultiLineString(_) | Geometry::Line(_) => {
            FeatureKind::Line
        }
        _ => FeatureKind::Polygon,
    }
}

/// Accumulator for [`scan_feature`]: min/max over the bounding-rect coord set
/// plus a finiteness/non-empty tally over *all* coords.
#[derive(Debug)]
struct FeatureScan {
    min_x: f64,
    min_y: f64,
    max_x: f64,
    max_y: f64,
    /// A bounding-rect coord was seen (exterior of polygons; every coord of
    /// other kinds). When false the bbox is undefined ([`geometry_bbox`] → 0s).
    bbox_seen: bool,
    /// Any coord at all was seen (matches `usable_geometry`'s non-empty test).
    any_coord: bool,
    /// Every coord seen so far is finite (matches `usable_geometry`).
    finite: bool,
}

impl FeatureScan {
    fn new() -> Self {
        FeatureScan {
            min_x: f64::INFINITY,
            min_y: f64::INFINITY,
            max_x: f64::NEG_INFINITY,
            max_y: f64::NEG_INFINITY,
            bbox_seen: false,
            any_coord: false,
            finite: true,
        }
    }

    /// A coord that counts for BOTH the bounding box and the finiteness tally
    /// (i.e. a coord `bounding_rect` would include: points, line vertices,
    /// polygon *exterior* rings).
    #[inline]
    fn note_bbox(&mut self, x: f64, y: f64) {
        self.any_coord = true;
        if !x.is_finite() || !y.is_finite() {
            self.finite = false;
            return;
        }
        self.bbox_seen = true;
        if x < self.min_x {
            self.min_x = x;
        }
        if y < self.min_y {
            self.min_y = y;
        }
        if x > self.max_x {
            self.max_x = x;
        }
        if y > self.max_y {
            self.max_y = y;
        }
    }

    /// A coord that counts for finiteness/non-empty only, NOT the bbox —
    /// polygon *interior* rings, which `bounding_rect` ignores but
    /// `usable_geometry` (via `coords_iter`) includes.
    #[inline]
    fn note_finite_only(&mut self, x: f64, y: f64) {
        self.any_coord = true;
        if !x.is_finite() || !y.is_finite() {
            self.finite = false;
        }
    }

    fn bbox(&self) -> [f64; 4] {
        if self.bbox_seen {
            [self.min_x, self.min_y, self.max_x, self.max_y]
        } else {
            // Matches `geometry_bbox` when `bounding_rect` is `None`.
            [0.0, 0.0, 0.0, 0.0]
        }
    }
}

/// Walk `g` into `scan`, distinguishing bbox-contributing coords (exterior
/// rings) from finiteness-only coords (polygon interiors), recursing through
/// geometry collections. Mirrors `bounding_rect`'s coord set and
/// `coords_iter`'s coord set exactly.
fn scan_geometry_into(g: &Geometry<f64>, scan: &mut FeatureScan) {
    use geo::coords_iter::CoordsIter;
    let scan_polygon = |poly: &geo::Polygon<f64>, scan: &mut FeatureScan| {
        for c in poly.exterior().coords_iter() {
            scan.note_bbox(c.x, c.y);
        }
        for ring in poly.interiors() {
            for c in ring.coords_iter() {
                scan.note_finite_only(c.x, c.y);
            }
        }
    };
    match g {
        Geometry::Polygon(poly) => scan_polygon(poly, scan),
        Geometry::MultiPolygon(mp) => {
            for poly in &mp.0 {
                scan_polygon(poly, scan);
            }
        }
        Geometry::GeometryCollection(gc) => {
            for child in &gc.0 {
                scan_geometry_into(child, scan);
            }
        }
        // Every other kind's `bounding_rect` set == its `coords_iter` set.
        other => {
            for c in other.coords_iter() {
                scan.note_bbox(c.x, c.y);
            }
        }
    }
}

/// Fused single-traversal replacement for `usable_geometry`, `geometry_bbox`
/// and `feature_kind` (#274). The streaming pass-1 scan now runs
/// [`scan_feature_traits`] instead, which must return exactly what this does
/// on the converted geometry (#650).
///
/// Returns `None` for a geometry `usable_geometry` would reject (empty or any
/// non-finite coord), otherwise `(feature_kind(g), geometry_bbox(g))`. It is
/// byte-equivalent to calling those three functions in sequence — the bbox is
/// exterior-only for polygons, finiteness spans all coords — but walks the
/// decoded geometry once instead of twice (`usable_geometry` iterated every
/// coord, then `bounding_rect` iterated the exterior again). The
/// `scan_feature_matches_components` proptest pins the equivalence.
pub(crate) fn scan_feature(g: &Geometry<f64>) -> Option<(FeatureKind, [f64; 4])> {
    let mut scan = FeatureScan::new();
    scan_geometry_into(g, &mut scan);
    if !scan.finite || !scan.any_coord {
        return None;
    }
    Some((feature_kind(g), scan.bbox()))
}

/// [`scan_feature`] over any `geo_traits` geometry, read where it lies (#650):
/// pass 1 runs it on the GeoArrow scalar, so a WKB row is scanned straight
/// from its bytes instead of being copied into an owned `geo::Geometry` first.
///
/// It returns, bit for bit, what `g.try_to_geometry().and_then(|g|
/// scan_feature(&g))` returns. Three things keep that true:
///
/// - `try_to_geometry` gives `None` when an empty point sits anywhere in the
///   geometry: on its own, in a MultiPoint, or in a GeometryCollection. The
///   walk returns `None` at the same points.
/// - Coordinates are visited in the order the converted geometry would hold
///   them, and [`FeatureScan`] compares strictly, so the `-0.0`/`+0.0` that
///   min and max keep is the same.
/// - `Polygon::new` closes each ring by appending a copy of its first
///   coordinate. A copy cannot move a strict min or max or change
///   finiteness, so the walk does not visit it.
///
/// `Rect`, `Triangle` and `Line` go through the conversion: `Rect::new`
/// reorders its corners, and no GeoArrow array that pass 1 reads produces
/// any of the three.
pub(crate) fn scan_feature_traits<G: GeometryTrait<T = f64>>(
    g: &G,
) -> Option<(FeatureKind, [f64; 4])> {
    // `feature_kind`'s mapping, on the top-level type.
    let kind = match g.as_type() {
        TraitGeometryType::Point(_) | TraitGeometryType::MultiPoint(_) => FeatureKind::Point,
        TraitGeometryType::LineString(_) | TraitGeometryType::MultiLineString(_) => {
            FeatureKind::Line
        }
        TraitGeometryType::Polygon(_)
        | TraitGeometryType::MultiPolygon(_)
        | TraitGeometryType::GeometryCollection(_) => FeatureKind::Polygon,
        TraitGeometryType::Rect(_)
        | TraitGeometryType::Triangle(_)
        | TraitGeometryType::Line(_) => {
            return g.try_to_geometry().and_then(|g| scan_feature(&g));
        }
    };
    let mut scan = FeatureScan::new();
    scan_traits_into(g, &mut scan)?;
    if !scan.finite || !scan.any_coord {
        return None;
    }
    Some((kind, scan.bbox()))
}

/// [`scan_geometry_into`] over `geo_traits`. `None` means an empty point was
/// found, so `try_to_geometry` would have given no geometry at all.
fn scan_traits_into<G: GeometryTrait<T = f64>>(g: &G, scan: &mut FeatureScan) -> Option<()> {
    fn line<L: LineStringTrait<T = f64>>(ls: &L, scan: &mut FeatureScan) {
        for c in ls.coords() {
            scan.note_bbox(c.x(), c.y());
        }
    }
    fn polygon<P: PolygonTrait<T = f64>>(p: &P, scan: &mut FeatureScan) {
        if let Some(ext) = p.exterior() {
            line(&ext, scan);
        }
        for ring in p.interiors() {
            for c in ring.coords() {
                scan.note_finite_only(c.x(), c.y());
            }
        }
    }
    match g.as_type() {
        TraitGeometryType::Point(p) => {
            let c = p.coord()?;
            scan.note_bbox(c.x(), c.y());
        }
        TraitGeometryType::MultiPoint(mp) => {
            for p in mp.points() {
                let c = p.coord()?;
                scan.note_bbox(c.x(), c.y());
            }
        }
        TraitGeometryType::LineString(ls) => line(ls, scan),
        TraitGeometryType::MultiLineString(ml) => {
            for ls in ml.line_strings() {
                line(&ls, scan);
            }
        }
        TraitGeometryType::Polygon(p) => polygon(p, scan),
        TraitGeometryType::MultiPolygon(mp) => {
            for p in mp.polygons() {
                polygon(&p, scan);
            }
        }
        TraitGeometryType::GeometryCollection(gc) => {
            for child in gc.geometries() {
                scan_traits_into(&child, scan)?;
            }
        }
        TraitGeometryType::Rect(_)
        | TraitGeometryType::Triangle(_)
        | TraitGeometryType::Line(_) => {
            scan_geometry_into(&g.try_to_geometry()?, scan);
        }
    }
    Some(())
}

/// Count coordinates (vertices) in a geometry.
pub(super) fn count_vertices(g: &Geometry<f64>) -> usize {
    use geo::coords_iter::CoordsIter;
    g.coords_count()
}

/// Extract an optional f64 **sort key** per row from a numeric Arrow column:
/// [`extract_numeric_values`] with ±inf filed under "missing key" as well
/// (#428).
///
/// A NaN must never reach the ranking comparator: [`super::assign::Priority`]
/// answers "does not beat" in BOTH directions for one, which is not a strict
/// weak order — the incumbent of a cell then keeps it whatever the keys say
/// (inverting the documented "larger key wins" rule), and `sort_by` is
/// entitled to permute or panic on it, which would break byte-identity
/// between the two engines. Infinities are ordered, but they are nodata in
/// this position just as much as a NaN is, and a rank of "larger than every
/// real value" is not something an attribute column means to say.
///
/// A missing key ranks below every present key (`Priority::beats`: `Some`
/// beats `None`), so a NaN-keyed feature ranks exactly where a null-keyed one
/// does — and, like it, is never dropped.
///
/// The entry-zoom ladder reads its column through here too: a non-finite
/// rung is not a rung. The **accumulate** columns do not — they aggregate
/// rather than rank, so they take [`extract_numeric_values`] and keep ±inf;
/// dropping it there would contradict the canonical level, which carries the
/// source value verbatim.
pub(super) fn extract_sort_keys(col: &dyn Array) -> Vec<Option<f64>> {
    extract_numeric(col, true)
}

/// Extract an optional f64 value per row from a numeric Arrow column.
/// Non-numeric columns, null values and NaNs yield `None`.
///
/// NaN is not a value any comparison can answer — it is how plenty of sources
/// spell nodata in a float column — so it reads as *absent*, the same call
/// the tile-order [`OrderKey`](super::export) makes. ±inf is kept: it is
/// perfectly comparable, so the `--filter` path and the `--accumulate`
/// aggregates that read columns through here neither drop matching rows nor
/// disagree with the canonical level's verbatim value. The ranking family
/// narrows this further; see [`extract_sort_keys`].
pub(super) fn extract_numeric_values(col: &dyn Array) -> Vec<Option<f64>> {
    extract_numeric(col, false)
}

/// Shared body of [`extract_numeric_values`] and [`extract_sort_keys`]: one
/// pass over the column, with `finite_only` choosing how wide the "absent"
/// bucket is (NaN alone, or NaN and ±inf).
fn extract_numeric(col: &dyn Array, finite_only: bool) -> Vec<Option<f64>> {
    use arrow_array::cast::AsArray;
    use arrow_array::types::{
        Float32Type, Float64Type, Int16Type, Int32Type, Int64Type, Int8Type, UInt16Type,
        UInt32Type, UInt64Type, UInt8Type,
    };
    use arrow_schema::DataType;

    let n = col.len();
    macro_rules! collect_prim {
        ($ty:ty) => {{
            let a = col.as_primitive::<$ty>();
            (0..n)
                .map(|i| {
                    if a.is_null(i) {
                        return None;
                    }
                    let v = a.value(i) as f64;
                    // Neither test can fail for the integer types; free
                    // there, and the one place a float column's nodata is
                    // caught.
                    let usable = if finite_only {
                        v.is_finite()
                    } else {
                        !v.is_nan()
                    };
                    usable.then_some(v)
                })
                .collect()
        }};
    }
    match col.data_type() {
        DataType::Int8 => collect_prim!(Int8Type),
        DataType::Int16 => collect_prim!(Int16Type),
        DataType::Int32 => collect_prim!(Int32Type),
        DataType::Int64 => collect_prim!(Int64Type),
        DataType::UInt8 => collect_prim!(UInt8Type),
        DataType::UInt16 => collect_prim!(UInt16Type),
        DataType::UInt32 => collect_prim!(UInt32Type),
        DataType::UInt64 => collect_prim!(UInt64Type),
        DataType::Float32 => collect_prim!(Float32Type),
        DataType::Float64 => collect_prim!(Float64Type),
        _ => vec![None; n],
    }
}

/// The CRS to stamp on the OUTPUT geometry field, as geoarrow extension
/// metadata.
///
/// This is the ONLY thing that tells the overview file what coordinate system
/// its numbers are in: the writer regenerates the file-level `geo` JSON from
/// the schema it is handed, so a geometry field built with
/// `Default::default()` metadata produces an overview with no `crs` key —
/// which GeoParquet *defines* to mean OGC:CRS84 (#519). The overview stores
/// EPSG:3857 whatever the input's CRS (#870), so that is a silent lie: the
/// export reads metres as degrees, every feature falls outside the lon/lat
/// world, and a *successful, empty* archive comes out.
///
/// The result is always PROJJSON, because
/// `geoparquet`'s `DefaultCrsTransform` **silently drops** any other CRS
/// representation on write (it does no conversion). So:
///
/// 1. an input `crs` that is already EPSG:3857 PROJJSON is carried verbatim —
///    from the
///    geometry field's own geoarrow extension metadata (a natively
///    GeoArrow-typed input) or, far more commonly, from the file-level `geo`
///    JSON's `columns[<name>].crs` (a WKB GeoParquet input, whose Arrow
///    geometry field is a plain binary field);
/// 2. anything else gets canonical EPSG:3857 PROJJSON.
///
/// `edges` is deliberately NOT carried: every generalization step (simplify,
/// clip, coalesce, cluster) is planar, so the geometry this writes has planar
/// edges whatever the input declared.
pub(super) fn geometry_field_metadata(
    schema: &Schema,
    geom_idx: usize,
) -> Arc<geoarrow::datatypes::Metadata> {
    use geoarrow::datatypes::{Crs as GeoCrs, Metadata};

    let projjson = declared_projjson(schema, geom_idx)
        .filter(|v| {
            crate::quality::classify_crs_projjson(v) == crate::quality::CrsKind::WebMercator
        })
        .unwrap_or_else(web_mercator_projjson);
    Arc::new(Metadata::new(GeoCrs::from_projjson(projjson), None))
}

/// The CRS the geometry column `index` declares, when it is PROJJSON: in its
/// field's extension metadata, or else in the `geo` key.
fn declared_projjson(schema: &Schema, index: usize) -> Option<serde_json::Value> {
    if let Ok(md) = geoarrow::datatypes::Metadata::try_from(schema.field(index)) {
        if let Some(v @ serde_json::Value::Object(_)) = md.crs().crs_value() {
            return Some(v.clone());
        }
    }
    match geo_column(schema, index)?.get("crs")? {
        o @ serde_json::Value::Object(_) => Some(o.clone()),
        _ => None,
    }
}

/// What the `geo` key says of the column `index`.
fn geo_column(schema: &Schema, index: usize) -> Option<serde_json::Value> {
    // Case-insensitive, like every other reader of this key (#519).
    let (_, json) = schema
        .metadata()
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("geo"))?;
    let geo: serde_json::Value = serde_json::from_str(json).ok()?;
    geo.get("columns")?.get(schema.field(index).name()).cloned()
}

/// The input's columns for a file that keeps its geometries as they are
/// (#840). Often only the `geo` key, or the name, says that a column is one;
/// here each one's field says so. The primary declares `crs`, the one its rows
/// are delivered in: a part of another CRS is reprojected as it is read
/// (#670). Any other geometry is passed through and keeps its own.
pub(super) fn source_geometry_schema(
    schema: &Schema,
    geom_idx: usize,
    crs: Crs,
) -> Result<Schema, ConvertError> {
    use crate::quality::{classify_crs_projjson, CrsKind};

    // GeoParquet takes a column without a CRS for OGC:CRS84.
    let (kind, canonical) = match crs {
        Crs::Epsg4326 => (CrsKind::Wgs84, None),
        Crs::Epsg3857 => (CrsKind::WebMercator, Some(web_mercator_projjson())),
    };
    let projjson = declared_projjson(schema, geom_idx)
        .filter(|v| classify_crs_projjson(v) == kind)
        .or(canonical);
    let fields = schema.fields().iter().enumerate().map(|(i, field)| {
        if i == geom_idx {
            return geometry_field(schema, i, projjson.clone());
        }
        // A field that says it is a geometry has said the rest too, and text
        // is published as text whatever the key calls it.
        if field.metadata().contains_key("ARROW:extension:name")
            || field.data_type().is_string()
            || geo_column(schema, i).is_none()
        {
            return Ok(field.clone());
        }
        // The key may name a column of no geometry type: then it is data.
        Ok(geometry_field(schema, i, declared_projjson(schema, i)).unwrap_or(field.clone()))
    });
    Ok(Schema::new(
        fields.collect::<Result<Vec<_>, ConvertError>>()?,
    ))
}

/// The geometries besides the primary whose `geo` entry says, with a null,
/// that their CRS is not known.
pub(super) fn unknown_crs_columns(schema: &Schema, geom_idx: usize) -> Vec<String> {
    (0..schema.fields().len())
        .filter(|&i| i != geom_idx && declared_projjson(schema, i).is_none())
        .filter(|&i| {
            geo_column(schema, i).is_some_and(|c| c.get("crs").is_some_and(|crs| crs.is_null()))
        })
        .map(|i| schema.field(i).name().clone())
        .collect()
}

/// The field `index`, marked as a geometry in the CRS `projjson`, with the
/// edges it or the `geo` key declares.
fn geometry_field(
    schema: &Schema,
    index: usize,
    projjson: Option<serde_json::Value>,
) -> Result<Arc<Field>, ConvertError> {
    use geoarrow::datatypes::{Crs as GeoCrs, Edges, GeoArrowType, Metadata};

    let field = schema.field(index);
    let typ = GeoArrowType::from_arrow_field(field)
        .map_err(|e| crate::GeoParquetReadError::decode("geometry decode", e))?;
    let spherical = geo_column(schema, index)
        .is_some_and(|c| c.get("edges").and_then(|e| e.as_str()) == Some("spherical"));
    let edges = typ
        .metadata()
        .edges()
        .or(spherical.then_some(Edges::Spherical));
    let declared = Metadata::new(
        projjson.map_or_else(GeoCrs::default, GeoCrs::from_projjson),
        edges,
    );
    let marked = typ
        .with_metadata(Arc::new(declared))
        .to_field(field.name(), field.is_nullable());
    Ok(Arc::new(
        field.clone().with_metadata(marked.metadata().clone()),
    ))
}

/// PROJJSON for EPSG:3857.
///
/// Identification only — authority, code and name — not a full datum /
/// conversion / axis definition. That is what every consumer needs to know
/// which CRS this is, and it is what round-trips through
/// [`crate::quality::classify_crs_projjson`].
fn web_mercator_projjson() -> serde_json::Value {
    serde_json::json!({
        "$schema": "https://proj.org/schemas/v0.7/projjson.schema.json",
        "type": "ProjectedCRS",
        "name": "WGS 84 / Pseudo-Mercator",
        "id": { "authority": "EPSG", "code": 3857 }
    })
}

/// A mixed-`Geometry` GeoArrow field carrying the geoarrow extension metadata
/// (`metadata`: the input geometry field's own CRS/edges, see
/// [`geometry_field_metadata`] — never `Default::default()` for a real
/// conversion).
pub(super) fn mixed_geometry_field(
    name: &str,
    metadata: Arc<geoarrow::datatypes::Metadata>,
) -> Arc<Field> {
    use geoarrow_array::GeoArrowArray;
    let typ = GeometryType::new(metadata);
    let empty = GeometryBuilder::new(typ).with_prefer_multi(false).finish();
    Arc::new(empty.data_type().to_field(name, true))
}

/// Build the writer source schema: original fields, geometry field replaced by
/// the geoarrow-typed field, then the `input_row` field pass 2 appends (#768);
/// no file-level metadata (the encoder regenerates it).
pub(super) fn build_source_schema(
    descriptor: &crate::resolved_schema::ResolvedSchema,
    geom_out_field: Arc<Field>,
) -> Schema {
    let input_schema = descriptor.schema();
    let geom_idx = descriptor
        .geometry_index()
        .expect("preflight checked geometry");
    let fields: Vec<Arc<Field>> = input_schema
        .fields()
        .iter()
        .enumerate()
        .map(|(i, f)| {
            if i == geom_idx {
                geom_out_field.clone()
            } else {
                f.clone()
            }
        })
        .chain(std::iter::once(super::source::input_row_field()))
        .collect();
    Schema::new(fields)
}

/// Assemble one level's record batch: non-geometry columns via `take` on the
/// selected indices (preserving input order), geometry rebuilt from `geoms`.
///
/// `geoms` is `Arc<Geometry<f64>>` rather than an owned `Geometry<f64>`
/// (#499): the pipelined cascade fold ([`super::stream::process_batch_cascade`])
/// shares one allocation across every ladder level a feature survives
/// unchanged, and this assembly step only ever needs a `&Geometry<f64>` to
/// feed the Arrow builder — taking ownership here would force a clone right
/// back out of the very allocation the fold shared to avoid.
pub(super) fn build_level_batch(
    source_schema: &Schema,
    full: &RecordBatch,
    non_geom_cols: &[usize],
    geom_idx: usize,
    indices: &[usize],
    geoms: &[impl std::borrow::Borrow<Geometry<f64>>],
) -> Result<RecordBatch, ConvertError> {
    let take_idx = UInt32Array::from(indices.iter().map(|&i| i as u32).collect::<Vec<_>>());

    // Build columns in the source schema order (geometry field kept in place).
    let mut columns: Vec<Arc<dyn Array>> = Vec::with_capacity(source_schema.fields().len());
    let mut non_geom_iter = non_geom_cols.iter();
    for i in 0..source_schema.fields().len() {
        if i == geom_idx {
            columns.push(build_geometry_column(source_schema, geom_idx, geoms)?);
        } else {
            let src_col = *non_geom_iter.next().expect("non-geom column index");
            let taken = take(full.column(src_col).as_ref(), &take_idx, None)?;
            columns.push(taken);
        }
    }
    Ok(RecordBatch::try_new(
        Arc::new(source_schema.clone()),
        columns,
    )?)
}

/// One level batch's geometry column, typed as `source_schema`'s geometry
/// field.
pub(super) fn build_geometry_column(
    source_schema: &Schema,
    geom_idx: usize,
    geoms: &[impl std::borrow::Borrow<Geometry<f64>>],
) -> Result<Arc<dyn Array>, ConvertError> {
    // Same extension metadata as the field it fills (which
    // `mixed_geometry_field` already stamped), so the array and the
    // schema can never disagree about the CRS (#519).
    let typ = GeometryType::new(Arc::new(
        geoarrow::datatypes::Metadata::try_from(source_schema.field(geom_idx)).unwrap_or_default(),
    ));
    let invalid =
        |e: &dyn std::fmt::Display| arrow_schema::ArrowError::InvalidArgumentError(e.to_string());
    // Sized up front, so the coordinate buffers never grow by doubling: this
    // runs once per level batch and per shared geometry pool (#852). A nested
    // collection is flattened once per pass and dropped after its row, so a
    // batch of them never holds a second copy of its coordinates.
    let mut capacity = GeometryCapacity::new_empty();
    for g in geoms {
        with_member(g.borrow(), |m| capacity.add_geometry(Some(m))).map_err(|e| invalid(&e))?;
    }
    let mut b = GeometryBuilder::with_capacity(typ, capacity).with_prefer_multi(false);
    for g in geoms {
        with_member(g.borrow(), |m| b.push_geometry(Some(m))).map_err(|e| invalid(&e))?;
    }
    Ok(b.finish().to_array_ref())
}

/// `f` over `g` as the geometry column holds it: a nested collection
/// flattened ([`flatten_nested_collections`]) for the call only.
pub(super) fn with_member<R>(g: &Geometry<f64>, f: impl FnOnce(&Geometry<f64>) -> R) -> R {
    match flatten_nested_collections(g) {
        Some(flat) => {
            #[cfg(test)]
            let _live = geometry_column_tests::LiveFlat::enter();
            f(&flat)
        }
        None => f(g),
    }
}

#[cfg(test)]
mod geometry_column_tests {
    use super::*;
    use std::cell::Cell;

    thread_local! {
        /// Flattened collections alive now, and the most at once.
        static LIVE_FLAT: Cell<(usize, usize)> = const { Cell::new((0, 0)) };
    }

    /// Counts one flattened collection alive while it is held.
    pub(super) struct LiveFlat;

    impl LiveFlat {
        pub(super) fn enter() -> Self {
            LIVE_FLAT.with(|c| {
                let (live, peak) = c.get();
                c.set((live + 1, peak.max(live + 1)));
            });
            Self
        }
    }

    impl Drop for LiveFlat {
        fn drop(&mut self) {
            LIVE_FLAT.with(|c| {
                let (live, peak) = c.get();
                c.set((live - 1, peak));
            });
        }
    }

    /// Codex review C1: a batch of nested collections is flattened one row
    /// at a time, not held flattened while the whole column fills.
    #[test]
    fn a_batch_of_nested_collections_holds_one_flattened_row_at_a_time() {
        let schema = Schema::new(vec![mixed_geometry_field("geometry", Default::default())]);
        let p = |x: f64| Geometry::Point(geo::Point::new(x, 0.0));
        let gc = |members| Geometry::GeometryCollection(geo::GeometryCollection::new_from(members));
        let geoms: Vec<Geometry<f64>> = (0..100)
            .map(|i| gc(vec![p(f64::from(i)), gc(vec![p(1.0), p(2.0)])]))
            .collect();
        LIVE_FLAT.with(|c| c.set((0, 0)));
        build_geometry_column(&schema, 0, &geoms).unwrap();
        assert_eq!(LIVE_FLAT.with(Cell::get), (0, 1));
    }

    /// The geometry column is sized from its geometries up front, so its
    /// buffers never grow by doubling. A
    /// level batch and the shared geometry pool (#852) both build here, once
    /// per batch, and doubling was 4-30% of pass 2's allocation churn.
    #[test]
    fn the_geometry_column_holds_no_spare_capacity() {
        let schema = Schema::new(vec![mixed_geometry_field("geometry", Default::default())]);
        let geoms: Vec<Geometry<f64>> = (0..1000)
            .map(|i| {
                let x = f64::from(i);
                match i % 3 {
                    0 => Geometry::Point(geo::Point::new(x, 1.0)),
                    1 => Geometry::LineString(geo::LineString::from(vec![
                        (x, 0.0),
                        (x + 1.0, 1.0),
                        (x + 2.0, 0.5),
                    ])),
                    _ => Geometry::Polygon(geo::Polygon::new(
                        geo::LineString::from(vec![
                            (x, 0.0),
                            (x + 1.0, 0.0),
                            (x + 1.0, 1.0),
                            (x, 0.0),
                        ]),
                        vec![],
                    )),
                }
            })
            .collect();
        // A nested collection among them is flattened in place.
        let mut geoms = geoms;
        geoms[500] = Geometry::GeometryCollection(geo::GeometryCollection::new_from(vec![
            Geometry::GeometryCollection(geo::GeometryCollection::new_from(vec![
                Geometry::Point(geo::Point::new(1.0, 2.0)),
                Geometry::Point(geo::Point::new(3.0, 4.0)),
            ])),
            Geometry::Point(geo::Point::new(5.0, 6.0)),
        ]));
        let column = build_geometry_column(&schema, 0, &geoms).unwrap();
        let flat: Vec<Geometry<f64>> = geoms
            .iter()
            .map(|g| flatten_nested_collections(g).unwrap_or_else(|| g.clone()))
            .collect();
        let typ = GeometryType::new(Default::default());
        let capacity = GeometryCapacity::from_geometries(flat.iter().map(Some)).unwrap();
        let mut exact = GeometryBuilder::with_capacity(typ, capacity).with_prefer_multi(false);
        exact.extend_from_iter(flat.iter().map(Some));
        let exact = exact.finish().to_array_ref();
        assert_eq!(column.as_ref(), exact.as_ref(), "the same geometries");
        assert_eq!(
            column.get_buffer_memory_size(),
            exact.get_buffer_memory_size(),
            "bytes held by the built column against one sized up front"
        );
    }
}

/// A GeometryCollection that contains other collections, flattened into one
/// collection of their non-collection members, in order; `None` for any other
/// geometry.
///
/// GeoArrow's mixed-geometry array cannot hold a collection inside a
/// collection. Its builder unwraps a nested collection with exactly one member
/// and rejects any other, so without this a value such as
/// `GEOMETRYCOLLECTION(GEOMETRYCOLLECTION(POLYGON(...), LINESTRING(...)),
/// POLYGON(...))` could not be written. Flattening keeps every member and
/// gives the same result the builder already gives for one-member nesting.
/// The walk uses an explicit stack, so nesting depth costs no call stack.
fn flatten_nested_collections(g: &Geometry<f64>) -> Option<Geometry<f64>> {
    let Geometry::GeometryCollection(gc) = g else {
        return None;
    };
    if !gc
        .iter()
        .any(|m| matches!(m, Geometry::GeometryCollection(_)))
    {
        return None;
    }
    let mut flat = Vec::new();
    let mut stack: Vec<std::slice::Iter<'_, Geometry<f64>>> = vec![gc.0.iter()];
    while let Some(members) = stack.last_mut() {
        match members.next() {
            Some(Geometry::GeometryCollection(inner)) => stack.push(inner.0.iter()),
            Some(member) => flat.push(member.clone()),
            None => {
                stack.pop();
            }
        }
    }
    Some(Geometry::GeometryCollection(
        geo::GeometryCollection::new_from(flat),
    ))
}

// ============================================================================
// Clustering helpers (Q4) — shared by the in-memory and streaming pipelines
// ============================================================================

/// Validate the clustering-related schema constraints and resolve the
/// accumulate columns to schema indices (parallel to `options.accumulate`).
///
/// Checks (clustering enabled only):
/// - the input does not already carry a `point_count` column
///   (case-insensitive, mirroring the `level` column rule §4.1);
/// - every accumulate column exists and is numeric.
pub(super) fn validate_cluster_schema(
    descriptor: &crate::resolved_schema::ResolvedSchema,
    options: &ConvertOptions,
) -> Result<Vec<usize>, ConvertError> {
    let schema = descriptor.schema();
    if !options.cluster {
        return Ok(Vec::new());
    }
    // Backstop: both pipelines run `resolve_reserved_column_collisions` first,
    // which renames any colliding `point_count` away (#288), so this normally
    // never fires — it guards a direct caller that skipped the resolver.
    if schema
        .fields()
        .iter()
        .any(|f| f.name().eq_ignore_ascii_case(POINT_COUNT_COLUMN))
    {
        return Err(ConvertError::PointCountColumnPresent);
    }
    validate_rollup_columns(schema, options, true)
}

/// The rollup half of [`validate_cluster_schema`], which a pyramid cell band
/// (#332) also runs: every accumulate column exists and is numeric, and the
/// `--cluster-categories` column is a string. When `keeps_source_columns`,
/// the output keeps the input's columns, so its `COL:<value>` count columns
/// must not already be taken; a cell table drops them and skips that check.
/// Returns the accumulate columns' indices.
pub(super) fn validate_rollup_columns(
    schema: &Schema,
    options: &ConvertOptions,
    keeps_source_columns: bool,
) -> Result<Vec<usize>, ConvertError> {
    let mut indices = Vec::with_capacity(options.accumulate.len());
    for spec in &options.accumulate {
        let idx =
            schema
                .index_of(&spec.column)
                .map_err(|_| ConvertError::AccumulateColumnMissing {
                    name: spec.column.clone(),
                })?;
        let dt = schema.field(idx).data_type();
        if !is_numeric_type(dt) {
            return Err(ConvertError::AccumulateColumnNotNumeric {
                name: spec.column.clone(),
                data_type: format!("{dt:?}"),
            });
        }
        indices.push(idx);
    }
    if let Some(name) = &options.cluster_categories {
        let problem = |problem: String| ConvertError::ClusterCategoriesColumn {
            name: name.clone(),
            problem,
        };
        let idx = schema
            .index_of(name)
            .map_err(|_| problem("is not in the input schema".to_string()))?;
        let dt = schema.field(idx).data_type();
        // The `GroupInterner` types: a non-string column would count every row
        // as `other`.
        if !matches!(dt, DataType::Utf8 | DataType::LargeUtf8) {
            return Err(problem(format!("is {dt:?} but must be a string column")));
        }
        let prefix = format!("{name}:");
        if let Some(f) = schema
            .fields()
            .iter()
            .find(|f| keeps_source_columns && f.name().starts_with(&prefix))
        {
            return Err(problem(format!(
                "would write {prefix}<value> count columns, but the input already has a \
                 column named {:?}",
                f.name()
            )));
        }
    }
    Ok(indices)
}

/// Schema index of the `--cluster-categories` column (#827), which
/// [`validate_cluster_schema`] has checked; `None` when the option is off.
pub(super) fn cluster_category_column(schema: &Schema, options: &ConvertOptions) -> Option<usize> {
    let name = options.cluster_categories.as_ref()?;
    schema.index_of(name).ok()
}

/// Whether an Arrow type is accepted by `--accumulate-attribute`.
fn is_numeric_type(dt: &DataType) -> bool {
    matches!(
        dt,
        DataType::Int8
            | DataType::Int16
            | DataType::Int32
            | DataType::Int64
            | DataType::UInt8
            | DataType::UInt16
            | DataType::UInt32
            | DataType::UInt64
            | DataType::Float32
            | DataType::Float64
    )
}

/// The writer source schema with the trailing `point_count` INT64 NOT NULL
/// column appended (clustering enabled).
///
/// With `--cluster-categories` (#827), one nullable INT64 count column per
/// category slot follows it, in slot order.
pub(super) fn append_point_count_field(
    schema: &Schema,
    categories: Option<&ClusterCategories>,
) -> Schema {
    let mut fields: Vec<Arc<Field>> = schema.fields().iter().cloned().collect();
    fields.push(Arc::new(Field::new(
        POINT_COUNT_COLUMN,
        DataType::Int64,
        false,
    )));
    if let Some(c) = categories {
        fields.extend(
            c.values
                .iter()
                .map(|v| Arc::new(Field::new(c.count_column(v), DataType::Int64, true))),
        );
    }
    Schema::new(fields)
}

/// Append the `point_count` column to a level batch and overwrite the
/// accumulate columns for clustered rows (Q4).
///
/// - `batch`: the level batch built by [`build_level_batch`] (base schema).
/// - `out_schema`: base schema + trailing `point_count` field.
/// - `global_indices`: per batch row, the source-row index used as the
///   cluster-table key.
/// - `table`: the level's cluster table; `None` at the canonical level (all
///   singletons — every column passes through verbatim, count = 1).
/// - `acc_cols`: schema indices of the accumulate columns (parallel to the
///   aggregates in each [`ClusterEntry`]).
///
/// Singleton rows (absent from the table) keep every source value; only
/// non-singleton winners have `point_count > 1` and rewritten aggregates.
/// Aggregates are computed in `f64`; written back in the column's original
/// type (integer columns round to nearest — relevant for `mean`).
///
/// `category_col` is the `--cluster-categories` source column (#827): the
/// count columns trailing `point_count` in `out_schema` are filled from a
/// cluster's counts, or with 1 for a row's own value when it is no cluster.
/// A zero count is written as null.
pub(super) fn apply_cluster_columns(
    batch: RecordBatch,
    out_schema: &Schema,
    global_indices: &[usize],
    table: Option<&HashMap<usize, ClusterEntry>>,
    (acc_cols, category_col): (&[usize], Option<usize>),
) -> Result<RecordBatch, ConvertError> {
    use arrow_array::Int64Array;

    debug_assert_eq!(batch.num_rows(), global_indices.len());
    let mut columns: Vec<Arc<dyn Array>> = batch.columns().to_vec();

    // Overwrite accumulate columns for clustered rows.
    if let Some(table) = table {
        for (s, &col_idx) in acc_cols.iter().enumerate() {
            let overrides: Vec<Option<f64>> = global_indices
                .iter()
                .map(|g| table.get(g).and_then(|e| e.aggregates[s]))
                .collect();
            if overrides.iter().any(|o| o.is_some()) {
                columns[col_idx] = overwrite_numeric_column(&columns[col_idx], &overrides)?;
            }
        }
    }

    // Append point_count (1 for singletons / non-points / canonical rows).
    let counts: Vec<i64> = global_indices
        .iter()
        .map(|g| table.and_then(|t| t.get(g)).map_or(1, |e| e.point_count))
        .collect();
    columns.push(Arc::new(Int64Array::from(counts)));
    if let Some(col) = category_col {
        let slots = category_count_columns(
            &batch,
            &out_schema.fields()[columns.len()..],
            col,
            global_indices,
            table,
        );
        columns.extend(slots);
    }

    Ok(RecordBatch::try_new(Arc::new(out_schema.clone()), columns)?)
}

/// The `--cluster-categories` count columns (#827) for one level batch, one
/// per field of `slot_fields` (named `COLUMN:value`, in slot order).
fn category_count_columns(
    batch: &RecordBatch,
    slot_fields: &[Arc<Field>],
    col: usize,
    global_indices: &[usize],
    table: Option<&HashMap<usize, ClusterEntry>>,
) -> Vec<Arc<dyn Array>> {
    use arrow_array::builder::Int64Builder;
    use arrow_array::cast::AsArray;

    let prefix = format!("{}:", batch.schema().field(col).name());
    let slot_of: HashMap<&str, usize> = slot_fields
        .iter()
        .enumerate()
        .map(|(slot, f)| (&f.name()[prefix.len()..], slot))
        .collect();
    let other = slot_of.get(super::cluster::OTHER_CATEGORY).copied();
    let values = batch.column(col);
    // `validate_cluster_schema` admits only these two types.
    let value_at = |row: usize| -> Option<&str> {
        if values.is_null(row) {
            return None;
        }
        match values.data_type() {
            DataType::Utf8 => Some(values.as_string::<i32>().value(row)),
            DataType::LargeUtf8 => Some(values.as_string::<i64>().value(row)),
            _ => None,
        }
    };
    // One builder per slot, appended row by row: no `Option<i64>` staging
    // copy of every column (review: 16 B/row/slot on top of the arrays).
    let mut builders: Vec<Int64Builder> = slot_fields
        .iter()
        .map(|_| Int64Builder::with_capacity(global_indices.len()))
        .collect();
    let mut singleton = [(0u32, 1i64)];
    for (row, g) in global_indices.iter().enumerate() {
        let counts: &[(u32, i64)] = match table.and_then(|t| t.get(g)) {
            Some(e) if !e.categories.as_slice().is_empty() => e.categories.as_slice(),
            _ => match value_at(row)
                .and_then(|v| slot_of.get(v).copied())
                .or(other)
            {
                Some(slot) => {
                    singleton[0].0 = slot as u32;
                    &singleton
                }
                None => &[],
            },
        };
        // `counts` is sorted by slot, so one pass pairs it with the builders.
        let mut next = counts.iter().peekable();
        for (slot, b) in builders.iter_mut().enumerate() {
            match next.next_if(|&&(s, _)| s as usize == slot) {
                Some(&(_, n)) => b.append_value(n),
                None => b.append_null(),
            }
        }
    }
    builders
        .into_iter()
        .map(|mut b| Arc::new(b.finish()) as Arc<dyn Array>)
        .collect()
}

/// Rebuild a numeric column with per-row override values (`None` keeps the
/// original value, including its nullness). Aggregates arrive as `f64`;
/// integer columns round to nearest.
fn overwrite_numeric_column(
    col: &Arc<dyn Array>,
    overrides: &[Option<f64>],
) -> Result<Arc<dyn Array>, ConvertError> {
    use arrow_array::cast::AsArray;
    use arrow_array::types::{
        Float32Type, Float64Type, Int16Type, Int32Type, Int64Type, Int8Type, UInt16Type,
        UInt32Type, UInt64Type, UInt8Type,
    };
    use arrow_array::PrimitiveArray;

    macro_rules! rebuild {
        ($ty:ty, $cast:expr) => {{
            let a = col.as_primitive::<$ty>();
            let rebuilt: PrimitiveArray<$ty> = (0..a.len())
                .map(|i| match overrides[i] {
                    Some(v) => Some($cast(v)),
                    None => {
                        if a.is_null(i) {
                            None
                        } else {
                            Some(a.value(i))
                        }
                    }
                })
                .collect();
            Ok(Arc::new(rebuilt))
        }};
    }
    match col.data_type() {
        DataType::Int8 => rebuild!(Int8Type, |v: f64| v.round() as i8),
        DataType::Int16 => rebuild!(Int16Type, |v: f64| v.round() as i16),
        DataType::Int32 => rebuild!(Int32Type, |v: f64| v.round() as i32),
        DataType::Int64 => rebuild!(Int64Type, |v: f64| v.round() as i64),
        DataType::UInt8 => rebuild!(UInt8Type, |v: f64| v.round() as u8),
        DataType::UInt16 => rebuild!(UInt16Type, |v: f64| v.round() as u16),
        DataType::UInt32 => rebuild!(UInt32Type, |v: f64| v.round() as u32),
        DataType::UInt64 => rebuild!(UInt64Type, |v: f64| v.round() as u64),
        DataType::Float32 => rebuild!(Float32Type, |v: f64| v as f32),
        DataType::Float64 => rebuild!(Float64Type, |v: f64| v),
        other => Err(ConvertError::AccumulateColumnNotNumeric {
            name: "<accumulate column>".to_string(),
            data_type: format!("{other:?}"),
        }),
    }
}

// ============================================================================
// Coalescing helpers (Q3) — shared by the in-memory and streaming pipelines
// ============================================================================

/// One level's coalescing result: rep source row → (simplified merged
/// geometry, number of source segments merged).
///
/// Pass 2 reads each rep row once per level, so it MOVES the geometry out
/// ([`take_chain_geometry`]) instead of cloning it: a level's chains are freed
/// as pass 2 emits them, not held until convert returns (#851).
pub(super) type CoalesceTable = HashMap<usize, (ChainGeometry, i32)>;

/// A chain table's geometry slot, emptied when pass 2 emits the rep. Boxed:
/// the map's slots outlive the geometry until convert returns, and a boxed
/// slot is 16 B where an inline `Geometry` is 64 B (#851).
pub(super) type ChainGeometry = std::sync::Mutex<Option<Box<Geometry<f64>>>>;

/// Move rep `row`'s merged geometry out of `table`; `None` when `row` is not
/// a chain rep at this level.
///
/// # Panics
/// When the rep's geometry was already taken: pass 2 emits each rep once.
pub(super) fn take_chain_geometry(table: &CoalesceTable, row: usize) -> Option<Geometry<f64>> {
    let (slot, _) = table.get(&row)?;
    let geom = slot
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take();
    Some(*geom.expect("pass 2 emits each chain rep once per level"))
}

/// Validate the coalescing-related schema constraint: the input must not
/// already carry a `coalesced_count` column (case-insensitive, mirroring the
/// `level` / `point_count` rules).
pub(super) fn validate_coalesce_schema(
    descriptor: &crate::resolved_schema::ResolvedSchema,
    options: &ConvertOptions,
) -> Result<(), ConvertError> {
    let schema = descriptor.schema();
    if !options.coalesce_lines {
        return Ok(());
    }
    // Backstop: both pipelines run `resolve_reserved_column_collisions` first,
    // which renames any colliding `coalesced_count` away (#288), so this
    // normally never fires — it guards a direct caller that skipped the
    // resolver.
    if schema
        .fields()
        .iter()
        .any(|f| f.name().eq_ignore_ascii_case(COALESCED_COUNT_COLUMN))
    {
        return Err(ConvertError::CoalescedCountColumnPresent);
    }
    Ok(())
}

// ============================================================================
// Reserved-column collision handling (#288) — shared by both pipelines
// ============================================================================

/// The output columns the overview writer reserves for a given conversion.
/// `level` is always appended (§4.1); `point_count` and `coalesced_count` are
/// appended only when clustering / coalescing are enabled, so they are reserved
/// only in those modes — mirroring [`validate_cluster_schema`] /
/// [`validate_coalesce_schema`].
/// Whether `name` is a property column the convert writes itself rather
/// than reads from the input: `point_count` and the `COL:value` category
/// counts under clustering, `coalesced_count` under line coalescing. The
/// property selection picks input columns, so it does not decide these.
pub(crate) fn writes_property(options: &ConvertOptions, name: &str) -> bool {
    (options.cluster && name == POINT_COUNT_COLUMN)
        || writes_category_count(options, name)
        || (options.coalesce_lines && name == COALESCED_COUNT_COLUMN)
}

/// Whether `name` is a `COL:value` count column of `--cluster-categories
/// COL` (#827). Which values exist is known only from the data.
pub(crate) fn writes_category_count(options: &ConvertOptions, name: &str) -> bool {
    options.cluster
        && options
            .cluster_categories
            .as_deref()
            .is_some_and(|column| is_category_count(column, name))
}

/// Whether `name` is spelled `COL:value` for `column`.
pub(crate) fn is_category_count(column: &str, name: &str) -> bool {
    name.strip_prefix(column)
        .is_some_and(|rest| rest.starts_with(':'))
}

/// The columns and renames of the overview that converting `source` under
/// `options` will write, from its footer alone, with the options as the
/// convert ends up using them (#949). The steps are the convert's own, in its
/// order: selection, coalescing, reserved-name renames, appended columns.
///
/// The `--cluster-categories` counts are missing, as their labels come from
/// the data ([`writes_category_count`]). `None` when the input has no
/// geometry column, which the convert reports itself.
pub(crate) fn predicted_overview(
    source: &ConvertSource,
    options: &ConvertOptions,
) -> Result<Option<(crate::resolved_schema::ResolvedSchema, ConvertOptions)>, ConvertError> {
    let file_schema = source.file_schema()?;
    let resolved = source.resolved_schema()?;
    let Some(geom_idx) = resolved.geometry_index() else {
        return Ok(None);
    };
    let input_schema = if options.properties.is_identity() {
        file_schema
    } else {
        let knobs = knob_columns(options, &file_schema);
        let keep = options
            .properties
            .resolve(&file_schema, geom_idx, &knobs, &mut |_| {})?;
        Arc::new(file_schema.project(&keep)?)
    };
    let mut options = options.clone();
    options.coalesce_lines &= coalescing_inert(&options).is_none();
    let input = resolved.transformed(input_schema, &[]);
    let (schema, renames) = resolve_reserved_column_collisions(
        &input,
        &mut options,
        &crate::diagnostics::Diagnostics::silent(),
    );
    let renamed = input.transformed(schema, &renames);
    let Some(geom_idx) = renamed.geometry_index() else {
        return Ok(None);
    };
    let geom_field = Arc::new(renamed.schema().field(geom_idx).clone());
    let (_, _, out) = level_schemas(&renamed, geom_field, &options, None);
    Ok(Some((input.transformed(Arc::new(out), &renames), options)))
}

/// The three writer schemas: `source` (base), `cluster` (+ `point_count` when
/// clustering, Q4), and `out` (+ `coalesced_count` when coalescing, Q3).
pub(super) fn level_schemas(
    descriptor: &crate::resolved_schema::ResolvedSchema,
    geom_out_field: Arc<Field>,
    options: &ConvertOptions,
    categories: Option<&ClusterCategories>,
) -> (Schema, Schema, Schema) {
    let source_schema = build_source_schema(descriptor, geom_out_field);
    let cluster_schema = if options.cluster {
        append_point_count_field(&source_schema, categories)
    } else {
        source_schema.clone()
    };
    let out_schema = if options.coalesce_lines {
        append_coalesced_count_field(&cluster_schema)
    } else {
        cluster_schema.clone()
    };
    (source_schema, cluster_schema, out_schema)
}

/// The name an output of `options` takes that a source column `name` would
/// collide with, whatever its case. Beyond the per-level engines' columns
/// these are the feature-once file's: `extent`, `levels`, and `levels_X` for
/// each count or accumulated column `X`, which may itself gain a `_` here.
fn reserved_as(options: &ConvertOptions, name: &str) -> Option<&'static str> {
    let counts = [
        (options.cluster, POINT_COUNT_COLUMN),
        (options.coalesce_lines, COALESCED_COUNT_COLUMN),
    ];
    let counts = || counts.into_iter().filter(|c| c.0).map(|c| c.1);
    if let Some(name) = [
        LEVEL_COLUMN,
        super::writer::INPUT_ROW_COLUMN,
        super::levels::EXTENT_COLUMN,
        super::levels::LEVELS_COLUMN,
    ]
    .into_iter()
    .chain(counts())
    .find(|r| name.eq_ignore_ascii_case(r))
    {
        return Some(name);
    }
    fn after<'n>(name: &'n str, prefix: &str) -> Option<&'n str> {
        let (head, rest) = name.split_at_checked(prefix.len())?;
        head.eq_ignore_ascii_case(prefix).then_some(rest)
    }
    let attribute = after(name, super::levels::ATTRIBUTE_PREFIX)?;
    let of = |column: &str| after(attribute, column).map(|rest| rest.trim_start_matches('_'));
    let taken = counts().any(|c| attribute.eq_ignore_ascii_case(c))
        || options.cluster
            && ((options.accumulate.iter()).any(|a| of(&a.column) == Some(""))
                || (options.cluster_categories.as_deref())
                    .is_some_and(|c| of(c).is_some_and(|rest| rest.starts_with(':'))));
    taken.then_some("levels_*")
}

/// Rename any input column that collides (case-insensitively) with a reserved
/// overview output column, so real-world data whose properties happen to be
/// named `level` (Overture buildings' floor number), `LEVEL` (admin data),
/// `point_count`, etc. converts instead of being rejected (#288). Each
/// colliding column is renamed by appending `_` (a `levels_*` one by
/// prepending it), looping until the name is unique against both the existing
/// columns and the reserved names ([`reserved_as`]). The reserved output
/// column stays authoritative.
///
/// The rename is metadata-only and **order-preserving** — type, nullability,
/// and field metadata are kept, and columns are not reordered — so every
/// downstream index- and projection-based path (which addresses columns
/// positionally) stays valid against the raw input. Any by-name option that
/// referenced a renamed column (`sort_key`, `class_ranking.column`,
/// `accumulate[].column`) is rewritten in `options` to the new name so it still
/// resolves. Each rename is recorded in the diagnostics sink.
///
/// Returns the rewritten schema and the applied `(old, new)` renames.
pub(super) fn resolve_reserved_column_collisions(
    descriptor: &crate::resolved_schema::ResolvedSchema,
    options: &mut ConvertOptions,
    diagnostics: &crate::diagnostics::Diagnostics,
) -> (SchemaRef, Vec<(String, String)>) {
    let input_schema = descriptor.schema();
    let match_reserved = |name: &str| reserved_as(options, name);

    let mut taken: HashSet<String> = input_schema
        .fields()
        .iter()
        .map(|f| f.name().to_ascii_lowercase())
        .collect();
    let mut renames: Vec<(String, String)> = Vec::new();
    let mut new_fields: Vec<Arc<Field>> = Vec::with_capacity(input_schema.fields().len());

    for field in input_schema.fields() {
        let name = field.name();
        let Some(reserved_name) = match_reserved(name) else {
            new_fields.push(field.clone());
            continue;
        };
        // Append `_` until the candidate collides with no existing column and
        // no reserved name. `_` can never introduce a `geom`/`geometry`
        // substring, so geometry detection stays unaffected. A leading one
        // takes a name out of `levels_*`, where the category labels, and so
        // the names, are not known yet.
        let mut candidate = match reserved_name {
            "levels_*" => format!("_{name}"),
            _ => format!("{name}_"),
        };
        while taken.contains(&candidate.to_ascii_lowercase())
            || match_reserved(&candidate).is_some()
        {
            candidate.push('_');
        }
        taken.insert(candidate.to_ascii_lowercase());
        diagnostics.warn(format!(
            "input column {name:?} collides with the reserved overview column \
             {reserved_name:?}; renaming the input column to {candidate:?} in \
             the output (the reserved {reserved_name:?} column is authoritative)"
        ));
        renames.push((name.to_string(), candidate.clone()));
        new_fields.push(Arc::new(
            Field::new(candidate, field.data_type().clone(), field.is_nullable())
                .with_metadata(field.metadata().clone()),
        ));
    }

    if renames.is_empty() {
        return (Arc::new(input_schema.clone()), renames);
    }

    // A by-name option that pointed at a renamed column must follow the rename,
    // or a supported invocation (`--sort-key level`) would fail with
    // `*ColumnMissing` (or, for coalesce grouping, panic) downstream.
    let remap = |col: &str| -> Option<String> {
        renames
            .iter()
            .find(|(old, _)| col.eq_ignore_ascii_case(old))
            .map(|(_, new)| new.clone())
    };
    if let Some(new) = options.sort_key.as_deref().and_then(remap) {
        options.sort_key = Some(new);
    }
    if let Some(cr) = options.class_ranking.as_mut() {
        if let Some(new) = remap(&cr.column) {
            cr.column = new;
        }
    }
    for spec in &mut options.accumulate {
        if let Some(new) = remap(&spec.column) {
            spec.column = new;
        }
    }
    if let Some(new) = options.cluster_categories.as_deref().and_then(remap) {
        options.cluster_categories = Some(new);
    }
    // #364: the motivating ladder column is literally named `level` (#359's
    // reporter and #364's are the same dataset), so a ladder is the
    // single most likely option to name a reserved column.
    if let Some(spec) = options.entry_zoom.as_mut() {
        if let Some(new) = remap(&spec.column) {
            spec.column = new;
        }
    }

    let schema = Arc::new(Schema::new_with_metadata(
        new_fields,
        input_schema.metadata().clone(),
    ));
    (schema, renames)
}

/// The writer schema with the trailing `coalesced_count` INT32 NOT NULL
/// column appended (coalescing enabled).
pub(super) fn append_coalesced_count_field(schema: &Schema) -> Schema {
    let mut fields: Vec<Arc<Field>> = schema.fields().iter().cloned().collect();
    fields.push(Arc::new(Field::new(
        COALESCED_COUNT_COLUMN,
        DataType::Int32,
        false,
    )));
    Schema::new(fields)
}

/// Append the `coalesced_count` column to a level batch: chain reps take
/// their member count from `table`; every other row (non-lines, unmerged
/// lines, canonical rows — `table` is `None` there) carries `1`.
pub(super) fn apply_coalesced_count(
    batch: RecordBatch,
    out_schema: &Schema,
    global_indices: &[usize],
    table: Option<&CoalesceTable>,
) -> Result<RecordBatch, ConvertError> {
    debug_assert_eq!(batch.num_rows(), global_indices.len());
    let mut columns: Vec<Arc<dyn Array>> = batch.columns().to_vec();
    columns.push(coalesced_count_column(global_indices, table));
    Ok(RecordBatch::try_new(Arc::new(out_schema.clone()), columns)?)
}

/// The `coalesced_count` column for rows `global_indices`: a chain rep's
/// merged count, 1 for every other row.
pub(super) fn coalesced_count_column(
    global_indices: &[usize],
    table: Option<&CoalesceTable>,
) -> Arc<dyn Array> {
    use arrow_array::Int32Array;
    let counts: Vec<i32> = global_indices
        .iter()
        .map(|g| table.and_then(|t| t.get(g)).map_or(1, |(_, c)| *c))
        .collect();
    Arc::new(Int32Array::from(counts))
}

/// Incremental string→id interner for coalescing compatibility groups.
/// Null values map to [`GroupInterner::NULL_GROUP`] (all nulls compatible
/// with each other, never with a named class).
#[derive(Debug, Default)]
pub(super) struct GroupInterner {
    map: HashMap<String, u32>,
    /// Approximate heap held by `map`: key bytes plus a per-entry overhead.
    heap_bytes: u64,
}

impl GroupInterner {
    /// Group id assigned to null/missing class values.
    pub(super) const NULL_GROUP: u32 = u32::MAX;
    /// Per-entry cost beyond the key bytes: the `String` header, the id, and
    /// the hash table's slot and control byte.
    const ENTRY_OVERHEAD: usize = 48;

    /// Approximate heap bytes held by the interned values.
    pub(super) fn heap_bytes(&self) -> u64 {
        self.heap_bytes
    }

    /// Intern one column's values, appending a group id per row to `out`.
    /// Non-string columns intern every row as [`Self::NULL_GROUP`] (callers
    /// only pass validated class-ranking columns, which are strings).
    pub(super) fn extend(&mut self, col: &dyn Array, out: &mut Vec<u32>) {
        self.extend_kept(col, None, out);
    }

    /// [`Self::extend`], but rows whose `kept` entry is false map to
    /// [`Self::NULL_GROUP`] without interning their value.
    pub(super) fn extend_kept(
        &mut self,
        col: &dyn Array,
        kept: Option<&[bool]>,
        out: &mut Vec<u32>,
    ) {
        use arrow_array::cast::AsArray;

        macro_rules! intern {
            ($arr:expr) => {{
                let a = $arr;
                for i in 0..a.len() {
                    if a.is_null(i) || kept.is_some_and(|k| !k[i]) {
                        out.push(Self::NULL_GROUP);
                    } else {
                        // Look up first: only a value seen for the first
                        // time allocates its key.
                        let value = a.value(i);
                        let id = match self.map.get(value) {
                            Some(&id) => id,
                            None => {
                                let id = self.map.len() as u32;
                                self.heap_bytes += (value.len() + Self::ENTRY_OVERHEAD) as u64;
                                self.map.insert(value.to_string(), id);
                                id
                            }
                        };
                        out.push(id);
                    }
                }
            }};
        }
        match col.data_type() {
            DataType::Utf8 => intern!(col.as_string::<i32>()),
            DataType::LargeUtf8 => intern!(col.as_string::<i64>()),
            _ => out.extend(std::iter::repeat_n(Self::NULL_GROUP, col.len())),
        }
    }

    /// The interned values, indexed by id.
    pub(super) fn into_values(self) -> Vec<String> {
        let mut values = vec![String::new(); self.map.len()];
        for (value, id) in self.map {
            values[id as usize] = value;
        }
        values
    }
}

/// Run the chain stage for one level: chain + gate + thin + per-level
/// density budget. The budget mirrors the Q2 geometric ladder over the LINE
/// candidate count — `budget(L) = num_lines / drop_rate^(finest − L)`, with
/// the same [`MIN_DENSITY_LEVEL_FEATURES`](super::assign) floor and
/// spatial-fairness gamma — so coalescing does not bypass the mid-zoom cap
/// the budget was calibrated for. `finest` is the level thinning counts from
/// ([`ConvertOptions::thinning_level`]). Deterministic; shared verbatim by both
/// pipelines (and the streaming counting pass) so their outputs and hints
/// stay identical.
pub(super) fn coalesce_level_chains<'e>(
    lines: &'e ExactChains<'_>,
    level: usize,
    finest: usize,
    gsd_m: f64,
    options: &ConvertOptions,
) -> Vec<super::coalesce::CoalescedLine<'e>> {
    // #745: the chain budget thins lines, so it follows the budget's line
    // switch.
    let budget = if options.density.enabled
        && options.density.kinds.lines
        && options.density.drop_rate > 1.0
        && !options.density.drop_rate.is_nan()
        && level < finest
    {
        let keep = 1.0 / options.density.drop_rate;
        let raw = lines.lines().len() as f64 * keep.powi((finest - level) as i32);
        let max_chains = (raw.round() as usize).max(super::assign::MIN_DENSITY_LEVEL_FEATURES);
        Some((max_chains, options.density.gamma))
    } else {
        None
    };
    coalesce_level_lines_with(
        lines,
        gsd_m,
        &options.assign,
        &CoalesceParams {
            snap_gsd_factor: options.coalesce_snap,
            junction_angle_deg: options.coalesce_junction_angle,
            budget,
        },
    )
}

/// Build one level's [`CoalesceTable`]: run the chain stage
/// ([`coalesce_level_chains`]), then simplify each surviving chain for the
/// level. Chains that degenerate during simplification are dropped (default
/// knobs never hit this: the 2×GSD gate is stricter than the 1×GSD simplify
/// drop gate). Also returns the level's PRE-simplification chain count — the
/// streaming engine's `level_row_hint` for the level.
///
/// The two used to come from two separate runs of the whole chain stage: the
/// hint from a count-only pass in `resolve_winner_tables` (which needs it
/// before it can plan the levels at all), the table from a second pass in
/// `build_pass2_coalesce_tables`. On a 1.5M-line fixture the counting pass
/// alone was 53 s of a 79 s run (#570). Returning both from one run keeps the
/// hint bit-for-bit what the count-only pass produced — `chains.len()`,
/// counted BEFORE the simplify drops the table applies.
pub(super) fn build_level_coalesce_table_and_hint(
    lines: &ExactChains<'_>,
    level: usize,
    finest: usize,
    gsd_m: f64,
    options: &ConvertOptions,
    diagnostics: &crate::diagnostics::Diagnostics,
) -> (CoalesceTable, usize) {
    use rayon::prelude::*;

    let t_chains = Instant::now();
    let chains = coalesce_level_chains(lines, level, finest, gsd_m, options);
    let chain_secs = t_chains.elapsed().as_secs_f64();
    let hint = chains.len();
    let t_simplify = Instant::now();
    // Only for the log line below, so not worth an O(vertices) walk otherwise.
    let longest = log::log_enabled!(log::Level::Debug)
        .then(|| chains.iter().map(|c| count_vertices(&c.geom)).max())
        .flatten()
        .unwrap_or(0);
    // Simplification is the expensive half (RDP is O(vertices²) worst case,
    // #575) and each chain is independent, so it runs chain-parallel. The
    // levels above this are already `par_iter`'d, but on line data only the
    // two or three levels whose tolerance sits just under the geometry's own
    // detail are slow — without this, those few levels each ran one core while
    // the rest of the machine idled. Chain reps are distinct, so the table is
    // a set of unique keys either way (`CoalesceTable` is a `HashMap`: no
    // consumer depends on its order — they sort the keys or look up by one).
    let table: CoalesceTable = chains
        .into_par_iter()
        .filter_map(|chain| {
            match simplify_for_level(&chain.geom, gsd_m, &options.simplify, diagnostics) {
                Simplified::Keep(g) => Some((
                    chain.rep,
                    (ChainGeometry::new(Some(Box::new(g))), chain.count),
                )),
                Simplified::Dropped => None,
            }
        })
        .collect();
    // Per-level chain-stage split. Simplification of a coalesced stroke is
    // RDP, whose worst case is O(vertices²) (#575), so "how long was the
    // longest chain" is the first thing to look at when this stage stalls.
    log::debug!(
        "[profile] coalesce level {level}: {} line(s) -> {} kept chain(s), longest chain \
         {longest} vertices; chain {chain_secs:.2}s + simplify {:.2}s",
        lines.lines().len(),
        table.len(),
        t_simplify.elapsed().as_secs_f64(),
    );
    (table, hint)
}

/// The coalescing memory guard (#449): what the candidate lines may reach
/// before joining is skipped.
#[derive(Debug, Clone, Copy)]
pub(super) struct CoalesceGuard {
    /// Lines: [`ConvertOptions::coalesce_ceiling`], never above what one
    /// level's chaining can index ([`super::coalesce::MAX_CHAIN_LINES`]), so
    /// `usize::MAX` ("never guard") skips coalescing on a larger input
    /// instead of panicking in the join.
    max_rows: usize,
    /// The geometry those lines retain: the ceiling ×
    /// [`COALESCE_NOMINAL_BYTES_PER_LINE`], saturating.
    max_bytes: u64,
    /// The memory the join must fit once the lines pass
    /// [`BOUNDED_COALESCE_MAX_LEVEL_ROWS`]; `None` when the caller named the
    /// ceiling (#964).
    memory: Option<u64>,
}

impl CoalesceGuard {
    pub(super) fn new(options: &ConvertOptions, budget: &super::memory::MemoryBudget) -> Self {
        let ceiling = options.coalesce_ceiling();
        Self {
            max_rows: ceiling.min(super::coalesce::MAX_CHAIN_LINES),
            max_bytes: (ceiling as u64).saturating_mul(COALESCE_NOMINAL_BYTES_PER_LINE),
            memory: options
                .coalesce_max_level_rows
                .is_none()
                .then(|| budget.allowance(options.profile)),
        }
    }

    /// The memory limb alone: `(needed, held)` when the join does not fit.
    fn short_of_memory(&self, lines: usize, bytes: u64) -> Option<(u64, u64)> {
        let floor = BOUNDED_COALESCE_MAX_LEVEL_ROWS;
        let small = lines <= floor && bytes <= floor as u64 * COALESCE_NOMINAL_BYTES_PER_LINE;
        let needed = super::coalesce::chain_stage_price(lines, bytes);
        self.memory
            .filter(|&held| !small && needed > held)
            .map(|held| (needed, held))
    }

    /// Whether these totals skip coalescing. Every limb only grows with the
    /// totals, so a scan may stop collecting at the first trip.
    pub(super) fn trips(&self, lines: usize, bytes: u64) -> bool {
        lines > self.max_rows
            || bytes > self.max_bytes
            || self.short_of_memory(lines, bytes).is_some()
    }
}

/// Whether coalescing is effectively active for this conversion: enabled,
/// and the candidate lines fit the memory guard — **every** limb of it, the
/// row count and the geometry bytes those rows retain, and the run's memory
/// when the ceiling is the default ([`CoalesceGuard`], #449). Logs when the guard trips (the file
/// still carries the `coalesced_count` column, all 1, and the coalescing
/// provenance).
///
/// Pure in its inputs: both engines evaluate it over the same two totals
/// (the streaming engine additionally stops *collecting* as soon as the
/// running totals cross, which is why its totals are still exact — see
/// [`super::stream`]), so the verdict — and therefore the output — is
/// identical between them and across read-batch sizes.
pub(super) fn coalesce_effective(
    options: &ConvertOptions,
    budget: &super::memory::MemoryBudget,
    num_lines: usize,
    line_bytes: u64,
    diagnostics: &crate::diagnostics::Diagnostics,
) -> bool {
    if !options.coalesce_lines {
        return false;
    }
    let guard = CoalesceGuard::new(options, budget);
    if !guard.trips(num_lines, line_bytes) {
        return true;
    }
    let (max_rows, max_bytes) = (guard.max_rows, guard.max_bytes);
    diagnostics.warn(if num_lines > max_rows || line_bytes > max_bytes {
        coalesce_skipped_message(num_lines, line_bytes, max_rows, max_bytes)
    } else {
        let (needed, held) = guard
            .short_of_memory(num_lines, line_bytes)
            .unwrap_or_default();
        format!(
            "coalescing skipped: joining {num_lines} candidate line(s) needs about {} and this \
             run may hold {}. Coarse levels keep the lines unjoined. To join them anyway, set \
             --coalesce-max-level-rows {DEFAULT_COALESCE_MAX_LEVEL_ROWS}, or give the run more \
             memory (--memory-limit). Output keeps the coalesced_count column (all 1).",
            human_bytes(needed),
            human_bytes(held),
        )
    });
    false
}

/// The "coalescing skipped" warning (pure, so its wording is unit-testable):
/// names the limb(s) that tripped — line count, retained geometry, or both
/// — with both totals against both ceilings in [`human_bytes`] units.
fn coalesce_skipped_message(
    num_lines: usize,
    line_bytes: u64,
    max_rows: usize,
    max_bytes: u64,
) -> String {
    let rows_over = num_lines > max_rows;
    let bytes_over = line_bytes > max_bytes;
    // Rounded units can collide ("1.00 MiB … ceiling 1.00 MiB"); fall back
    // to exact byte counts whenever they would.
    let (mut shown_line_bytes, mut shown_max_bytes) =
        (human_bytes(line_bytes), human_bytes(max_bytes));
    if shown_line_bytes == shown_max_bytes {
        shown_line_bytes = format!("{line_bytes} B");
        shown_max_bytes = format!("{max_bytes} B");
    }
    let limb = match (rows_over, bytes_over) {
        (true, true) => "line count AND retained-geometry limbs",
        (true, false) => "line-count limb",
        _ => "retained-geometry limb",
    };
    format!(
        "coalescing skipped: the {limb} of the memory guard tripped — {num_lines} candidate \
         line(s) (ceiling {max_rows}) retaining {} of modelled geometry (ceiling {}, i.e. \
         --coalesce-max-level-rows × {COALESCE_NOMINAL_BYTES_PER_LINE} B). Chaining holds a \
         level's line geometries in memory; near-canonical levels this large need coalescing \
         least. Raise --coalesce-max-level-rows to coalesce anyway (it scales both limbs, and \
         memory with them). Output keeps the coalesced_count column (all 1).",
        shown_line_bytes, shown_max_bytes,
    )
}

/// Format a byte count for a log line: exact below 1 KiB, else three
/// significant figures in the largest binary unit that keeps the value ≥ 1
/// ("1.05 MiB", "28.5 KiB", "977 MiB") — never a bare rounded "1 MiB".
pub(super) fn human_bytes(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["KiB", "MiB", "GiB", "TiB"];
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut v = bytes as f64 / 1024.0;
    let mut unit = 0;
    while v >= 1024.0 && unit + 1 < UNITS.len() {
        v /= 1024.0;
        unit += 1;
    }
    let unit = UNITS[unit];
    if v < 10.0 {
        format!("{v:.2} {unit}")
    } else if v < 100.0 {
        format!("{v:.1} {unit}")
    } else {
        format!("{v:.0} {unit}")
    }
}

/// A resolved entry-zoom ladder: what the assignment consumes and what the
/// footer records (#364, #446).
pub(super) struct ResolvedEntryZoom {
    /// Entry level per input row, parallel to the ladder column's values;
    /// `None` where the ladder has no opinion.
    pub(super) levels: Vec<Option<u8>>,
    /// The footer's `generalization.entry_zoom` block, or `None` when the
    /// ladder placed no feature.
    pub(super) provenance: Option<EntryZoomProvenance>,
}

/// Resolve the per-feature entry levels for a conversion (#364), or `None`
/// when no ladder was requested.
///
/// Shared by both pipelines so the ladder is derived once, the same way: the
/// column is looked up by name (following any #288 rename, since `options` is
/// already rewritten by then), its values extracted with the same numeric
/// coercion `--sort-key` uses, and the rungs mapped onto the level plan.
pub(super) fn resolve_entry_levels(
    options: &ConvertOptions,
    column_values: &[Option<f64>],
    level_specs: &[(f64, Option<u8>)],
    diagnostics: &crate::diagnostics::Diagnostics,
) -> Result<Option<ResolvedEntryZoom>, ConvertError> {
    let Some(spec) = &options.entry_zoom else {
        return Ok(None);
    };
    let level_zooms: Vec<Option<u8>> = level_specs.iter().map(|(_, z)| *z).collect();
    let ladder = build_ladder(spec, column_values, &level_zooms).map_err(|e| {
        InvalidOption::EntryZoomLadder {
            message: e.to_string(),
        }
    })?;
    let levels = entry_levels(&ladder, column_values, &level_zooms);
    let placed = levels.iter().filter(|l| l.is_some()).count();
    log::info!(
        "[assign] entry-zoom ladder on {:?}: {} rung(s) {:?}; {placed} of {} feature(s) placed",
        spec.column,
        ladder.len(),
        ladder.to_map(),
        column_values.len(),
    );
    // The ladder admits a feature to a level; write-time simplification then
    // decides what its geometry becomes there. With the drop default, a
    // feature whose geometry falls below the level tolerance is deleted — and
    // for a ladder those are exactly the features the caller asked for, since
    // the whole premise is that the strongest signal is the smallest geometry.
    // Orthogonal mechanisms, so this warns rather than overriding; the CLI
    // composes them by defaulting `--collapse` on alongside a ladder.
    if matches!(options.simplify.collapse, CollapseMode::Drop)
        && options.simplify.factor_for(true) > 0.0
    {
        diagnostics.warn(
            "[assign] entry-zoom ladder with --collapse off: a laddered feature \
             admitted to a coarse level is still DROPPED there if its geometry \
             simplifies below that level's tolerance, which is the usual case for \
             the small-but-strong features a ladder exists to promote. Pass \
             --collapse (representative point) or --collapse-square to keep them, \
             or --simplify-factor 0 to disable simplification."
                .to_owned(),
        );
    }
    // Likewise the per-level density budget, which runs after assignment and
    // sheds the lowest-priority survivors. Its priority is geometry-ranked
    // unless a sort key says otherwise — the same inversion the ladder exists
    // to correct — so it can undo the promotion feature by feature.
    if options.density.enabled && options.sort_key.is_none() {
        diagnostics.warn(
            "[assign] entry-zoom ladder with the density budget on and no \
             --sort-key: the budget caps each level and sheds its lowest-priority \
             survivors by SIZE, which can drop the small-but-strong features the \
             ladder just promoted. Pass --no-density-drop, or --sort-key on the \
             same column so the budget ranks the way the ladder does."
                .to_owned(),
        );
    }
    let provenance = (placed > 0).then(|| entry_zoom_provenance(spec, &ladder, &level_zooms));
    Ok(Some(ResolvedEntryZoom { levels, provenance }))
}

/// The footer's entry-zoom ladder provenance (#446), built from the RESOLVED
/// ladder: the rungs that matched the column's data, keyed by the matched
/// value, not the rungs as requested. A requested rung that named no value
/// was dropped by [`build_ladder`] and does not appear.
///
/// A `dense-rank` block also carries the zoom span the ranks were laid over,
/// taken from the planned levels, because the footer's own `levels` omit
/// empty levels and a zoom ceiling's cut ones. The rung map is omitted past
/// [`MAX_PROVENANCE_RANKS`] rungs, as `ranking.ranks` is; `rung_count` still
/// says how many there were.
fn entry_zoom_provenance(
    spec: &EntryZoomSpec,
    ladder: &EntryZoomLadder,
    level_zooms: &[Option<u8>],
) -> EntryZoomProvenance {
    let (mode, step, span) = match spec.kind {
        EntryZoomKind::DenseRank { step } => {
            ("dense-rank", Some(step), Some(dense_rank_span(level_zooms)))
        }
        EntryZoomKind::Explicit(_) => ("explicit", None, None),
    };
    EntryZoomProvenance {
        mode: mode.to_string(),
        column: spec.column.clone(),
        step,
        base_zoom: span.map(|(base, _)| base),
        max_zoom: span.map(|(_, max)| max),
        rung_count: ladder.len(),
        rungs: (ladder.len() <= MAX_PROVENANCE_RANKS).then(|| ladder.to_map()),
    }
}

/// Build informative generalization provenance (§3.5) from the emitted gsds.
pub(super) fn build_generalization(
    gsds: &[f64],
    options: &ConvertOptions,
    ranking: RankingProvenance,
    renames: &[(String, String)],
) -> Generalization {
    let levels = gsds
        .iter()
        .map(|&gsd_m| GeneralizationLevel {
            simplify_tolerance_m: match options.mode {
                // The coarser of the two defaults, which bounds both.
                Mode::Duplicating => options.simplify.factor_for(false) * gsd_m,
                Mode::Partitioning => 0.0,
            },
            thinning_factor: options.assign.polygon_thinning,
            visibility_gate_m: options.assign.polygon_visibility * gsd_m,
            geometry_types: Vec::new(),
        })
        .collect();
    Generalization {
        engine: format!("tylertoo {}", env!("CARGO_PKG_VERSION")),
        line_thinning: (options.assign.line_thinning != super::level::UNRECORDED_LINE_THINNING)
            .then_some(options.assign.line_thinning),
        // Only record the base when it deviates from the default: a default run
        // then produces a byte-identical footer to before this knob existed
        // (the levels[].gsd already imply the default base, §5.2 / Q6).
        gsd_base: if options.gsd_base == GSD_TILE_BASE {
            None
        } else {
            Some(options.gsd_base)
        },
        levels,
        // Recorded only when cascading applied (#218, duplicating default):
        // a --no-cascade run omits the member so its footer stays
        // byte-identical to pre-cascade output. Partitioning never
        // simplifies, so it never cascades.
        cascade: if matches!(options.mode, Mode::Duplicating) && options.simplify.cascade {
            Some(true)
        } else {
            None
        },
        // Recorded only when a below-tolerance collapse disposition other
        // than the drop default was requested (`--collapse` /
        // `--collapse-square`, #279); a default run emits a byte-identical
        // footer to before this field existed.
        collapse: match options.simplify.collapse {
            CollapseMode::Drop => None,
            mode => Some(
                match mode {
                    CollapseMode::Point => "point",
                    CollapseMode::Square | CollapseMode::Auto => "square",
                    CollapseMode::Drop => unreachable!(),
                }
                .to_string(),
            ),
        },
        // Recorded only when zoom-band representation overrides were
        // requested (#317 / #279); a band-free run emits a byte-identical
        // footer to before this feature existed.
        representation: if options.representation.is_empty() {
            None
        } else {
            Some(
                options
                    .representation
                    .iter()
                    .map(|b| RepresentationBandProvenance {
                        zooms: [b.min_zoom, b.max_zoom],
                        repr: b.repr.as_str().to_string(),
                    })
                    .collect(),
            )
        },
        ranking: Some(ranking),
        // The resolved ladder is known only after pass 1 (or from a loaded
        // plan); the engines stamp it once the writer options exist (#446).
        entry_zoom: None,
        // Record the density budget only when it was applied; a disabled run
        // omits the block so its footer matches pre-Q2 output.
        density_drop: if options.density.enabled {
            Some(DensityProvenance {
                drop_rate: options.density.drop_rate,
                drop_lines: options.density.kinds.lines,
                drop_polygons: options.density.kinds.polygons,
                gamma: options.density.gamma,
                supercell_gsd_factor: SUPERCELL_GSD_FACTOR,
            })
        } else {
            None
        },
        // Recorded only when coalescing was requested; a non-coalesced run
        // emits a byte-identical footer to before this feature existed.
        coalescing: if options.coalesce_lines {
            Some(CoalescingProvenance {
                enabled: true,
                snap_tolerance_gsd_factor: options.coalesce_snap,
                // §13.4 (v0.2.0): the junction-continuation threshold and the
                // per-level candidate ceiling are REQUIRED provenance so the
                // generalization is reproducible from the file alone.
                junction_angle: Some(options.coalesce_junction_angle),
                // The default, not the profile's share of it: the output of a
                // line set that joins either way is the same under both.
                max_level_rows: Some(
                    options
                        .coalesce_max_level_rows
                        .unwrap_or(DEFAULT_COALESCE_MAX_LEVEL_ROWS) as u64,
                ),
                coalesced_count_column: COALESCED_COUNT_COLUMN.to_string(),
                // Known only once the chain tables are built, which happens
                // after the writer (and so this block) exists: pass 2 fills
                // it in via `record_coalesce_merged` before the footer is
                // written.
                merged: None,
            })
        } else {
            None
        },
        // Recorded only when clustering was applied; a non-clustered run emits
        // a byte-identical footer to before this feature existed.
        clustering: clustering_provenance(options),
        // #359: record which source columns were moved aside for a reserved
        // overview column, so the export can publish them under the name the
        // caller's data actually had. Absent when nothing collided, keeping
        // those footers byte-identical to before this field existed.
        renamed_columns: if renames.is_empty() {
            None
        } else {
            Some(
                renames
                    .iter()
                    .map(|(old, new)| (new.clone(), old.clone()))
                    .collect(),
            )
        },
        // #541: set by the streaming pipeline only when a zoom ceiling
        // actually truncated the level plan (see `Generalization::zoom_ceiling`).
        zoom_ceiling: None,
    }
}

/// The footer's clustering block; `None` when clustering is off.
pub(crate) fn clustering_provenance(options: &ConvertOptions) -> Option<ClusteringProvenance> {
    options.cluster.then(|| ClusteringProvenance {
        enabled: true,
        point_count_column: POINT_COUNT_COLUMN.to_string(),
        accumulated: options
            .accumulate
            .iter()
            .map(|s| AccumulatedColumn {
                column: s.column.clone(),
                op: s.op.as_str().to_string(),
            })
            .collect(),
        // Known only after pass 1; `create_level_writer` fills it in.
        categories: None,
    })
}

/// Whether any chain table joined two or more segments (#379 / #541 review).
pub(super) fn coalesce_table_merged(table: &CoalesceTable) -> bool {
    table.values().any(|&(_, count)| count > 1)
}

/// Record the #541-review `merged` flag on a generalization block's
/// coalescing provenance, when that block is present.
pub(super) fn record_coalesce_merged(generalization: Option<&mut Generalization>, merged: bool) {
    if let Some(c) = generalization.and_then(|g| g.coalescing.as_mut()) {
        c.merged = Some(merged);
    }
}

/// Provenance for a categorical class ranking, echoing the map when small.
/// The footer shape is a JSON object map (spec §3.5 v0.2.0), so the ordered
/// pair list collapses into a `BTreeMap` here.
pub(super) fn class_ranking_provenance(mode: &str, cr: &ClassRanking) -> RankingProvenance {
    let ranks = if cr.ranks.len() <= MAX_PROVENANCE_RANKS {
        Some(cr.ranks.iter().cloned().collect())
    } else {
        None
    };
    RankingProvenance {
        mode: mode.to_string(),
        column: Some(cr.column.clone()),
        ranks,
        unknown_rank: Some(cr.unknown_rank),
    }
}

/// Map each row's string value to its class priority. Null values → `None`
/// (they lose to every ranked feature). A present-but-unranked value maps to
/// [`ClassRanking::unknown_rank`].
pub(super) fn extract_class_ranks(
    col: &dyn Array,
    ranking: &ClassRanking,
) -> Result<Vec<Option<f64>>, ConvertError> {
    use arrow_array::cast::AsArray;

    let map: HashMap<&str, f64> = ranking
        .ranks
        .iter()
        .map(|(k, v)| (k.as_str(), *v))
        .collect();
    let n = col.len();

    macro_rules! collect_str {
        ($arr:expr) => {{
            let a = $arr;
            (0..n)
                .map(|i| {
                    if a.is_null(i) {
                        None
                    } else {
                        Some(*map.get(a.value(i)).unwrap_or(&ranking.unknown_rank))
                    }
                })
                .collect()
        }};
    }

    match col.data_type() {
        DataType::Utf8 => Ok(collect_str!(col.as_string::<i32>())),
        DataType::LargeUtf8 => Ok(collect_str!(col.as_string::<i64>())),
        other => Err(ConvertError::ClassRankColumnNotString {
            name: ranking.column.clone(),
            data_type: format!("{other:?}"),
        }),
    }
}

/// Auto-detect an Overture places `confidence` column: a Float32/Float64 column
/// named `confidence` (case-insensitive), applied only when the dataset is
/// predominantly points. Returns `(column index, column name)`.
#[cfg(test)]
fn find_confidence_column(
    schema: &Schema,
    geometries: &[Geometry<f64>],
) -> Option<(usize, String)> {
    if geometries.is_empty() {
        return None;
    }
    let points = geometries
        .iter()
        .filter(|g| matches!(feature_kind(g), FeatureKind::Point))
        .count();
    // Require a point majority; confidence ranking is a points convention.
    if points * 2 < geometries.len() {
        return None;
    }
    for (idx, f) in schema.fields().iter().enumerate() {
        if is_confidence_candidate(f) {
            return Some((idx, f.name().clone()));
        }
    }
    None
}

/// Fill each level report's byte sizes by summing its row-group band from the
/// output file's Parquet footer.
pub(super) fn fill_level_bytes(
    output_path: &Path,
    meta: &super::level::OverviewsMeta,
    reports: &mut [LevelReport],
) -> Result<(), ConvertError> {
    let file = std::fs::File::open(output_path)?;
    let pmeta = tylertoo_io::read_parquet_metadata(&file)?;

    let mut start = 0usize;
    for (level, report) in meta.levels.iter().zip(reports.iter_mut()) {
        let end = level.row_group_end as usize;
        let mut uncompressed = 0i64;
        let mut compressed = 0i64;
        for rg in start..=end {
            let rgm = pmeta.row_group(rg);
            uncompressed += rgm.total_byte_size();
            compressed += rgm.compressed_size();
        }
        report.uncompressed_bytes = uncompressed;
        report.compressed_bytes = compressed;
        start = end + 1;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Nested collections flatten into their parent, members in order, at
    /// any depth; anything without a nested collection is left alone.
    #[test]
    fn flatten_nested_collections_keeps_every_member_in_order() {
        use geo::{point, GeometryCollection};
        let p = |x: f64| Geometry::Point(point!(x: x, y: 0.0));
        let gc = |members: Vec<Geometry<f64>>| {
            Geometry::GeometryCollection(GeometryCollection::new_from(members))
        };

        let nested = gc(vec![
            p(0.0),
            gc(vec![p(1.0), gc(vec![]), gc(vec![p(2.0), p(3.0)])]),
            p(4.0),
        ]);
        assert_eq!(
            flatten_nested_collections(&nested),
            Some(gc(vec![p(0.0), p(1.0), p(2.0), p(3.0), p(4.0)]))
        );

        let mut deep = p(9.0);
        for _ in 0..1_000 {
            deep = gc(vec![deep]);
        }
        assert_eq!(flatten_nested_collections(&deep), Some(gc(vec![p(9.0)])));

        assert_eq!(flatten_nested_collections(&gc(vec![p(0.0), p(1.0)])), None);
        assert_eq!(flatten_nested_collections(&p(0.0)), None);
    }

    /// #428: NaN is how plenty of sources spell nodata in a float column, and
    /// it is not a value anything can rank — `Priority::beats` returns false
    /// in BOTH directions for it, which is not a strict weak order. Sort-key
    /// extraction files a non-finite value under "missing key", the same
    /// place a null goes, so no comparator ever sees one.
    #[test]
    fn extract_sort_keys_files_non_finite_under_missing() {
        use arrow_array::{Float32Array, Float64Array, Int64Array};

        let col = Float64Array::from(vec![
            Some(1.0),
            Some(f64::NAN),
            Some(f64::INFINITY),
            Some(f64::NEG_INFINITY),
            None,
            Some(2.0),
        ]);
        assert_eq!(
            extract_sort_keys(&col),
            vec![Some(1.0), None, None, None, None, Some(2.0)],
            "a NaN / infinite sort key ranks as a missing key"
        );

        let col = Float32Array::from(vec![Some(1.0f32), Some(f32::NAN)]);
        assert_eq!(
            extract_sort_keys(&col),
            vec![Some(1.0), None],
            "f32 columns widen to f64 and keep the same rule"
        );

        // Integers cannot be non-finite: unchanged.
        let col = Int64Array::from(vec![Some(-1i64), None, Some(7)]);
        assert_eq!(extract_sort_keys(&col), vec![Some(-1.0), None, Some(7.0)]);
    }

    // --- #553: name WHERE an out-of-range drop came from -------------------

    fn point_feature(index: usize, x: f64, y: f64) -> AssignFeature {
        AssignFeature {
            index,
            bbox: [x, y, x, y],
            kind: FeatureKind::Point,
            sort_key: None,
            entry_level: None,
        }
    }

    /// The offending coordinate is the one that actually exceeds the CRS's
    /// range, and for a feature over more than one edge, the one exceeded by
    /// the largest margin.
    #[test]
    fn out_of_range_coordinate_names_the_worst_edge() {
        // Longitude past the one-world wrap the export applies (#342).
        assert_eq!(
            out_of_range_coordinate(&[179.0, 10.0, 600.5, 20.0], Crs::Epsg4326),
            ("lon", 600.5)
        );
        // A dateline a5 cell overhangs ±180° but wraps, so its longitude is
        // no offence; the latitude is.
        assert_eq!(
            out_of_range_coordinate(&[179.0, 10.0, 180.548, 95.0], Crs::Epsg4326),
            ("lat", 95.0)
        );
        // Even when the overhang is the bigger number: 10° past +180° wraps,
        // 5° past -90° does not.
        assert_eq!(
            out_of_range_coordinate(&[-10.0, -95.0, 190.0, 10.0], Crs::Epsg4326),
            ("lat", -95.0)
        );
        // Latitude out of range instead.
        assert_eq!(
            out_of_range_coordinate(&[-10.0, -95.0, 10.0, -80.0], Crs::Epsg4326),
            ("lat", -95.0)
        );
        // Both edges violated: the larger excess wins (560 - 540 = 20 vs.
        // 95 - 90 = 5).
        assert_eq!(
            out_of_range_coordinate(&[-10.0, -95.0, 560.0, 10.0], Crs::Epsg4326),
            ("lon", 560.0)
        );
        // EPSG:3857 uses x/y, not lon/lat.
        let over = 3.0 * WEBMERC_HALF_M + 1000.0;
        assert_eq!(
            out_of_range_coordinate(&[0.0, 0.0, over, 0.0], Crs::Epsg3857),
            ("x", over)
        );
    }

    /// [`BboxTally`] collects the first [`OUT_OF_RANGE_EXEMPLAR_CAP`]
    /// out-of-range rows and their offending coordinate — and stops there,
    /// so a run with millions of offenders does not grow an unbounded `Vec`.
    #[test]
    fn bbox_tally_caps_exemplars_and_names_rows() {
        let mut features = vec![point_feature(0, 10.0, 10.0)]; // in range
                                                               // Five out-of-range features at rows 1, 2, 3, 4, 5.
        for row in 1..=5usize {
            features.push(point_feature(row, 540.0 + row as f64 * 0.1, 10.0));
        }
        let mut tally = BboxTally::default();
        for f in &features {
            tally.observe(&f.bbox, &f.bbox, Crs::Epsg4326, f.index);
        }
        let tallies = tally
            .finish(features.len(), Crs::Epsg4326, &|i| (None, i))
            .expect("not all lost");
        assert_eq!(tallies.out_of_range, 5);
        assert_eq!(
            tallies.out_of_range_exemplars.len(),
            OUT_OF_RANGE_EXEMPLAR_CAP,
            "capped even though 5 features are out of range"
        );
        let rows: Vec<usize> = tallies
            .out_of_range_exemplars
            .iter()
            .map(|e| e.row)
            .collect();
        assert_eq!(rows, vec![1, 2, 3]);
        assert_eq!(tallies.out_of_range_exemplars[0].axis, "lon");
    }

    /// #644: [`BboxTally`] counts the features past ±180° that the export
    /// wraps, apart from the losses, and names the first few in file order
    /// across merged chunks.
    #[test]
    fn bbox_tally_counts_wrapped_features_apart_from_losses() {
        let mut features = vec![point_feature(0, 10.0, 10.0)]; // in range
        for row in 1..=4usize {
            features.push(point_feature(row, 180.0 + row as f64, 10.0));
        }
        features.push(point_feature(5, -181.5, 10.0)); // west overhang
        features.push(point_feature(6, 600.0, 10.0)); // lost, not wrapped
        let mut tally = BboxTally::default();
        for f in &features {
            tally.observe(&f.bbox, &f.bbox, Crs::Epsg4326, f.index);
        }
        let t = tally
            .clone()
            .finish(features.len(), Crs::Epsg4326, &|i| (None, i))
            .expect("not all lost");
        assert_eq!((t.wrapped, t.out_of_range), (5, 1));
        let named: Vec<(usize, &str, f64)> = t
            .wrapped_exemplars
            .iter()
            .map(|e| (e.row, e.axis, e.value))
            .collect();
        assert_eq!(
            named,
            vec![(1, "lon", 181.0), (2, "lon", 182.0), (3, "lon", 183.0)]
        );

        // Merged chunks keep file order and the cap.
        let mut first = BboxTally::default();
        first.observe(
            &[-181.5, 0.0, -181.5, 0.0],
            &[-181.5, 0.0, -181.5, 0.0],
            Crs::Epsg4326,
            0,
        );
        let mut merged = BboxTally::default();
        merged.merge(&first, 0);
        merged.merge(&tally, 10);
        let t = merged
            .finish(17, Crs::Epsg4326, &|i| (None, i))
            .expect("not all lost");
        assert_eq!(t.wrapped, 6);
        let rows: Vec<usize> = t.wrapped_exemplars.iter().map(|e| e.row).collect();
        assert_eq!(rows, vec![0, 11, 12]);
        assert_eq!(t.wrapped_exemplars[0].value, -181.5, "the west edge");
    }

    /// The filter path reads the same columns but must NOT lose ±inf: it is a
    /// perfectly comparable value there, and dropping it would be a silent
    /// data loss of its own. Only NaN — which no comparison can answer — is
    /// read as "no value" (UNKNOWN under the filter's Kleene logic).
    #[test]
    fn extract_numeric_values_keeps_infinities_but_not_nan() {
        use arrow_array::Float64Array;

        let col = Float64Array::from(vec![
            Some(1.0),
            Some(f64::NAN),
            Some(f64::INFINITY),
            Some(f64::NEG_INFINITY),
            None,
        ]);
        assert_eq!(
            extract_numeric_values(&col),
            vec![
                Some(1.0),
                None,
                Some(f64::INFINITY),
                Some(f64::NEG_INFINITY),
                None
            ]
        );
    }

    /// #274: proptest pinning `scan_feature` byte-equivalent to the three
    /// functions it fuses (`usable_geometry` + `geometry_bbox` + `feature_kind`).
    /// Generates points/lines/polygons/multis with holes and occasional
    /// non-finite/empty coords, exercising every parity edge (exterior-only
    /// polygon bbox, all-coords finiteness, empty-exterior → 0-bbox).
    mod scan_feature_props {
        use super::super::{feature_kind, geometry_bbox, scan_feature, usable_geometry};
        use geo::{Geometry, LineString, MultiLineString, MultiPolygon, Point, Polygon};
        use proptest::prelude::*;

        #[cfg(test)]
        fn any_f64() -> impl Strategy<Value = f64> {
            prop_oneof![
                8 => -1.0e6f64..1.0e6f64,
                // Signed zeros: which of the two a min/max keeps depends on
                // the order the coordinates are visited in (#650).
                2 => prop_oneof![Just(0.0), Just(-0.0)],
                1 => Just(f64::NAN),
                1 => prop_oneof![Just(f64::INFINITY), Just(f64::NEG_INFINITY)],
            ]
        }
        fn any_coord() -> impl Strategy<Value = geo::Coord<f64>> {
            (any_f64(), any_f64()).prop_map(|(x, y)| geo::Coord { x, y })
        }
        fn any_ring() -> impl Strategy<Value = LineString<f64>> {
            proptest::collection::vec(any_coord(), 0..6).prop_map(LineString::new)
        }
        fn any_polygon() -> impl Strategy<Value = Polygon<f64>> {
            (any_ring(), proptest::collection::vec(any_ring(), 0..3))
                .prop_map(|(ext, ints)| Polygon::new(ext, ints))
        }
        #[cfg(test)]
        pub(super) fn any_geometry() -> impl Strategy<Value = Geometry<f64>> {
            prop_oneof![
                any_coord().prop_map(|c| Geometry::Point(Point::from(c))),
                proptest::collection::vec(any_coord(), 0..5)
                    .prop_map(|cs| Geometry::MultiPoint(cs.into_iter().map(Point::from).collect())),
                any_ring().prop_map(Geometry::LineString),
                proptest::collection::vec(any_ring(), 0..3)
                    .prop_map(|ls| Geometry::MultiLineString(MultiLineString::new(ls))),
                any_polygon().prop_map(Geometry::Polygon),
                proptest::collection::vec(any_polygon(), 0..3)
                    .prop_map(|ps| Geometry::MultiPolygon(MultiPolygon::new(ps))),
            ]
        }

        proptest! {
            #[test]
            fn scan_feature_matches_components(g in any_geometry()) {
                let expected = if usable_geometry(&g) {
                    Some((feature_kind(&g), geometry_bbox(&g)))
                } else {
                    None
                };
                prop_assert_eq!(scan_feature(&g), expected);
            }
        }
    }

    /// #650: pass 1 scans each geometry where it lies (`geo_traits` over the
    /// GeoArrow scalar) instead of building a `geo::Geometry` first. The
    /// in-place scan must give, bit for bit, what the old path gave: convert
    /// with `try_to_geometry`, then `scan_feature`.
    mod scan_feature_traits_props {
        use super::super::{scan_feature, scan_feature_traits, FeatureKind};
        use crate::batch_processor::{visit_geoarrow_array, GeoArrowVisitor};
        use geo::{Geometry, GeometryCollection, LineString, Polygon};
        use geo_traits::to_geo::ToGeoGeometry;
        use geo_traits::{GeometryCollectionTrait, GeometryTrait};
        use geoarrow::array::WkbArray;
        use geoarrow::datatypes::WkbType;
        use geoarrow_array::{GeoArrowArray, GeoArrowArrayAccessor};
        use proptest::prelude::*;
        use std::sync::Arc;

        type Scan = Option<(FeatureKind, [u64; 4])>;

        fn bits(s: Option<(FeatureKind, [f64; 4])>) -> Scan {
            s.map(|(k, b)| (k, b.map(f64::to_bits)))
        }

        /// The old pass-1 result and the in-place one for one WKB value,
        /// read the way a GeoParquet WKB column is read.
        fn both(wkb: &[u8]) -> (Scan, Scan) {
            let array = WkbArray::from((
                arrow_array::BinaryArray::from_vec(vec![wkb]),
                WkbType::default(),
            ));
            let item = array.value(0).expect("test WKB parses");
            let old = item.try_to_geometry().and_then(|g| scan_feature(&g));
            (bits(old), bits(scan_feature_traits(&item)))
        }

        /// geozero, not `crate::wkb`: the strategies generate polygons with an
        /// empty exterior and holes, which geozero writes as valid WKB (an
        /// empty first ring) and the `wkb` writer cannot (#754).
        fn wkb_of(g: &Geometry<f64>) -> Vec<u8> {
            use geozero::{CoordDimensions, ToWkb};
            g.to_wkb(CoordDimensions::xy()).expect("encode")
        }

        fn le(v: f64) -> [u8; 8] {
            v.to_le_bytes()
        }

        /// Little-endian ISO WKB header: byte order + type code.
        fn header(code: u32) -> Vec<u8> {
            let mut b = vec![1u8];
            b.extend_from_slice(&code.to_le_bytes());
            b
        }

        fn point_wkb(x: f64, y: f64) -> Vec<u8> {
            let mut b = header(1);
            b.extend_from_slice(&le(x));
            b.extend_from_slice(&le(y));
            b
        }

        /// The #274 generator, plus empty points (`POINT(NaN NaN)`, as WKB
        /// and native arrays spell them) and GeometryCollections, nested up
        /// to two deep, of both. The #274 generator alone makes an empty
        /// point only when both axes draw NaN, too rarely to reach one
        /// inside a collection.
        #[cfg(test)]
        fn any_geometry() -> impl Strategy<Value = Geometry<f64>> {
            let leaf = prop_oneof![
                8 => super::scan_feature_props::any_geometry(),
                1 => Just(Geometry::Point(geo::Point::new(f64::NAN, f64::NAN))),
            ];
            leaf.prop_recursive(2, 12, 4, |inner| {
                proptest::collection::vec(inner, 0..4)
                    .prop_map(|gs| Geometry::GeometryCollection(GeometryCollection::new_from(gs)))
            })
        }

        proptest! {
            #[test]
            fn in_place_scan_matches_decode_then_scan(g in any_geometry()) {
                let (old, new) = both(&wkb_of(&g));
                prop_assert_eq!(new, old);
            }
        }

        /// WKB spells an empty point `POINT(NaN NaN)`. `try_to_geometry`
        /// gives `None` for it wherever it sits, so the whole row is
        /// unusable, even when its other members are fine.
        #[test]
        fn empty_point_anywhere_makes_the_row_unusable() {
            let empty = point_wkb(f64::NAN, f64::NAN);
            let fine = point_wkb(1.0, 2.0);
            let mut multi = header(4);
            multi.extend_from_slice(&2u32.to_le_bytes());
            multi.extend_from_slice(&fine);
            multi.extend_from_slice(&empty);
            let mut gc = header(7);
            gc.extend_from_slice(&2u32.to_le_bytes());
            gc.extend_from_slice(&fine);
            gc.extend_from_slice(&empty);
            for wkb in [empty, multi, gc] {
                assert_eq!(both(&wkb), (None, None));
            }
        }

        /// Z, M and ZM coordinates scan on x/y alone, as the decoder does.
        #[test]
        fn z_and_m_coordinates_scan_on_xy() {
            for (code, extra) in [(1001u32, 1usize), (2001, 1), (3001, 2)] {
                let mut wkb = header(code);
                wkb.extend_from_slice(&le(3.0));
                wkb.extend_from_slice(&le(-4.0));
                for _ in 0..extra {
                    wkb.extend_from_slice(&le(f64::NAN));
                }
                let (old, new) = both(&wkb);
                assert_eq!(new, old, "type {code}");
                assert_eq!(
                    new,
                    Some((FeatureKind::Point, [3.0, -4.0, 3.0, -4.0].map(f64::to_bits)))
                );
            }
        }

        /// A polygon's bbox is its exterior's alone, while finiteness covers
        /// every ring, and an empty polygon is unusable.
        #[test]
        fn polygon_rings_split_bbox_from_finiteness() {
            let ring = |cs: &[(f64, f64)]| LineString::from(cs.to_vec());
            let ext = ring(&[(0.0, 0.0), (1.0, 0.0), (1.0, 1.0), (0.0, 0.0)]);
            let outside = ring(&[(5.0, 5.0), (6.0, 5.0), (6.0, 6.0), (5.0, 5.0)]);
            let nan_hole = ring(&[(0.2, 0.2), (f64::NAN, 0.3), (0.3, 0.3), (0.2, 0.2)]);
            let cases = [
                Polygon::new(ext.clone(), vec![outside]),
                Polygon::new(ext, vec![nan_hole]),
                Polygon::new(LineString::new(vec![]), vec![]),
            ];
            let (old, new) = both(&wkb_of(&Geometry::Polygon(cases[0].clone())));
            assert_eq!(new, old);
            assert_eq!(
                new,
                Some((FeatureKind::Polygon, [0.0, 0.0, 1.0, 1.0].map(f64::to_bits)))
            );
            for p in &cases[1..] {
                assert_eq!(both(&wkb_of(&Geometry::Polygon(p.clone()))), (None, None));
            }
        }

        /// The first of two equal-valued signed zeros wins min and max under
        /// strict compares; the in-place scan keeps the visiting order.
        #[test]
        fn signed_zero_order_is_preserved() {
            for (a, b) in [(0.0, -0.0), (-0.0, 0.0)] {
                let ls = Geometry::LineString(LineString::from(vec![(a, a), (b, b)]));
                let (old, new) = both(&wkb_of(&ls));
                assert_eq!(new, old);
                assert_eq!(new.unwrap().1, [a, a, a, a].map(f64::to_bits));
            }
        }

        /// Both scans of every non-null row of an array, read through the
        /// dispatch pass 1 uses ([`visit_geoarrow_array`]).
        struct BothScans;

        impl GeoArrowVisitor for BothScans {
            type Output = Vec<(Scan, Scan)>;

            fn visit<'a, A>(self, accessor: &'a A) -> crate::Result<Self::Output>
            where
                A: GeoArrowArrayAccessor<'a>,
                A::Item: ToGeoGeometry<f64>,
            {
                let mut out = Vec::new();
                for item in accessor.iter().flatten() {
                    let g = item.map_err(|e| crate::GeoParquetReadError::Decode {
                        stage: "geometry decode",
                        message: e.to_string(),
                    })?;
                    let old = g.try_to_geometry().and_then(|g| scan_feature(&g));
                    out.push((bits(old), bits(scan_feature_traits(&g))));
                }
                Ok(out)
            }
        }

        /// Assert the two scans agree, bit for bit, on every row of every
        /// array; return each array's old scans.
        fn assert_scans_agree(arrays: &[(String, Arc<dyn GeoArrowArray>)]) -> Vec<Vec<Scan>> {
            arrays
                .iter()
                .map(|(name, array)| {
                    let pairs = visit_geoarrow_array(array.as_ref(), BothScans)
                        .unwrap_or_else(|e| panic!("{name}: {e}"));
                    for (i, (old, new)) in pairs.iter().enumerate() {
                        assert_eq!(new, old, "{name}, non-null row {i}");
                    }
                    pairs.into_iter().map(|(old, _)| old).collect()
                })
                .collect()
        }

        /// `g` as WKT that the `wkt` crate reads back to the same bits: `{:?}`
        /// keeps every finite value exactly, sign of zero included, and a
        /// leading `+` makes the tokenizer read `NaN` and `inf` as numbers.
        /// `open` drops the closing copy `Polygon::new` appended to each ring.
        fn wkt_of(g: &Geometry<f64>, open: bool) -> String {
            fn num(v: f64) -> String {
                if v.is_nan() || v == f64::INFINITY {
                    format!("+{v:?}")
                } else {
                    format!("{v:?}")
                }
            }
            fn list(items: Vec<String>) -> String {
                if items.is_empty() {
                    "EMPTY".into()
                } else {
                    format!("({})", items.join(","))
                }
            }
            fn coords(cs: &[geo::Coord<f64>]) -> String {
                list(
                    cs.iter()
                        .map(|c| format!("{} {}", num(c.x), num(c.y)))
                        .collect(),
                )
            }
            let ring = |r: &LineString<f64>| {
                let n = if open {
                    r.0.len().saturating_sub(1)
                } else {
                    r.0.len()
                };
                coords(&r.0[..n])
            };
            let polygon = |p: &Polygon<f64>| {
                let rings = std::iter::once(p.exterior()).chain(p.interiors());
                format!("({})", rings.map(ring).collect::<Vec<_>>().join(","))
            };
            match g {
                // WKT's own empty point; `POINT (NaN NaN)` would read as a
                // point at NaN, which WKB and native arrays read as empty.
                Geometry::Point(p) if p.x().is_nan() && p.y().is_nan() => "POINT EMPTY".into(),
                Geometry::Point(p) => format!("POINT {}", coords(&[p.0])),
                Geometry::LineString(ls) => format!("LINESTRING {}", coords(&ls.0)),
                Geometry::Polygon(p) => format!("POLYGON {}", polygon(p)),
                Geometry::MultiPoint(mp) => format!(
                    "MULTIPOINT {}",
                    list(mp.0.iter().map(|p| coords(&[p.0])).collect())
                ),
                Geometry::MultiLineString(ml) => format!(
                    "MULTILINESTRING {}",
                    list(ml.0.iter().map(|ls| coords(&ls.0)).collect())
                ),
                Geometry::MultiPolygon(mp) => {
                    format!("MULTIPOLYGON {}", list(mp.0.iter().map(polygon).collect()))
                }
                Geometry::GeometryCollection(gc) => format!(
                    "GEOMETRYCOLLECTION {}",
                    list(gc.0.iter().map(|g| wkt_of(g, open)).collect())
                ),
                other => unreachable!("the generator makes no {other:?}"),
            }
        }

        /// A collection holding a collection, which no native array holds.
        fn nested_collection<G: GeometryTrait<T = f64>>(g: &G) -> bool {
            use geo_traits::GeometryType as T;
            match g.as_type() {
                T::GeometryCollection(gc) => gc
                    .geometries()
                    .any(|m| matches!(m.as_type(), T::GeometryCollection(_))),
                _ => false,
            }
        }

        /// The single-type XY array a row belongs in, if any.
        fn type_code<G: GeometryTrait<T = f64>>(g: &G) -> Option<u8> {
            use geo_traits::GeometryType as T;
            if g.dim() != geo_traits::Dimensions::Xy || nested_collection(g) {
                return None;
            }
            match g.as_type() {
                T::Point(_) => Some(1),
                T::LineString(_) => Some(2),
                T::Polygon(_) => Some(3),
                T::MultiPoint(_) => Some(4),
                T::MultiLineString(_) => Some(5),
                T::MultiPolygon(_) => Some(6),
                T::GeometryCollection(_) => Some(7),
                T::Rect(_) | T::Triangle(_) | T::Line(_) => None,
            }
        }

        /// `values` (WKT, `None` for null) as every GeoArrow array pass 1
        /// reads: WKT in its three layouts, WKB, and the native arrays built
        /// from the parsed WKT in both coordinate layouts: the mixed
        /// `Geometry` array, the `GeometryCollection` array, and each
        /// single-type array over its own rows, other rows null. Building from
        /// the parsed WKT keeps rings as written, so an open ring stays open,
        /// and a native array stores `POINT EMPTY` as NaN coordinates.
        fn arrays_of(values: &[Option<String>]) -> Vec<(String, Arc<dyn GeoArrowArray>)> {
            use arrow_array::{LargeStringArray, StringArray, StringViewArray};
            use geoarrow::array::{
                GeometryBuilder, GeometryCollectionBuilder, LargeWktArray, LineStringBuilder,
                MultiLineStringBuilder, MultiPointBuilder, MultiPolygonBuilder, PointBuilder,
                PolygonBuilder, WkbBuilder, WktArray, WktViewArray,
            };
            use geoarrow::datatypes::{
                CoordType, Dimension, GeometryCollectionType, GeometryType, LineStringType,
                MultiLineStringType, MultiPointType, MultiPolygonType, PointType, PolygonType,
                WktType,
            };

            let strs: Vec<Option<&str>> = values.iter().map(|v| v.as_deref()).collect();
            let wkt = WktArray::from((StringArray::from(strs.clone()), WktType::default()));
            let parsed: Vec<Option<_>> = wkt
                .iter()
                .map(|v| v.transpose().expect("test WKT parses"))
                .collect();
            let large =
                LargeWktArray::from((LargeStringArray::from(strs.clone()), WktType::default()));
            let view = WktViewArray::from((StringViewArray::from(strs), WktType::default()));
            let wkb = WkbBuilder::<i32>::from_nullable_geometries(&parsed, WkbType::default())
                .expect("WKB")
                .finish();
            let mut out: Vec<(String, Arc<dyn GeoArrowArray>)> = vec![
                ("wkt".into(), Arc::new(wkt)),
                ("large wkt".into(), Arc::new(large)),
                ("wkt view".into(), Arc::new(view)),
                ("wkb".into(), Arc::new(wkb)),
            ];
            let rows = |code: u8| -> Vec<Option<_>> {
                parsed
                    .iter()
                    .map(|g| g.clone().filter(|g| type_code(g) == Some(code)))
                    .collect()
            };
            let mixed: Vec<Option<_>> = parsed
                .iter()
                .map(|g| g.clone().filter(|g| !nested_collection(g)))
                .collect();
            let md = Arc::<geoarrow::datatypes::Metadata>::default;
            let xy = Dimension::XY;
            for ct in [CoordType::Separated, CoordType::Interleaved] {
                let point = PointBuilder::from_nullable_geometries(
                    &rows(1),
                    PointType::new(xy, md()).with_coord_type(ct),
                );
                let line = LineStringBuilder::from_nullable_geometries(
                    &rows(2),
                    LineStringType::new(xy, md()).with_coord_type(ct),
                );
                let polygon = PolygonBuilder::from_nullable_geometries(
                    &rows(3),
                    PolygonType::new(xy, md()).with_coord_type(ct),
                );
                let multi_point = MultiPointBuilder::from_nullable_geometries(
                    &rows(4),
                    MultiPointType::new(xy, md()).with_coord_type(ct),
                );
                let multi_line = MultiLineStringBuilder::from_nullable_geometries(
                    &rows(5),
                    MultiLineStringType::new(xy, md()).with_coord_type(ct),
                );
                let multi_polygon = MultiPolygonBuilder::from_nullable_geometries(
                    &rows(6),
                    MultiPolygonType::new(xy, md()).with_coord_type(ct),
                );
                let collection = GeometryCollectionBuilder::from_nullable_geometries(
                    &rows(7),
                    GeometryCollectionType::new(xy, md()).with_coord_type(ct),
                );
                let geometry = GeometryBuilder::from_nullable_geometries(
                    &mixed,
                    GeometryType::new(md()).with_coord_type(ct),
                );
                let arrays: [(&str, Arc<dyn GeoArrowArray>); 8] = [
                    ("point", Arc::new(point.expect("point").finish())),
                    ("linestring", Arc::new(line.expect("line").finish())),
                    ("polygon", Arc::new(polygon.expect("polygon").finish())),
                    (
                        "multipoint",
                        Arc::new(multi_point.expect("mpoint").finish()),
                    ),
                    (
                        "multilinestring",
                        Arc::new(multi_line.expect("mline").finish()),
                    ),
                    (
                        "multipolygon",
                        Arc::new(multi_polygon.expect("mpoly").finish()),
                    ),
                    ("collection", Arc::new(collection.expect("gc").finish())),
                    ("geometry", Arc::new(geometry.expect("geometry").finish())),
                ];
                for (name, array) in arrays {
                    out.push((format!("{name} {ct:?}"), array));
                }
            }
            out
        }

        proptest! {
            /// The WKB-only property above, over every array type pass 1
            /// reads (#650): native GeoArrow in both coordinate layouts and
            /// WKT as well as WKB, with nulls, and with rings left open.
            #[test]
            fn in_place_scan_matches_decode_then_scan_on_every_array_type(
                gs in proptest::collection::vec(proptest::option::of(any_geometry()), 0..6),
                open in any::<bool>(),
            ) {
                let values: Vec<Option<String>> =
                    gs.iter().map(|g| g.as_ref().map(|g| wkt_of(g, open))).collect();
                assert_scans_agree(&arrays_of(&values));
            }
        }

        /// The cases the bit-for-bit claim rests on, in every array type that
        /// can hold them: empty points alone, in a MultiPoint and in a
        /// (nested) collection; NaN in one axis; signed zeros in every
        /// position, including the first coordinate of an open ring, whose
        /// copy `Polygon::new` appends; a polygon with an empty exterior but a
        /// hole; Z and M coordinates.
        #[test]
        fn in_place_scan_matches_decode_then_scan_on_edge_cases() {
            let cases = [
                "POINT EMPTY",
                "POINT (1 2)",
                "POINT (+NaN 2)",
                "POINT (+NaN +NaN)",
                "POINT (-0 0)",
                "MULTIPOINT ((1 2),(+NaN 3))",
                "MULTIPOINT ((+NaN +NaN),(1 2))",
                "MULTIPOINT ((0 -0),(-0 0))",
                "LINESTRING EMPTY",
                "LINESTRING (0 -0,-0 0,1 1)",
                "LINESTRING (-0 0,0 -0)",
                "LINESTRING (1 +inf,2 2)",
                "POLYGON EMPTY",
                "POLYGON ((0 0,2 0,2 2))",
                "POLYGON ((-0 -0,1 0,1 1))",
                "POLYGON ((1 1,-0 0,0 -0))",
                "POLYGON ((0 0,1 0,1 1,-0 -0))",
                "POLYGON (EMPTY,(0 0,1 0,1 1,0 0))",
                "POLYGON ((0 0,1 0,1 1),(5 5,6 5,6 6))",
                "POLYGON ((0 0,1 0,1 1),(5 5,-inf 5,6 6))",
                "MULTIPOLYGON (((0 0,1 0,1 1)),((-0 5,3 5,3 9)))",
                "MULTIPOLYGON EMPTY",
                "MULTILINESTRING EMPTY",
                "MULTILINESTRING (EMPTY,(0 -0,-0 0))",
                "GEOMETRYCOLLECTION EMPTY",
                "GEOMETRYCOLLECTION (POINT (1 2),POINT EMPTY)",
                "GEOMETRYCOLLECTION (LINESTRING (0 0,1 1),POLYGON ((3 3,4 3,4 4)))",
                "GEOMETRYCOLLECTION (GEOMETRYCOLLECTION (POINT EMPTY),POINT (1 2))",
                "GEOMETRYCOLLECTION (GEOMETRYCOLLECTION (POINT (-0 0)),POINT (0 -0))",
                "POINT Z (1 2 +NaN)",
                "POINT Z (+NaN +NaN 3)",
                "POINT ZM EMPTY",
                "LINESTRING M (1 2 3,-0 0 4)",
                "POLYGON ZM ((0 0 1 2,1 0 1 2,1 1 1 2))",
            ];
            let mut values: Vec<Option<String>> = vec![None];
            values.extend(cases.iter().map(|c| Some(c.to_string())));
            let arrays = arrays_of(&values);
            let scans = assert_scans_agree(&arrays);
            // Every array reaches both outcomes, not just `None`.
            for ((name, _), s) in arrays.iter().zip(&scans) {
                assert!(s.iter().any(Option::is_some), "{name}: nothing usable");
                assert!(s.iter().any(Option::is_none), "{name}: nothing unusable");
            }
        }
    }

    use crate::overview::check::validate_file;
    use crate::overview::level::gsd;
    use crate::overview::levels_support::{near, published_names, Levels};
    use crate::overview::reader::OverviewReader;
    use arrow_array::{Float64Array, Int64Array, RecordBatch, StringArray};
    use arrow_schema::{DataType, Field, Schema};
    use geo::{Geometry, LineString, Point, Polygon};
    use geoarrow::array::GeometryBuilder;
    use geoarrow::datatypes::GeometryType;
    use geoarrow_array::GeoArrowArray;
    use geoparquet::writer::{
        GeoParquetRecordBatchEncoder, GeoParquetWriterEncoding, GeoParquetWriterOptionsBuilder,
    };
    use tylertoo_io::test_support::ArrowWriter;

    use crate::batch_processor::extract_geometries_from_array;

    /// #267: the download-first nudge fires only for a large *whole-file*
    /// remote convert, and stays quiet for local inputs, effective bbox
    /// extracts, and small objects.
    #[test]
    fn full_file_remote_warning_gated_on_large_unpruned_remote() {
        const BIG: u64 = 4 << 30; // 4 GiB, above the 1 GiB threshold
                                  // Local input (0 remote parts): re-reads hit
                                  // the OS page cache — never warn.
        assert!(full_file_remote_warning(0, 8, 8, BIG).is_none());
        // Effective bbox extract (fewer row groups read): never warn.
        assert!(full_file_remote_warning(1, 2, 8, BIG).is_none());
        // Small remote object: below threshold — never warn.
        assert!(full_file_remote_warning(1, 8, 8, 100 << 20).is_none());
        // Just below the threshold: still quiet.
        assert!(full_file_remote_warning(1, 8, 8, FULL_FILE_REMOTE_WARN_BYTES - 1).is_none());
        // At the threshold: warns (guard is a strict `<`).
        assert!(full_file_remote_warning(1, 8, 8, FULL_FILE_REMOTE_WARN_BYTES).is_some());
        // Large full-file remote: warns, and the nudge names the cheaper paths.
        let msg = full_file_remote_warning(1, 8, 8, BIG)
            .expect("large full-file remote convert should warn");
        assert!(msg.contains("--bbox"), "nudge should mention --bbox: {msg}");
        assert!(
            msg.contains("4.0 GiB"),
            "nudge should state the object size: {msg}"
        );
        assert!(
            !msg.contains("partitions"),
            "single object: no part count in the message: {msg}"
        );
    }

    /// v0.7 multi-partition: the summed object size trips the same
    /// threshold (20 × 600 MB with no bbox IS a ≥1 GiB full-file remote
    /// convert), and the message names the part count so the total is not
    /// mistaken for one object.
    #[test]
    fn full_file_remote_warning_names_partition_count() {
        const PART: u64 = 600 << 20; // 600 MB per partition
        let msg = full_file_remote_warning(20, 40, 40, 20 * PART)
            .expect("20 x 600 MB unpruned remote parts should warn");
        assert!(
            msg.contains("20 remote partitions"),
            "message names the part count: {msg}"
        );
        assert!(
            msg.contains("11.7 GiB"),
            "message states the summed size: {msg}"
        );
        // Summed size below the threshold stays quiet regardless of count.
        assert!(full_file_remote_warning(20, 40, 40, 500 << 20).is_none());
    }

    /// #543: [`PASS1_BYTES_PER_ROW`] must track what a filled
    /// [`FeatureTable`] actually **allocates** per row — read off each
    /// column's `capacity()` after the fill the streaming engine performs
    /// (reserve from the footer count, append the scan's chunk tables, then
    /// set the sort keys and entry levels once the scan is done), not restated
    /// from the element widths. So capacity slack in that fill — a column
    /// grown by doubling instead of reserved or allocated exactly — fails
    /// here. If it fails, either the fill regressed or the table's columns
    /// changed and the #543 estimate (its incident cross-check, the preflight
    /// wording and the memory remedies in `docs/reference/tuning.md`) needs
    /// recalibrating against the new figure.
    #[test]
    fn pass1_bytes_per_row_matches_the_feature_table() {
        const ROWS: usize = 4_096;
        const CHUNK: usize = 1_000; // deliberately not a divisor of ROWS
        let fill = |sort_key: bool, entry_level: bool| {
            let mut table = FeatureTable::new();
            table.try_reserve_exact(ROWS).expect("reserve");
            let mut base = 0;
            while base < ROWS {
                let n = CHUNK.min(ROWS - base);
                let mut chunk = FeatureTable::with_capacity(n);
                for i in 0..n {
                    chunk.push(&AssignFeature {
                        index: i,
                        bbox: [0.0, 0.0, 1.0, 1.0],
                        kind: FeatureKind::Polygon,
                        sort_key: None,
                        entry_level: None,
                    });
                }
                table.append_rebased(&chunk, base);
                base += n;
            }
            for pos in 0..ROWS {
                if sort_key {
                    table.set_sort_key(pos, Some(pos as f64));
                }
                if entry_level {
                    table.set_entry_level(pos, Some(1));
                }
            }
            assert_eq!(table.len(), ROWS);
            table.allocated_bytes() as f64 / ROWS as f64
        };
        let worst = fill(true, true);
        assert_eq!(
            worst, PASS1_BYTES_PER_ROW as f64,
            "a table with both optional columns must allocate PASS1_BYTES_PER_ROW"
        );
        assert_eq!(PASS1_BYTES_PER_ROW, 42, "the documented #543 figure");
        assert_eq!(
            fill(true, false),
            41.0,
            "a sort key (explicit or auto-detected), no ladder"
        );
        assert_eq!(fill(false, false), 33.0, "no sort key, no ladder");
        // The preflight must never under-estimate: no fill can cost more.
        for (k, e) in [(false, false), (true, false), (false, true), (true, true)] {
            assert!(
                fill(k, e) <= PASS1_BYTES_PER_ROW as f64,
                "sort_key={k} entry_level={e}"
            );
        }

        // The measurement sees slack: a table grown by `push` with no
        // reservation allocates more than its rows occupy. Without this, the
        // assertions above could pass by restating the element widths.
        let mut grown = FeatureTable::new();
        for i in 0..=ROWS {
            grown.push(&AssignFeature {
                index: i,
                bbox: [0.0, 0.0, 1.0, 1.0],
                kind: FeatureKind::Point,
                sort_key: None,
                entry_level: None,
            });
        }
        assert!(
            grown.allocated_bytes() > grown.heap_bytes(),
            "a push-grown table must show capacity slack"
        );
    }

    // `Option` because every call site feeds an `Option<MemoryLimit>` parameter.
    #[expect(
        clippy::unnecessary_wraps,
        reason = "#543: test helper returns the optional memory-limit shape consumed by preflight"
    )]
    fn mem_limit(bytes: u64, source: MemoryLimitSource) -> Option<MemoryLimit> {
        Some(MemoryLimit { bytes, source })
    }

    fn message_numbers(text: &str) -> Vec<f64> {
        text.split(|c: char| !c.is_ascii_digit() && c != '.')
            .filter_map(|word| word.trim_matches('.').parse().ok())
            .collect()
    }

    #[test]
    fn pass1_memory_messages_calculation_matches_verdict() {
        for (price, rows, source, filtered, coalesce_ceiling) in [
            (
                Pass1Price::TABLE,
                10,
                MemoryLimitSource::CgroupMax,
                false,
                Some(7),
            ),
            (
                Pass1Price::streamed(7, 7),
                1_000,
                MemoryLimitSource::CgroupMax,
                false,
                None,
            ),
            (
                Pass1Price::TABLE,
                1_580_000_000,
                MemoryLimitSource::MemAvailable,
                true,
                Some(DEFAULT_COALESCE_MAX_LEVEL_ROWS),
            ),
            (
                Pass1Price::TABLE,
                u64::MAX / PASS1_BYTES_PER_ROW,
                MemoryLimitSource::Override,
                false,
                None,
            ),
            (
                Pass1Price::TABLE,
                1_580_000_000,
                MemoryLimitSource::CgroupHigh,
                false,
                Some(123_456),
            ),
        ] {
            let estimate = price.floor(rows);
            let limit = MemoryLimit {
                bytes: estimate / 2,
                source,
            };
            let verdict = pass1_memory_verdict(price, rows, Some(limit), filtered);
            assert!(
                matches!(verdict, Pass1MemoryVerdict::Warn { estimated_bytes, .. }
                | Pass1MemoryVerdict::Exceeds { estimated_bytes, .. } if estimated_bytes == estimate)
            );
            let warning =
                pass1_memory_warn_message(price, rows, estimate, limit, filtered, coalesce_ceiling);
            let error =
                pass1_memory_floor_message(price, rows, estimate, limit.bytes, coalesce_ceiling);
            let sized = |bytes: u64| message_numbers(&human_bytes(bytes));
            let mut expected = vec![rows as f64, price.bytes_per_row as f64];
            expected.extend(sized(estimate));
            expected.push(price.factor);
            expected.extend(sized(price.recommended_total_bytes(estimate)));
            expected.extend(sized(limit.bytes));
            if let Some(ceiling) = coalesce_ceiling {
                expected.extend([ceiling as f64, COALESCE_NOMINAL_BYTES_PER_LINE as f64]);
                expected.extend(sized(
                    (ceiling as u64).saturating_mul(COALESCE_NOMINAL_BYTES_PER_LINE),
                ));
            }
            for message in [&warning, &error] {
                assert_eq!(message_numbers(message), expected, "{message}");
                assert_eq!(
                    message
                        .split_whitespace()
                        .find_map(|word| word.parse::<u64>().ok()),
                    Some(rows),
                    "the row count must retain integer precision: {message}"
                );
                assert!(message.contains(MEMORY_SIZING_DOC), "{message}");
                assert!(
                    message.contains(&format!("{SKIP_MEMORY_PREFLIGHT_ENV}=true")),
                    "{message}"
                );
                assert!(!message.contains('—'), "{message}");
                assert_eq!(
                    message.contains("--no-coalesce-lines"),
                    coalesce_ceiling.is_some()
                );
            }
            assert!(warning.contains(limit.source.describe()), "{warning}");
            assert_eq!(warning.contains("upper bound"), filtered);
            assert!(
                error.contains(MemoryLimitSource::CgroupMax.describe()),
                "{error}"
            );
            assert!(error.contains("row count is exact"), "{error}");
        }
    }

    #[test]
    fn pass1_memory_hard_error_renders_calculation() {
        use crate::error::Classify;
        let rows = 1_000;
        let limit = mem_limit(1, MemoryLimitSource::CgroupMax);
        // #928: the refusal names the price of the path that would have run.
        for price in [Pass1Price::TABLE, Pass1Price::streamed(7, 1)] {
            let error = preflight_pass1_memory(
                price,
                rows,
                limit,
                false,
                false,
                None,
                &crate::diagnostics::Diagnostics::default(),
            )
            .unwrap_err();
            assert_eq!(error.kind(), crate::error::ErrorKind::Resource);
            let message = error.to_string();
            for want in [
                format!("{rows} rows × {} bytes/row =", price.bytes_per_row),
                format!("for {}; × {} =", price.holds, price.factor),
            ] {
                assert!(message.contains(&want), "missing {want:?}: {message}");
            }
        }
    }

    /// #928: a planet buildings plan (2.54B polygon rows, bounded row groups,
    /// `--save-plan`, the accumulator on) on the streamed path fits a 32 GiB
    /// host; the table path's 42 B/row floor does not.
    #[test]
    fn streamed_planet_buildings_pass_the_preflight_at_32_gib() {
        use super::super::assign_stream::streamed_bytes_per_row;
        let rows = 2_540_000_000u64;
        // `min_levels` 1 + kinds 1 + carriers 4, no line cells, evicted patches.
        let streamed = Pass1Price::streamed(streamed_bytes_per_row(6, 0, true, true), 2);
        for source in [
            MemoryLimitSource::CgroupMax,
            MemoryLimitSource::MemAvailable,
        ] {
            let limit = mem_limit(32 << 30, source);
            assert_eq!(
                pass1_memory_verdict(streamed, rows, limit, false),
                Pass1MemoryVerdict::Fits
            );
        }
        // The table path warns on an advisory figure and refuses a hard one.
        assert!(matches!(
            pass1_memory_verdict(
                Pass1Price::TABLE,
                rows,
                mem_limit(32 << 30, MemoryLimitSource::MemAvailable),
                false
            ),
            Pass1MemoryVerdict::Warn { .. }
        ));
        assert!(matches!(
            pass1_memory_verdict(
                Pass1Price::TABLE,
                rows,
                mem_limit(32 << 30, MemoryLimitSource::CgroupMax),
                false
            ),
            Pass1MemoryVerdict::Exceeds { .. }
        ));
    }

    /// #543: the verdict's boundaries — the realistic need
    /// (floor × [`PASS1_RECOMMENDED_FACTOR`]) over the figure warns; the floor
    /// strictly over a HARD limit errors; an unknown limit never fails.
    #[test]
    fn pass1_memory_verdict_thresholds() {
        let hard = |b| mem_limit(b, MemoryLimitSource::CgroupMax);
        // 10 rows: floor `10 × PASS1_BYTES_PER_ROW`, need that × the factor.
        // Derived, not written down, so a change to either constant moves the
        // boundaries with it instead of failing here for the wrong reason.
        let floor = 10 * PASS1_BYTES_PER_ROW;
        let need = (floor as f64 * PASS1_RECOMMENDED_FACTOR).ceil() as u64;
        assert_eq!(
            pass1_memory_verdict(Pass1Price::TABLE, 10, hard(need), false),
            Pass1MemoryVerdict::Fits
        );
        assert_eq!(
            pass1_memory_verdict(Pass1Price::TABLE, 10, hard(need - 1), false),
            Pass1MemoryVerdict::Warn {
                estimated_bytes: floor,
                limit: hard(need - 1).unwrap(),
            }
        );
        // Floor exactly at the hard limit: still only warns.
        assert_eq!(
            pass1_memory_verdict(Pass1Price::TABLE, 10, hard(floor), false),
            Pass1MemoryVerdict::Warn {
                estimated_bytes: floor,
                limit: hard(floor).unwrap(),
            }
        );
        // Strictly over the hard limit: errors.
        assert_eq!(
            pass1_memory_verdict(Pass1Price::TABLE, 10, hard(floor - 1), false),
            Pass1MemoryVerdict::Exceeds {
                estimated_bytes: floor,
                limit_bytes: floor - 1,
            }
        );
        assert_eq!(
            pass1_memory_verdict(Pass1Price::TABLE, u64::MAX, None, false),
            Pass1MemoryVerdict::Fits
        );
    }

    /// #543 review (S2-1): only a hard cgroup limit can fail a run. The
    /// override, `MemAvailable` and `memory.high` are advisory — the floor
    /// far over any of them still only warns.
    #[test]
    fn pass1_memory_verdict_hard_errors_only_on_a_hard_cgroup_limit() {
        for source in [
            MemoryLimitSource::Override,
            MemoryLimitSource::MemAvailable,
            MemoryLimitSource::CgroupHigh,
        ] {
            assert_eq!(
                pass1_memory_verdict(Pass1Price::TABLE, 1_000, mem_limit(1, source), false),
                Pass1MemoryVerdict::Warn {
                    estimated_bytes: 1_000 * PASS1_BYTES_PER_ROW,
                    limit: mem_limit(1, source).unwrap(),
                },
                "{source:?} must be warn-only"
            );
        }
        assert!(matches!(
            pass1_memory_verdict(
                Pass1Price::TABLE,
                1_000,
                mem_limit(1, MemoryLimitSource::CgroupMax),
                false
            ),
            Pass1MemoryVerdict::Exceeds { .. }
        ));
    }

    /// #928 review: the streamed price includes maps and carriers the footers
    /// only estimate, so it warns over a hard limit the row tables fit.
    #[test]
    fn pass1_memory_verdict_refuses_streamed_runs_on_row_tables_alone() {
        let price = Pass1Price::streamed(8, 2);
        let hard = |b| mem_limit(b, MemoryLimitSource::CgroupMax);
        assert!(matches!(
            pass1_memory_verdict(price, 1_000, hard(2_000), false),
            Pass1MemoryVerdict::Warn { .. }
        ));
        assert!(matches!(
            pass1_memory_verdict(price, 1_000, hard(1_999), false),
            Pass1MemoryVerdict::Exceeds { .. }
        ));
    }

    /// #543 review (S1-2): with a per-feature `--bbox`/`--filter` the footer
    /// row count is only an upper bound, so it never hard-errors.
    #[test]
    fn pass1_memory_verdict_never_hard_errors_under_a_per_feature_filter() {
        let limit = mem_limit(1, MemoryLimitSource::CgroupMax);
        assert!(matches!(
            pass1_memory_verdict(Pass1Price::TABLE, 1_000, limit, true),
            Pass1MemoryVerdict::Warn { .. }
        ));
        assert!(preflight_pass1_memory(
            Pass1Price::TABLE,
            1_000,
            limit,
            false,
            true,
            None,
            &crate::diagnostics::Diagnostics::default()
        )
        .is_ok());
    }

    /// #543 review (S2-2): the motivating incident — 1.58B rows OOM'd under a
    /// 192 GiB hard limit — must warn (its realistic need, a 61.8 GiB table
    /// floor × [`PASS1_RECOMMENDED_FACTOR`] ≈ 204 GiB, is over 192 GiB)
    /// without hard-erroring (the floor fits), and the 360 GiB box that
    /// worked must pass quietly.
    ///
    /// This is the test that keeps #543 item 2 honest: shrinking the table
    /// without re-deriving [`PASS1_RECOMMENDED_FACTOR`] would silence the
    /// warning on the exact job the ticket exists for.
    #[test]
    fn pass1_memory_verdict_warns_for_the_field_incident() {
        let rows = 1_580_000_000u64;
        let limit = mem_limit(192 << 30, MemoryLimitSource::CgroupMax);
        assert_eq!(
            pass1_memory_verdict(Pass1Price::TABLE, rows, limit, false),
            Pass1MemoryVerdict::Warn {
                estimated_bytes: rows * PASS1_BYTES_PER_ROW,
                limit: limit.unwrap(),
            }
        );
        assert!(preflight_pass1_memory(
            Pass1Price::TABLE,
            rows,
            limit,
            false,
            false,
            None,
            &crate::diagnostics::Diagnostics::default()
        )
        .is_ok());
        assert_eq!(
            pass1_memory_verdict(
                Pass1Price::TABLE,
                rows,
                mem_limit(360 << 30, MemoryLimitSource::CgroupMax),
                false
            ),
            Pass1MemoryVerdict::Fits
        );
    }

    /// The warning describes the source and whether filtering can lower the count.
    #[test]
    fn pass1_memory_warn_message_names_numbers_source_and_doc() {
        let rows = 1_580_000_000u64;
        let limit = MemoryLimit {
            bytes: 192 << 30,
            source: MemoryLimitSource::MemAvailable,
        };
        let msg = pass1_memory_warn_message(
            Pass1Price::TABLE,
            rows,
            rows * PASS1_BYTES_PER_ROW,
            limit,
            false,
            None,
        );
        for want in [
            "available memory (MemAvailable)",
            "run will continue",
            "bigger machine",
            "sharded build does not help",
            "--memory-limit",
            "--plan",
            MEMORY_SIZING_DOC,
        ] {
            assert!(msg.contains(want), "missing {want:?}: {msg}");
        }
        assert!(!msg.contains("upper bound"), "{msg}");
        assert!(!msg.contains("alone is over it"), "{msg}");

        let filtered = pass1_memory_warn_message(
            Pass1Price::TABLE,
            rows,
            rows * PASS1_BYTES_PER_ROW,
            MemoryLimit {
                bytes: 1 << 30,
                source: MemoryLimitSource::Override,
            },
            true,
            None,
        );
        for want in [
            "TYLERTOO_AUTO_MEM_LIMIT_BYTES override",
            "upper bound",
            "alone is over it",
        ] {
            assert!(filtered.contains(want), "missing {want:?}: {filtered}");
        }
    }

    /// The hard error explains why it fails and names the available remedies.
    #[test]
    fn pass1_memory_floor_message_names_numbers_doc_and_escape_hatch() {
        let rows = 1_580_000_000u64;
        let msg = pass1_memory_floor_message(
            Pass1Price::TABLE,
            rows,
            rows * PASS1_BYTES_PER_ROW,
            64 << 30,
            None,
        );
        for want in [
            "cgroup hard memory limit (memory.max)",
            "row count is exact",
            "run cannot fit",
            "bigger machine",
            "sharded build does not help",
            "--memory-limit",
            "--plan",
            MEMORY_SIZING_DOC,
        ] {
            assert!(msg.contains(want), "missing {want:?}: {msg}");
        }
        assert!(
            msg.contains(&format!("{SKIP_MEMORY_PREFLIGHT_ENV}=true")),
            "{msg}"
        );
        let hint = skip_preflight_hint(super::super::memory::MemoryPhase::Scan.name());
        assert!(
            hint.contains(&format!("{SKIP_MEMORY_PREFLIGHT_ENV}=true")),
            "{hint}"
        );
        assert!(message_numbers(&hint).is_empty());
        assert!(skip_preflight_hint(super::super::memory::MemoryPhase::Assign.name()).is_empty());
    }

    /// #543: the action fn fits quietly under a generous limit and
    /// hard-errors under a tiny hard one — independent of any ambient
    /// `TYLERTOO_SKIP_MEMORY_PREFLIGHT` (the skip decision is a parameter).
    #[test]
    fn preflight_pass1_memory_fits_and_fails() {
        let hard = |b| mem_limit(b, MemoryLimitSource::CgroupMax);
        assert!(preflight_pass1_memory(
            Pass1Price::TABLE,
            1_000,
            hard(1 << 30),
            false,
            false,
            None,
            &crate::diagnostics::Diagnostics::default()
        )
        .is_ok());
        let err = preflight_pass1_memory(
            Pass1Price::TABLE,
            1_580_000_000,
            hard(1_000),
            false,
            false,
            None,
            &crate::diagnostics::Diagnostics::default(),
        )
        .expect_err("a 1,580,000,000-row table cannot fit a 1,000-byte limit");
        assert!(
            matches!(
                err,
                ConvertError::Pass1MemoryExceeded {
                    limit_bytes: 1_000,
                    ..
                }
            ),
            "got: {err}"
        );
    }

    /// #543: the escape hatch downgrades the hard error to a warning (`Ok`).
    #[test]
    fn preflight_pass1_memory_skip_hatch_downgrades_error_to_ok() {
        let hard = mem_limit(1_000, MemoryLimitSource::CgroupMax);
        assert!(preflight_pass1_memory(
            Pass1Price::TABLE,
            1_580_000_000,
            hard,
            false,
            false,
            None,
            &crate::diagnostics::Diagnostics::default()
        )
        .is_err());
        assert!(preflight_pass1_memory(
            Pass1Price::TABLE,
            1_580_000_000,
            hard,
            true,
            false,
            None,
            &crate::diagnostics::Diagnostics::default()
        )
        .is_ok());
    }

    /// #626 item 4: every surviving verdict is reported with the numbers
    /// behind it, so the `TYLERTOO_PROFILE_JSON` dump can say what the
    /// preflight concluded — including the case where it said "no" and
    /// `TYLERTOO_SKIP_MEMORY_PREFLIGHT` overrode it.
    #[test]
    fn preflight_pass1_memory_reports_its_verdict() {
        let hard = |b| mem_limit(b, MemoryLimitSource::CgroupMax);
        let fits = preflight_pass1_memory(
            Pass1Price::TABLE,
            1_000,
            hard(1 << 30),
            false,
            false,
            None,
            &crate::diagnostics::Diagnostics::default(),
        )
        .unwrap();
        assert_eq!(fits.outcome, Pass1MemoryOutcome::Fits);
        assert_eq!(fits.rows, 1_000);
        assert_eq!(fits.estimated_bytes, 1_000 * PASS1_BYTES_PER_ROW);
        assert_eq!(fits.limit_bytes, Some(1 << 30));
        assert_eq!(
            fits.limit_source,
            Some("cgroup hard memory limit (memory.max)")
        );

        // Floor fits, the ×PASS1_RECOMMENDED_FACTOR total does not → warned,
        // not failed.
        let need = (10.0 * PASS1_BYTES_PER_ROW as f64 * PASS1_RECOMMENDED_FACTOR).ceil() as u64;
        let warned = preflight_pass1_memory(
            Pass1Price::TABLE,
            10,
            hard(need - 1),
            false,
            false,
            None,
            &crate::diagnostics::Diagnostics::default(),
        )
        .unwrap();
        assert_eq!(warned.outcome, Pass1MemoryOutcome::Warned);

        // Over a hard limit, but the hatch is set.
        let forced = preflight_pass1_memory(
            Pass1Price::TABLE,
            1_580_000_000,
            hard(1_000),
            true,
            false,
            None,
            &crate::diagnostics::Diagnostics::default(),
        )
        .unwrap();
        assert_eq!(forced.outcome, Pass1MemoryOutcome::ExceededButForced);
        assert_eq!(forced.estimated_bytes, 1_580_000_000 * PASS1_BYTES_PER_ROW);

        // Nothing probed: the preflight never invents a limit.
        let unknown = preflight_pass1_memory(
            Pass1Price::TABLE,
            1_580_000_000,
            None,
            false,
            false,
            None,
            &crate::diagnostics::Diagnostics::default(),
        )
        .unwrap();
        assert_eq!(unknown.outcome, Pass1MemoryOutcome::Fits);
        assert_eq!(unknown.limit_bytes, None);
        assert_eq!(unknown.limit_source, None);

        // The names the dump publishes.
        assert_eq!(Pass1MemoryOutcome::NotChecked.as_str(), "not_checked");
        assert_eq!(Pass1MemoryOutcome::Fits.as_str(), "fits");
        assert_eq!(Pass1MemoryOutcome::Warned.as_str(), "warned");
        assert_eq!(
            Pass1MemoryOutcome::ExceededButForced.as_str(),
            "exceeded_but_forced"
        );
        // A `--plan` replay never runs the check at all.
        assert_eq!(
            Pass1MemoryReport::default().outcome,
            Pass1MemoryOutcome::NotChecked
        );
    }

    /// #543 review (S3a): only an explicit "on" value enables the hatch.
    #[test]
    fn skip_memory_preflight_env_parsing() {
        for on in ["1", "true", "TRUE", " yes ", "On"] {
            assert!(env_flag_enabled(on), "{on:?} must enable");
        }
        for off in ["", "0", "false", "no", "off", "2", "enable"] {
            assert!(!env_flag_enabled(off), "{off:?} must not enable");
        }
    }

    /// #371: `--max-zoom 33` used to be accepted and then spin at 100% CPU
    /// with growing RSS, producing an archive whose every tile id is wrong.
    /// It is rejected at options validation — before the input is opened —
    /// and the message names both the flag and the limit.
    #[test]
    fn validate_options_rejects_max_zoom_above_the_ceiling() {
        let opts = ConvertOptions {
            levels: LevelPlan::ZoomRange {
                min_zoom: 30,
                max_zoom: 33,
            },
            ..Default::default()
        };
        let err = validate_options(&opts).expect_err("z33 must be rejected");
        assert!(
            matches!(
                err,
                ConvertError::ZoomAboveCeiling {
                    zoom: 33,
                    ceiling: 30,
                    ..
                }
            ),
            "got: {err}"
        );
        let msg = err.to_string();
        assert!(msg.contains("--max-zoom"), "error names the flag: {msg}");
        assert!(msg.contains("30"), "error names the limit: {msg}");
        // The zoom is named once, by `asked` — the message used to end with a
        // redundant "(requested z33)".
        assert_eq!(msg.matches("33").count(), 1, "zoom named once: {msg}");
    }

    /// #371: the ceiling applies to `--min-zoom` too, as the docs claim. A z33
    /// minimum with a default z6 maximum used to be reported as "`min_zoom` must
    /// be <= `max_zoom`", which says nothing about the real problem.
    #[test]
    fn validate_options_rejects_min_zoom_above_the_ceiling() {
        let opts = ConvertOptions {
            levels: LevelPlan::ZoomRange {
                min_zoom: 33,
                max_zoom: 35,
            },
            ..Default::default()
        };
        let err = validate_options(&opts).expect_err("a z33 minimum must be rejected");
        assert!(
            matches!(
                err,
                ConvertError::ZoomAboveCeiling {
                    zoom: 33,
                    ceiling: 30,
                    ..
                }
            ),
            "got: {err}"
        );
        assert!(
            err.to_string().contains("--min-zoom"),
            "error names the flag: {err}"
        );
        // And with a max below the ceiling, so `min > max` cannot mask it.
        let err = validate_options(&ConvertOptions {
            levels: LevelPlan::ZoomRange {
                min_zoom: 31,
                max_zoom: 6,
            },
            ..Default::default()
        })
        .expect_err("a z31 minimum must be rejected");
        assert!(
            matches!(err, ConvertError::ZoomAboveCeiling { zoom: 31, .. }),
            "got: {err}"
        );
    }

    /// #371, the `--gsd` door: an explicit GSD ladder records no zoom, so the
    /// exporter derives one — and that derivation used to clamp to 255, which
    /// let a fine enough GSD walk straight past `--max-zoom`. The implied zoom
    /// is checked on the same footing as an explicit one.
    #[test]
    fn resolve_rejects_gsd_implying_a_zoom_above_the_ceiling() {
        // 5e-6 m/px implies z ~= log2(40075016.69 / 1024 / 5e-6) ~= 33.
        let plan = LevelPlan::Gsds(vec![0.000_005]);
        let err = plan
            .resolve(GSD_TILE_BASE)
            .expect_err("a z33 gsd must be rejected");
        assert!(
            matches!(
                err,
                ConvertError::ZoomAboveCeiling {
                    zoom: 33,
                    ceiling: 30,
                    ..
                }
            ),
            "got: {err}"
        );
        let msg = err.to_string();
        assert!(msg.contains("0.000005"), "error names the gsd: {msg}");
        assert!(msg.contains("33"), "error names the implied zoom: {msg}");
    }

    /// #506: `--gsd` levels whose GSDs are distinct but round to the SAME Web
    /// Mercator zoom (§5.2 inverse) used to convert happily and only blow up
    /// at export (`ExportError::LevelZoomsNotAscending`) — after a full scan —
    /// or, before #506, silently clobber that zoom's directory entries.
    /// `--gsd 20,19` is the smallest reproducer: both round to z11. Rejected
    /// at options validation, before the input is opened.
    #[test]
    fn validate_options_rejects_gsd_levels_colliding_on_one_zoom() {
        let err = validate_options(&ConvertOptions {
            levels: LevelPlan::Gsds(vec![20.0, 19.0]),
            ..Default::default()
        })
        .expect_err("--gsd 20,19 must be rejected");
        assert!(matches!(err, ConvertError::InvalidLevels(_)), "got: {err}");
        let msg = err.to_string();
        for needle in ["20", "19", "11"] {
            assert!(msg.contains(needle), "error names {needle}: {msg}");
        }

        // The other collision shape: two GSDs both coarser than the zoom-0
        // threshold. `zoom_for_level` clamps a negative implied zoom to 0, so
        // both levels land on z0; this check mirrors that clamp.
        let err = validate_options(&ConvertOptions {
            levels: LevelPlan::Gsds(vec![1.0e8, 5.0e7]),
            ..Default::default()
        })
        .expect_err("two sub-z0 gsds must be rejected");
        assert!(matches!(err, ConvertError::InvalidLevels(_)), "got: {err}");
        assert!(err.to_string().contains("zoom 0"), "got: {err}");

        // A ladder whose levels resolve to distinct, ascending zooms is
        // untouched.
        validate_options(&ConvertOptions {
            levels: LevelPlan::Gsds(vec![
                gsd_with_base(4, GSD_TILE_BASE),
                gsd_with_base(6, GSD_TILE_BASE),
            ]),
            ..Default::default()
        })
        .expect("a ladder with distinct zooms must be accepted");
    }

    /// The ceiling is inclusive, and a plan that reaches it resolves to the
    /// zooms it asked for (#371).
    #[test]
    fn resolve_accepts_the_ceiling_exactly() {
        let plan = LevelPlan::ZoomRange {
            min_zoom: MAX_ZOOM - 2,
            max_zoom: MAX_ZOOM,
        };
        let levels = plan.resolve(GSD_TILE_BASE).expect("z30 must be accepted");
        assert_eq!(
            levels.iter().map(|(_, z)| z.unwrap()).collect::<Vec<_>>(),
            vec![28, 29, 30]
        );
        // The finest GSD at the ceiling is still a finite, positive number.
        assert!(levels.last().unwrap().0 > 0.0);
        // A GSD ladder ending exactly at the ceiling is accepted too.
        LevelPlan::Gsds(vec![
            gsd_with_base(29, GSD_TILE_BASE),
            gsd_with_base(30, GSD_TILE_BASE),
        ])
        .resolve(GSD_TILE_BASE)
        .expect("a z30 gsd ladder must be accepted");
    }

    /// #371: a non-finite `--gsd` is nonsense and is rejected up front.
    ///
    /// `inf` used to slip through every gate: it is not NaN and not `<= 0`, and
    /// it inverts to a zoom of *negative* infinity, which is comfortably below
    /// the ceiling — so it validated, converted, and only then failed at export
    /// with "implies zoom 9223372036854775807". Every value that is not a
    /// finite positive GSD now fails at option validation, before the input is
    /// opened, naming the level and the requirement.
    #[test]
    fn non_finite_gsd_is_rejected_at_validation() {
        for bad in [f64::INFINITY, f64::NEG_INFINITY, f64::NAN, 0.0] {
            let opts = ConvertOptions {
                levels: LevelPlan::Gsds(vec![bad]),
                ..Default::default()
            };
            let err = validate_options(&opts).expect_err("a non-finite gsd must be rejected");
            assert!(
                matches!(err, ConvertError::InvalidLevels(_)),
                "gsd {bad}: got {err}"
            );
            let msg = err.to_string();
            assert!(
                msg.contains("gsd[0]") && msg.contains("finite"),
                "gsd {bad}: message must name the level and the requirement: {msg}"
            );
            // `resolve` is the second gate and must agree with the first.
            assert!(
                LevelPlan::Gsds(vec![bad]).resolve(GSD_TILE_BASE).is_err(),
                "gsd {bad} must not resolve"
            );
        }
    }

    /// #272: a configured spill dir must exist — fail fast at option
    /// validation instead of silently degrading to network re-fetch when
    /// the spill file cannot be created mid-convert.
    #[test]
    fn validate_options_rejects_missing_spill_dir() {
        let opts = ConvertOptions {
            spill_dir: Some(std::path::PathBuf::from(
                "/nonexistent/tylertoo-spill-dir-272",
            )),
            ..Default::default()
        };
        let err = validate_options(&opts).expect_err("missing spill dir must be rejected");
        let msg = err.to_string();
        assert!(msg.contains("spill-dir"), "error names the option: {msg}");
        assert!(
            msg.contains("/nonexistent/tylertoo-spill-dir-272"),
            "error names the path: {msg}"
        );
    }

    /// #513: both plan paths are validated at option time, BEFORE anything is
    /// scanned. `--save-plan` is written only once pass 1 and the assignment
    /// are done, so a bad target used to cost the whole scan and then leave
    /// no overview either.
    #[test]
    fn validate_options_preflights_the_plan_paths() {
        let dir = tempfile::tempdir().unwrap();

        // --plan that does not exist.
        let missing = dir.path().join("nope.plan");
        let msg = validate_options(&ConvertOptions {
            plan: Some(missing.clone()),
            ..Default::default()
        })
        .expect_err("an unreadable --plan must be rejected")
        .to_string();
        assert!(msg.contains("--plan"), "names the flag: {msg}");
        assert!(
            msg.contains(&missing.display().to_string()),
            "names the path: {msg}"
        );

        // --plan that exists but is not a plan: caught by the magic bytes,
        // long before pass-0 staging opens the input.
        let junk = dir.path().join("notaplan.parquet");
        std::fs::write(&junk, b"PAR1 definitely not a convert plan").unwrap();
        let msg = validate_options(&ConvertOptions {
            plan: Some(junk.clone()),
            ..Default::default()
        })
        .expect_err("a non-plan --plan must be rejected")
        .to_string();
        assert!(msg.contains("not a tylertoo convert plan"), "{msg}");
        assert!(msg.contains(&junk.display().to_string()), "{msg}");

        // A plan written by a FUTURE tylertoo: reported as the version skew
        // it is, not as "bad magic bytes", which sends whoever reads the
        // message looking for a corrupt file instead.
        let next = super::super::plan_state::PLAN_FORMAT_VERSION_BYTE + 1;
        let future = dir.path().join(format!("v{next}.plan"));
        let mut bytes = super::super::plan_state::PLAN_MAGIC.to_vec();
        bytes[7] = next;
        bytes.extend_from_slice(&0u64.to_le_bytes());
        std::fs::write(&future, &bytes).unwrap();
        let msg = validate_options(&ConvertOptions {
            plan: Some(future.clone()),
            ..Default::default()
        })
        .expect_err("a future plan format must be rejected")
        .to_string();
        assert!(
            msg.contains(&format!("format v{next}")),
            "names the version it found: {msg}"
        );
        assert!(!msg.contains("bad magic"), "{msg}");
        assert!(msg.contains(&future.display().to_string()), "{msg}");

        // --plan pointed at a directory.
        let msg = validate_options(&ConvertOptions {
            plan: Some(dir.path().to_path_buf()),
            ..Default::default()
        })
        .expect_err("a directory --plan must be rejected")
        .to_string();
        assert!(msg.contains("is a directory"), "{msg}");

        // --save-plan under a parent that does not exist (the issue's
        // unmounted /mnt/scratch).
        let unmounted = dir.path().join("mnt").join("scratch").join("x.plan");
        let msg = validate_options(&ConvertOptions {
            save_plan: Some(unmounted.clone()),
            ..Default::default()
        })
        .expect_err("an unwritable --save-plan parent must be rejected")
        .to_string();
        assert!(msg.contains("--save-plan"), "names the flag: {msg}");
        assert!(
            msg.contains(&unmounted.display().to_string()),
            "names the path: {msg}"
        );
        assert!(msg.contains("does not exist"), "{msg}");

        // A writable parent passes, and leaves the directory unchanged.
        let entries = || {
            std::fs::read_dir(dir.path())
                .unwrap()
                .map(|entry| entry.unwrap().file_name())
                .collect::<std::collections::BTreeSet<_>>()
        };
        let before = entries();
        let ok = dir.path().join("fine.plan");
        validate_options(&ConvertOptions {
            save_plan: Some(ok.clone()),
            ..Default::default()
        })
        .expect("a writable --save-plan target is accepted");
        assert_eq!(entries(), before, "preflight left an artifact behind");

        // Clobbering an existing plan is ALLOWED (matching how overview and
        // tiles treat their own outputs); only `pyramid` gates that behind
        // -f/--force. The overwrite is announced, not refused.
        std::fs::write(&ok, b"an older plan").unwrap();
        validate_options(&ConvertOptions {
            save_plan: Some(ok),
            ..Default::default()
        })
        .expect("an existing plan is overwritten, not refused");
    }

    /// #513 follow-up: an existing but UNWRITABLE target passed the
    /// parent-directory-only preflight and then died after the whole scan —
    /// the exact failure #513 exists to prevent, one level down. Clobbering
    /// an existing plan is allowed, so the preflight has to prove it can
    /// actually clobber this one.
    #[test]
    #[cfg(unix)]
    fn save_plan_preflight_rejects_an_unwritable_existing_target() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("in.parquet");
        write_input(&input, &synthetic_geometries(), false, None);
        let out = dir.path().join("out.parquet");

        // A read-only file in a perfectly writable directory.
        let locked = dir.path().join("locked.plan");
        std::fs::write(&locked, b"an older plan").unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o444)).unwrap();
        // Running as root defeats mode bits entirely; skip rather than lie.
        if std::fs::OpenOptions::new()
            .write(true)
            .open(&locked)
            .is_ok()
        {
            eprintln!("skipping: this user can write a mode-444 file (root?)");
            return;
        }

        // At OPTION time — before the input is even opened, let alone
        // scanned. Pre-fix this returned Ok(()) and the run died with a bare
        // `Permission denied` from `write_plan_file`, after pass 1.
        let err = validate_options(&ConvertOptions {
            save_plan: Some(locked.clone()),
            ..Default::default()
        })
        .expect_err("an unwritable existing plan must be rejected at option time")
        .to_string();
        assert!(
            err.contains("--save-plan") && err.contains("not writable"),
            "{err}"
        );

        let err = convert_to_overviews(
            &input,
            &out,
            &ConvertOptions {
                save_plan: Some(locked.clone()),
                ..Default::default()
            },
        )
        .expect_err("an unwritable existing plan must fail fast")
        .to_string();
        assert!(err.contains("--save-plan"), "names the flag: {err}");
        assert!(
            err.contains(&locked.display().to_string()),
            "names the path: {err}"
        );
        assert!(err.contains("not writable"), "names the reason: {err}");
        assert!(
            !out.exists(),
            "the run must not have got as far as writing an overview"
        );
        // The preflight only OBSERVES: the old plan is still there, intact.
        assert_eq!(std::fs::read(&locked).unwrap(), b"an older plan");

        // Made writable again, the same target is accepted.
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o644)).unwrap();
        validate_options(&ConvertOptions {
            save_plan: Some(locked.clone()),
            ..Default::default()
        })
        .expect("a writable existing plan is clobbered, not refused");
        assert_eq!(
            std::fs::read(&locked).unwrap(),
            b"an older plan",
            "the preflight must not truncate the file it probes"
        );
    }

    /// #452: "input has no geometry column" named no file, which is no help
    /// with a directory or glob of partitions. Every pipeline that looks
    /// for the column names the input.
    #[test]
    fn no_geometry_column_names_the_input() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("plain.parquet");
        let schema = Arc::new(Schema::new(vec![Field::new("id", DataType::Int64, false)]));
        let batch =
            RecordBatch::try_new(schema.clone(), vec![Arc::new(Int64Array::from(vec![1, 2]))])
                .unwrap();
        let mut writer =
            ArrowWriter::try_new(std::fs::File::create(&input).unwrap(), schema, None).unwrap();
        writer.write(&batch).unwrap();
        writer.close().unwrap();

        let exclude_all = PropertySelection {
            exclude_all: true,
            ..Default::default()
        };
        for (streaming, properties) in [
            (true, PropertySelection::default()),
            (false, PropertySelection::default()),
            (true, exclude_all),
        ] {
            let err = super::super::source::with_eager_input(!streaming, || {
                convert_to_overviews(
                    &input,
                    dir.path().join("out.parquet"),
                    &ConvertOptions {
                        properties: properties.clone(),
                        ..Default::default()
                    },
                )
            })
            .expect_err("no geometry column");
            assert!(
                matches!(err, ConvertError::NoGeometryColumn { .. }),
                "{err:?}"
            );
            let msg = err.to_string();
            assert!(
                msg.contains(&input.display().to_string()),
                "streaming={streaming} {properties:?}: names the input: {msg}"
            );
        }
    }

    /// #513: the preflight runs before a single input byte is read — the
    /// whole point is not paying for pass 1 first.
    #[test]
    fn save_plan_preflight_fails_before_the_scan() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("in.parquet");
        write_input(&input, &synthetic_geometries(), false, None);
        let out = dir.path().join("out.parquet");

        let err = convert_to_overviews(
            &input,
            &out,
            &ConvertOptions {
                save_plan: Some(dir.path().join("mnt").join("scratch").join("x.plan")),
                ..Default::default()
            },
        )
        .expect_err("must fail fast")
        .to_string();
        assert!(err.contains("--save-plan"), "{err}");
        assert!(err.contains("does not exist"), "names the reason: {err}");
        assert!(
            !out.exists(),
            "the run must not have got as far as writing an overview"
        );

        let err = convert_to_overviews(
            &input,
            &out,
            &ConvertOptions {
                plan: Some(dir.path().join("absent.plan")),
                ..Default::default()
            },
        )
        .expect_err("must fail fast")
        .to_string();
        assert!(err.contains("--plan"), "{err}");
        assert!(err.contains("cannot be read"), "names the reason: {err}");
        assert!(!out.exists(), "{err}");
    }

    // --- synthetic GeoParquet input builders --------------------------------

    /// A mix of points, lines, and polygons spread far apart so coarse-level
    /// thinning keeps distinct cell winners.
    #[cfg(test)]
    fn synthetic_geometries() -> Vec<Geometry<f64>> {
        let mut geoms = Vec::new();
        // Points on a coarse grid (meters, EPSG:3857-ish scale via 4326? we use
        // 4326 degrees here, but coordinates are just far apart).
        for i in 0..6 {
            let x = i as f64 * 5.0;
            let y = i as f64 * 3.0;
            geoms.push(Geometry::Point(Point::new(x, y)));
        }
        // A few multi-vertex lines.
        for i in 0..4 {
            let base = 40.0 + i as f64 * 10.0;
            let ls = LineString::from(
                (0..12)
                    .map(|k| {
                        (
                            base + k as f64 * 0.5,
                            (k as f64 * 0.6).sin() + i as f64 * 8.0,
                        )
                    })
                    .collect::<Vec<_>>(),
            );
            geoms.push(Geometry::LineString(ls));
        }
        // Polygons of varying size.
        for i in 0..4 {
            let cx = -60.0 + i as f64 * 12.0;
            let cy = -40.0 - i as f64 * 5.0;
            let half = 2.0 + i as f64 * 1.5;
            let ext = LineString::from(vec![
                (cx - half, cy - half),
                (cx + half, cy - half),
                (cx + half, cy + half),
                (cx - half, cy + half),
                (cx - half, cy - half),
            ]);
            geoms.push(Geometry::Polygon(Polygon::new(ext, vec![])));
        }
        geoms
    }

    fn build_geometry_array(geoms: &[Geometry<f64>]) -> geoarrow::array::GeometryArray {
        let typ = GeometryType::new(Default::default());
        let mut b = GeometryBuilder::new(typ).with_prefer_multi(false);
        b.extend_from_iter(geoms.iter().map(Some));
        b.finish()
    }

    /// Write a valid GeoParquet file (WKB, covering) with id/name/rank props and
    /// the given geometries. `extra_level_col` injects a `level` Int32 column to
    /// exercise the reserved-column auto-rename path (#288). `crs_projjson`
    /// overrides the geometry CRS.
    fn write_input(
        path: &Path,
        geoms: &[Geometry<f64>],
        extra_level_col: bool,
        crs_metadata: Option<geoarrow::datatypes::Metadata>,
    ) {
        let n = geoms.len();
        let id = Int64Array::from((0..n as i64).collect::<Vec<_>>());
        let name = StringArray::from((0..n).map(|i| format!("f{i}")).collect::<Vec<_>>());
        let rank = Float64Array::from((0..n).map(|i| (n - i) as f64).collect::<Vec<_>>());

        let geom_arr = if let Some(md) = crs_metadata {
            let typ = GeometryType::new(Arc::new(md));
            let mut b = GeometryBuilder::new(typ).with_prefer_multi(false);
            b.extend_from_iter(geoms.iter().map(Some));
            b.finish()
        } else {
            build_geometry_array(geoms)
        };
        let geom_field = geom_arr.data_type().to_field("geometry", true);

        let mut fields = vec![
            Arc::new(Field::new("id", DataType::Int64, false)),
            Arc::new(Field::new("name", DataType::Utf8, false)),
            Arc::new(Field::new("rank", DataType::Float64, false)),
        ];
        let mut columns: Vec<Arc<dyn Array>> = vec![Arc::new(id), Arc::new(name), Arc::new(rank)];
        if extra_level_col {
            fields.push(Arc::new(Field::new("level", DataType::Int32, false)));
            columns.push(Arc::new(arrow_array::Int32Array::from(vec![0i32; n])));
        }
        fields.push(Arc::new(geom_field));
        columns.push(geom_arr.to_array_ref());

        let schema = Arc::new(Schema::new(fields));
        let batch = RecordBatch::try_new(schema.clone(), columns).unwrap();

        let gpq_options = GeoParquetWriterOptionsBuilder::default()
            .set_encoding(GeoParquetWriterEncoding::WKB)
            .set_generate_covering(true)
            .build();
        let encoder = GeoParquetRecordBatchEncoder::try_new(&schema, &gpq_options).unwrap();
        let target_schema = encoder.target_schema();

        let file = std::fs::File::create(path).unwrap();
        let mut writer = ArrowWriter::try_new(file, target_schema, None).unwrap();
        // encode_record_batch requires &mut encoder.
        let mut encoder = encoder;
        let encoded = encoder.encode_record_batch(&batch).unwrap();
        writer.write(&encoded).unwrap();
        writer.append_key_value_metadata(encoder.into_keyvalue().unwrap());
        writer.close().unwrap();
    }

    // --- #451: the assume-WGS84 fallback must be visible ---------------------

    /// Write a parquet file with WKB points whose geometry column is found
    /// by NAME only: no `geo` key-value metadata at all — the shape that
    /// makes the reader assume WGS84.
    fn write_input_without_geo_metadata(path: &Path, coords: &[(f64, f64)]) {
        use arrow_array::BinaryArray;

        fn point_wkb(x: f64, y: f64) -> Vec<u8> {
            let mut v = Vec::with_capacity(21);
            v.push(1u8); // little-endian
            v.extend_from_slice(&1u32.to_le_bytes()); // wkbPoint
            v.extend_from_slice(&x.to_le_bytes());
            v.extend_from_slice(&y.to_le_bytes());
            v
        }

        let payloads: Vec<Vec<u8>> = coords.iter().map(|&(x, y)| point_wkb(x, y)).collect();
        let md: std::collections::HashMap<String, String> = [(
            "ARROW:extension:name".to_string(),
            "geoarrow.wkb".to_string(),
        )]
        .into();
        let geom_field = Field::new("geometry", DataType::Binary, true).with_metadata(md);
        let schema = Arc::new(Schema::new(vec![
            Arc::new(Field::new("id", DataType::Int64, false)),
            Arc::new(geom_field),
        ]));
        let batch = RecordBatch::try_new(
            schema.clone(),
            vec![
                Arc::new(Int64Array::from(
                    (0..coords.len() as i64).collect::<Vec<_>>(),
                )),
                Arc::new(BinaryArray::from_iter_values(payloads.iter())),
            ],
        )
        .unwrap();
        let file = std::fs::File::create(path).unwrap();
        let mut writer = ArrowWriter::try_new(file, schema, None).unwrap();
        writer.write(&batch).unwrap();
        writer.close().unwrap();
    }

    /// #451: when the input declares no CRS at all the reader assumes WGS84,
    /// and the report must say so — in BOTH pipelines — so the assumption
    /// stays visible after the warning has scrolled by.
    #[test]
    fn report_flags_the_assumed_wgs84_fallback() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("in.parquet");
        let coords: Vec<(f64, f64)> = (0..8).map(|i| (i as f64 * 4.0, i as f64 * 2.0)).collect();
        write_input_without_geo_metadata(&input, &coords);

        for streaming in [true, false] {
            let out = dir.path().join(format!("out-{streaming}.parquet"));
            let report = super::super::source::with_eager_input(!streaming, || {
                convert_to_overviews(&input, &out, &ConvertOptions::default())
            })
            .unwrap();
            assert!(
                report.crs_assumed_wgs84,
                "streaming={streaming}: the WGS84 assumption must surface on the report"
            );
        }
    }

    /// #708: the report carries the input's GeoParquet version verdict.
    #[test]
    fn report_carries_the_geo_version() {
        let dir = tempfile::tempdir().unwrap();
        let bare = dir.path().join("bare.parquet");
        let coords: Vec<(f64, f64)> = (0..8).map(|i| (i as f64 * 4.0, i as f64 * 2.0)).collect();
        write_input_without_geo_metadata(&bare, &coords);
        let declared = dir.path().join("declared.parquet");
        write_input(&declared, &synthetic_geometries(), false, None);
        let run = |input: &Path, name: &str| {
            convert_to_overviews(input, dir.path().join(name), &ConvertOptions::default()).unwrap()
        };
        use crate::resolved_schema::GeoVersion;
        assert_eq!(run(&bare, "o1.parquet").geo_version, GeoVersion::Missing);
        let r = run(&declared, "o2.parquet");
        assert!(
            matches!(r.geo_version, GeoVersion::Known(_)),
            "{:?}",
            r.geo_version
        );
        let json = serde_json::to_value(&r.geo_version).unwrap();
        assert_eq!(json["status"], "known");
    }

    /// #451 counterpart: a file that *declares* its CRS — explicitly or via
    /// the spec's omitted-crs-means-CRS84 rule — is never flagged.
    #[test]
    fn report_does_not_flag_a_declared_crs() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("in.parquet");
        write_input(&input, &synthetic_geometries(), false, None);

        for streaming in [true, false] {
            let out = dir.path().join(format!("out-{streaming}.parquet"));
            let report = super::super::source::with_eager_input(!streaming, || {
                convert_to_overviews(&input, &out, &ConvertOptions::default())
            })
            .unwrap();
            assert!(!report.crs_assumed_wgs84, "streaming={streaming}");
        }
    }

    /// Either format: partitioning still writes the level-banded one.
    trait ReadLevel {
        fn num_levels(&self) -> usize;
        fn batches(&self, level: usize) -> Vec<RecordBatch>;
    }

    impl ReadLevel for Levels {
        fn num_levels(&self) -> usize {
            self.num_levels()
        }

        fn batches(&self, level: usize) -> Vec<RecordBatch> {
            let read = self.read_level(level, None).unwrap();
            read.map(Result::unwrap).collect()
        }
    }

    impl ReadLevel for OverviewReader {
        fn num_levels(&self) -> usize {
            self.num_levels()
        }

        fn batches(&self, level: usize) -> Vec<RecordBatch> {
            let read = self.read_level(level, None).unwrap();
            read.map(Result::unwrap).collect()
        }
    }

    fn open_levels(path: &Path) -> Box<dyn ReadLevel> {
        match Levels::open(path) {
            Ok(levels) => Box::new(levels),
            Err(_) => Box::new(OverviewReader::open(path).unwrap()),
        }
    }

    /// Read (id, name, rank, geometry) for a single level from an overview file.
    fn read_level_rows(
        reader: &(impl ReadLevel + ?Sized),
        level: usize,
    ) -> Vec<(i64, String, f64, Geometry<f64>)> {
        use arrow_array::cast::AsArray;
        use arrow_array::types::Float64Type;
        let mut out = Vec::new();
        for batch in reader.batches(level) {
            let ids = batch
                .column(batch.schema().index_of("id").unwrap())
                .as_primitive::<arrow_array::types::Int64Type>()
                .clone();
            let names = batch
                .column(batch.schema().index_of("name").unwrap())
                .as_string::<i32>()
                .clone();
            let ranks = batch
                .column(batch.schema().index_of("rank").unwrap())
                .as_primitive::<Float64Type>()
                .clone();
            let gcol = batch.column(batch.schema().index_of("geometry").unwrap());
            let garr: Arc<dyn GeoArrowArray> = from_arrow_array(
                gcol.as_ref(),
                batch
                    .schema()
                    .field(batch.schema().index_of("geometry").unwrap()),
            )
            .unwrap();
            let mut gvec = Vec::new();
            extract_geometries_from_array(
                garr.as_ref(),
                &mut gvec,
                &crate::diagnostics::Diagnostics::default(),
            )
            .unwrap();
            for (i, g) in gvec.iter().enumerate() {
                out.push((
                    ids.value(i),
                    names.value(i).to_string(),
                    ranks.value(i),
                    g.clone(),
                ));
            }
        }
        out
    }

    // --- multi-partition input (v0.7) ----------------------------------------

    /// Write a valid GeoParquet partition holding `geoms[range]` with the
    /// SAME global id/name/rank values [`write_input`] assigns, so the
    /// concatenation of partitions equals the single file row-for-row.
    /// `row_group_rows` caps rows per row group (None = single row group).
    fn write_input_partition(
        path: &Path,
        geoms: &[Geometry<f64>],
        range: std::ops::Range<usize>,
        row_group_rows: Option<usize>,
    ) {
        use tylertoo_io::test_support::WriterProperties;
        let total = geoms.len();
        let idx: Vec<usize> = range.collect();
        let id = Int64Array::from(idx.iter().map(|&i| i as i64).collect::<Vec<_>>());
        let name = StringArray::from(idx.iter().map(|&i| format!("f{i}")).collect::<Vec<_>>());
        let rank = Float64Array::from(idx.iter().map(|&i| (total - i) as f64).collect::<Vec<_>>());
        let part_geoms: Vec<Geometry<f64>> = idx.iter().map(|&i| geoms[i].clone()).collect();
        let geom_arr = build_geometry_array(&part_geoms);
        let geom_field = geom_arr.data_type().to_field("geometry", true);

        let fields = vec![
            Arc::new(Field::new("id", DataType::Int64, false)),
            Arc::new(Field::new("name", DataType::Utf8, false)),
            Arc::new(Field::new("rank", DataType::Float64, false)),
            Arc::new(geom_field),
        ];
        let columns: Vec<Arc<dyn Array>> = vec![
            Arc::new(id),
            Arc::new(name),
            Arc::new(rank),
            geom_arr.to_array_ref(),
        ];
        let schema = Arc::new(Schema::new(fields));
        let batch = RecordBatch::try_new(schema.clone(), columns).unwrap();

        let gpq_options = GeoParquetWriterOptionsBuilder::default()
            .set_encoding(GeoParquetWriterEncoding::WKB)
            .set_generate_covering(true)
            .build();
        let mut encoder = GeoParquetRecordBatchEncoder::try_new(&schema, &gpq_options).unwrap();
        let target_schema = encoder.target_schema();
        let props = row_group_rows.map(|n| {
            WriterProperties::builder()
                .set_max_row_group_row_count(Some(n))
                .build()
        });
        let file = std::fs::File::create(path).unwrap();
        let mut writer = ArrowWriter::try_new(file, target_schema, props).unwrap();
        let encoded = encoder.encode_record_batch(&batch).unwrap();
        writer.write(&encoded).unwrap();
        writer.append_key_value_metadata(encoder.into_keyvalue().unwrap());
        writer.close().unwrap();
    }

    fn convert_sources_and_export(
        source: &crate::input_set::ConvertSource,
        workdir: &Path,
        tag: &str,
        opts: &ConvertOptions,
    ) -> Vec<u8> {
        use crate::overview::export::{export_pmtiles, ExportOptions};
        let overview = workdir.join(format!("{tag}-overview.parquet"));
        let pmtiles = workdir.join(format!("{tag}.pmtiles"));
        convert_to_overviews_sources(source, &overview, opts).unwrap();
        export_pmtiles(&overview, &pmtiles, &ExportOptions::default()).unwrap();
        std::fs::read(&pmtiles).unwrap()
    }

    /// Convert `input` and export to PMTiles; returns the archive bytes.
    /// PMTiles export is byte-deterministic (unlike the overview parquet
    /// footer), so multi/single equivalence is asserted on these bytes.
    fn convert_and_export(input: &Path, workdir: &Path, opts: &ConvertOptions) -> Vec<u8> {
        let stem = input
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .replace('.', "_");
        let source = crate::input_set::ConvertSource::resolve_path(input).unwrap();
        convert_sources_and_export(&source, workdir, &stem, opts)
    }

    fn multi_test_options() -> ConvertOptions {
        ConvertOptions {
            mode: Mode::Duplicating,
            levels: LevelPlan::ZoomRange {
                min_zoom: 2,
                max_zoom: 8,
            },
            ..Default::default()
        }
    }

    /// THE anchor: identical rows as (a) one parquet file and (b) three
    /// partition files must produce byte-identical PMTiles. All passes see
    /// the same rows in the same order (winner tables are keyed by global
    /// row offset), so the outputs match exactly.
    #[test]
    fn multi_partition_output_matches_single_file() {
        let geoms = synthetic_geometries();
        let n = geoms.len();
        let dir = tempfile::tempdir().unwrap();
        let single = dir.path().join("single.parquet");
        write_input_partition(&single, &geoms, 0..n, None);
        let parts = dir.path().join("parts");
        std::fs::create_dir(&parts).unwrap();
        write_input_partition(&parts.join("part-000.parquet"), &geoms, 0..5, None);
        write_input_partition(&parts.join("part-001.parquet"), &geoms, 5..9, None);
        write_input_partition(&parts.join("part-002.parquet"), &geoms, 9..n, None);

        let opts = multi_test_options();
        let report =
            convert_to_overviews(&parts, dir.path().join("probe-overview.parquet"), &opts).unwrap();
        assert_eq!(report.input_features, n);
        assert_eq!(report.row_groups_total, 3, "one row group per partition");

        let pm_single = convert_and_export(&single, dir.path(), &opts);
        let pm_multi = convert_and_export(&parts, dir.path(), &opts);
        assert!(
            pm_single == pm_multi,
            "multi-partition output must be byte-identical to single-file \
             ({} vs {} bytes)",
            pm_single.len(),
            pm_multi.len()
        );
    }

    /// The read batch size is a memory knob, never an output one: Overture
    /// buildings planned 6-row batches where a narrower read plans 8,192, and
    /// both must write the same archive. Small polygons over 3 parts, so
    /// batches split row groups, parts and the levels' tiny-polygon dropping.
    #[test]
    fn read_batch_size_does_not_change_output_bytes() {
        let geoms: Vec<Geometry<f64>> = (0..3000)
            .map(|i| {
                let (x, y) = (f64::from(i % 60) * 0.05, f64::from(i / 60) * 0.05);
                let s = 0.0005 * f64::from(1 + i % 7);
                Geometry::Polygon(geo::Rect::new((x, y), (x + s, y + s)).to_polygon())
            })
            .collect();
        let dir = tempfile::tempdir().unwrap();
        let parts = dir.path().join("parts");
        std::fs::create_dir(&parts).unwrap();
        write_input_partition(&parts.join("part-000.parquet"), &geoms, 0..1000, Some(300));
        write_input_partition(
            &parts.join("part-001.parquet"),
            &geoms,
            1000..3000,
            Some(300),
        );
        let archive = |rows: usize| {
            let opts = ConvertOptions {
                read_batch_size: rows,
                levels: LevelPlan::ZoomRange {
                    min_zoom: 0,
                    max_zoom: 12,
                },
                ..Default::default()
            };
            let work = dir.path().join(format!("rows-{rows}"));
            std::fs::create_dir(&work).unwrap();
            convert_and_export(&parts, &work, &opts)
        };
        let (small, large) = (archive(6), archive(8192));
        assert!(
            small == large,
            "6- and 8192-row reads differ ({} vs {} bytes)",
            small.len(),
            large.len()
        );
    }

    /// A 0-row partition mid-set is skipped cleanly: global row offsets are
    /// unaffected and the output still matches the single-file equivalent.
    #[test]
    fn multi_partition_zero_row_part_matches_single_file() {
        let geoms = synthetic_geometries();
        let n = geoms.len();
        let dir = tempfile::tempdir().unwrap();
        let single = dir.path().join("single.parquet");
        write_input_partition(&single, &geoms, 0..n, None);
        let parts = dir.path().join("parts");
        std::fs::create_dir(&parts).unwrap();
        write_input_partition(&parts.join("part-000.parquet"), &geoms, 0..5, None);
        write_input_partition(&parts.join("part-001.parquet"), &geoms, 5..5, None); // 0 rows
        write_input_partition(&parts.join("part-002.parquet"), &geoms, 5..n, None);

        let opts = multi_test_options();
        let pm_single = convert_and_export(&single, dir.path(), &opts);
        let pm_multi = convert_and_export(&parts, dir.path(), &opts);
        assert!(
            pm_single == pm_multi,
            "0-row partition must not shift rows or offsets"
        );
    }

    /// bbox row-group pruning (#102) composes with multi-partition input:
    /// the selection is per part, offsets stay aligned across the pruned
    /// read, and the output matches the single-file bbox extract.
    #[test]
    fn multi_partition_bbox_selection_matches_single_file() {
        let geoms = synthetic_geometries();
        let n = geoms.len();
        let dir = tempfile::tempdir().unwrap();
        let single = dir.path().join("single.parquet");
        write_input_partition(&single, &geoms, 0..n, Some(2));
        let parts = dir.path().join("parts");
        std::fs::create_dir(&parts).unwrap();
        write_input_partition(&parts.join("part-000.parquet"), &geoms, 0..6, Some(2));
        write_input_partition(&parts.join("part-001.parquet"), &geoms, 6..10, Some(2));
        write_input_partition(&parts.join("part-002.parquet"), &geoms, 10..n, Some(2));

        // Points (x 0..25) and polygons (x -78..-15) only; the lines
        // (x 40..96) fall outside, so their row groups prune away.
        let bbox = Some([-100.0, -70.0, 30.0, 20.0]);
        let opts = ConvertOptions {
            bbox,
            ..multi_test_options()
        };
        let report =
            convert_to_overviews(&parts, dir.path().join("probe-overview.parquet"), &opts).unwrap();
        assert!(
            report.row_groups_read < report.row_groups_total,
            "bbox must prune row groups across parts: {}/{}",
            report.row_groups_read,
            report.row_groups_total
        );

        let pm_single = convert_and_export(&single, dir.path(), &opts);
        let pm_multi = convert_and_export(&parts, dir.path(), &opts);
        assert!(
            pm_single == pm_multi,
            "per-part bbox selection must keep offsets aligned"
        );
    }

    /// Partitions disagreeing on CRS are rejected at resolve time with an
    /// error naming the offending file.
    #[test]
    fn multi_partition_crs_mismatch_rejected() {
        let geoms = synthetic_geometries();
        let dir = tempfile::tempdir().unwrap();
        let parts = dir.path().join("parts");
        std::fs::create_dir(&parts).unwrap();
        write_input(&parts.join("a.parquet"), &geoms, false, None);
        // A CRS the reader cannot reproject in the second partition (also
        // differs in geometry extension metadata — either check may fire;
        // both name the file). A reprojected CRS, EPSG:3857 included, would
        // read as lon/lat and agree (#670).
        let projjson = serde_json::json!({
            "type": "ProjectedCRS",
            "name": "Somewhere / Custom",
            "id": { "authority": "EPSG", "code": 999_999 }
        });
        let md = geoarrow::datatypes::Metadata::new(
            geoarrow::datatypes::Crs::from_projjson(projjson),
            None,
        );
        write_input(&parts.join("b.parquet"), &geoms, false, Some(md));

        let err = convert_to_overviews(
            &parts,
            dir.path().join("out.parquet"),
            &multi_test_options(),
        )
        .unwrap_err();
        match err {
            ConvertError::Input(crate::input::InputError::IncompatiblePartition {
                offender,
                ..
            }) => {
                assert!(offender.ends_with("b.parquet"), "offender: {offender}");
            }
            other => panic!("expected IncompatiblePartition, got {other:?}"),
        }
    }

    // --- tests --------------------------------------------------------------

    /// A lon/lat geometry as the overview stores it.
    fn mercator(g: &Geometry<f64>) -> Geometry<f64> {
        Crs::Epsg4326.geometry_to_mercator(g.clone())
    }

    #[test]
    fn duplicating_canonical_matches_input() {
        let geoms = synthetic_geometries();
        let tin = tempfile::NamedTempFile::new().unwrap();
        let tout = tempfile::NamedTempFile::new().unwrap();
        write_input(tin.path(), &geoms, false, None);

        let opts = ConvertOptions {
            mode: Mode::Duplicating,
            levels: LevelPlan::ZoomRange {
                min_zoom: 2,
                max_zoom: 8,
            },
            ..Default::default()
        };
        let report = convert_to_overviews(tin.path(), tout.path(), &opts).unwrap();

        // Output validates clean.
        let vr = validate_file(tout.path()).unwrap();
        assert!(
            vr.is_valid(),
            "failures: {:?}",
            vr.failures().collect::<Vec<_>>()
        );

        let reader = Levels::open(tout.path()).unwrap();
        let canonical = reader.num_levels() - 1;

        // Canonical row count == input row count, values identical & in order.
        let rows = read_level_rows(&reader, canonical);
        assert_eq!(rows.len(), geoms.len());
        for (i, (id, name, rank, geom)) in rows.iter().enumerate() {
            assert_eq!(*id, i as i64);
            assert_eq!(name, &format!("f{i}"));
            assert_eq!(*rank, (geoms.len() - i) as f64);
            assert!(
                near(geom, &mercator(&geoms[i])),
                "canonical geometry must be the source's: {geom:?}"
            );
        }

        // Report canonical level feature count matches input.
        assert_eq!(report.input_features, geoms.len());
        assert_eq!(report.levels[canonical].feature_count, geoms.len());
    }

    #[test]
    fn duplicating_coarse_levels_monotone() {
        let geoms = synthetic_geometries();
        let tin = tempfile::NamedTempFile::new().unwrap();
        let tout = tempfile::NamedTempFile::new().unwrap();
        write_input(tin.path(), &geoms, false, None);

        let opts = ConvertOptions {
            mode: Mode::Duplicating,
            levels: LevelPlan::ZoomRange {
                min_zoom: 1,
                max_zoom: 10,
            },
            ..Default::default()
        };
        let report = convert_to_overviews(tin.path(), tout.path(), &opts).unwrap();

        // Feature and vertex counts are monotonically non-decreasing coarse→fine.
        for w in report.levels.windows(2) {
            assert!(
                w[0].feature_count <= w[1].feature_count,
                "feature counts not monotone: {:?}",
                report.levels
            );
            assert!(
                w[0].vertex_count <= w[1].vertex_count,
                "vertex counts not monotone: {:?}",
                report.levels
            );
        }
        // Canonical has all features.
        assert_eq!(report.levels.last().unwrap().feature_count, geoms.len());

        // level column consistent with footer bands (validator covers this).
        assert!(validate_file(tout.path()).unwrap().is_valid());
    }

    // ---- convert-side level ceiling (#541) ----------------------------------

    /// Densely sampled, multi-scale-wiggly lines and rings: geometry for which
    /// cascading is not a no-op.
    ///
    /// `synthetic_geometries` is deliberately sparse — every vertex survives
    /// every tolerance — so a level built by folding through the finer levels
    /// and one built in a single step from canonical geometry come out
    /// IDENTICAL there, and a ceiling test over it would pass with the fold
    /// removed. These carry detail at each rung of the ladder, so RDP removes
    /// a different vertex subset at every step and the two disagree.
    #[cfg(test)]
    fn cascade_sensitive_geometries() -> Vec<Geometry<f64>> {
        // A smooth curve will not do: RDP at a coarse tolerance picks its
        // extrema, a fine pre-pass keeps those same extrema, and cascading
        // lands on the identical vertex subset. Broadband NOISE is what makes
        // the fold order observable — the fine step removes points the coarse
        // step would have chosen, so it recurses differently. Deterministic
        // (a fixed LCG), so the fixture is stable across runs and platforms.
        fn noise(seed: &mut u64) -> f64 {
            *seed = seed
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            (*seed >> 40) as f64 / (1u64 << 24) as f64 - 0.5
        }
        let mut seed: u64 = 0x2545_F491_4F6C_DD1D;
        let wiggle = |seed: &mut u64, x0: f64, y0: f64| -> Vec<(f64, f64)> {
            (0..400)
                .map(|k| {
                    let t = k as f64;
                    (
                        x0 + t * 0.0008 + 0.0006 * noise(seed),
                        y0 + 0.02 * (t * 0.05).sin() + 0.02 * noise(seed),
                    )
                })
                .collect()
        };
        let mut geoms = Vec::new();
        for f in 0..6 {
            let (x0, y0) = (-60.0 + f as f64 * 20.0, -20.0 + f as f64 * 6.0);
            geoms.push(Geometry::LineString(LineString::from(wiggle(
                &mut seed, x0, y0,
            ))));
            // A ring of the same crinkly boundary, closed back along a
            // straight edge — big enough to clear the visibility gate at
            // every level, so it exercises the polygon fold too.
            let mut ring = wiggle(&mut seed, x0, y0 + 3.0);
            let (lx, ly) = *ring.last().unwrap();
            ring.push((lx, ly - 1.5));
            ring.push((x0, y0 + 1.5));
            ring.push(ring[0]);
            geoms.push(Geometry::Polygon(Polygon::new(
                LineString::from(ring),
                vec![],
            )));
            // Small crinkly blobs, sized to fall under the visibility gate
            // partway UP the ladder. Under `CollapseMode::Point` (which the
            // ceiling test turns on for exactly this reason) the cascade
            // collapses them at the level where they first go sub-tolerance,
            // taking the centroid of the geometry SIMPLIFIED to that point;
            // a fold that skipped the finer steps would take the canonical
            // centroid instead, and the two are different coordinates.
            for s in 0..4 {
                let scale = 0.004 * 2f64.powi(s);
                let cx = x0 + 0.4 + s as f64 * 0.3;
                let cy = y0 - 1.0;
                let blob: Vec<(f64, f64)> = (0..64)
                    .map(|k| {
                        let a = k as f64 / 64.0 * std::f64::consts::TAU;
                        let r = scale * (1.0 + 0.5 * noise(&mut seed));
                        (cx + r * a.cos(), cy + r * a.sin())
                    })
                    .collect();
                let mut ring = blob;
                ring.push(ring[0]);
                geoms.push(Geometry::Polygon(Polygon::new(
                    LineString::from(ring),
                    vec![],
                )));
            }
        }
        geoms
    }

    /// THE #541 invariant, as a reusable oracle.
    ///
    /// A level-capped convert (the sharded build's coarse job) must produce,
    /// for every level it *does* build, exactly what the uncapped run built —
    /// row for row, geometry for geometry — and must save a **byte-identical**
    /// convert plan, because the data shards consume that plan and nothing
    /// about them changes.
    ///
    /// The geometry half is the delicate one: with cascading on (the
    /// default), a coarse level's geometry is canonical geometry folded
    /// through *every* finer level's GSD in turn. Skipping those levels'
    /// OUTPUT is legal; skipping their fold steps is not, and would show up
    /// here as coordinates that differ in the last simplification.
    ///
    /// Returns the full and capped outputs' reports and paths so a caller can
    /// assert more about them.
    fn assert_level_ceiling_parity(
        dir: &Path,
        geoms: &[Geometry<f64>],
        base: &ConvertOptions,
        ceiling: u8,
    ) -> (ConvertReport, PathBuf, ConvertReport, PathBuf) {
        let input = dir.join("in.parquet");
        write_input(&input, geoms, false, None);

        let full_out = dir.join("full.parquet");
        let full_plan = dir.join("full.plan");
        let full = convert_to_overviews(
            &input,
            &full_out,
            &ConvertOptions {
                save_plan: Some(full_plan.clone()),
                ..base.clone()
            },
        )
        .unwrap();

        let capped_out = dir.join("capped.parquet");
        let capped_plan = dir.join("capped.plan");
        let capped = convert_to_overviews(
            &input,
            &capped_out,
            &ConvertOptions {
                zoom_ceiling: Some(ceiling),
                save_plan: Some(capped_plan.clone()),
                ..base.clone()
            },
        )
        .unwrap();

        // (1) The plan is the fleet's contract: byte-identical, or every data
        // shard would refuse (or worse, accept) a different pyramid.
        assert_eq!(
            std::fs::read(&full_plan).unwrap(),
            std::fs::read(&capped_plan).unwrap(),
            "the capped coarse job must save the plan a full run saves"
        );

        // (1b) #560: and so must a PLAN-ONLY run, which skips pass 2
        // altogether. Same three legs, same bytes: neither the level ceiling
        // nor "don't materialize anything" may reach the artifact the data
        // shards consume.
        let only_plan = dir.join("plan-only.plan");
        let only = write_convert_plan(
            &input,
            &ConvertOptions {
                save_plan: Some(only_plan.clone()),
                ..base.clone()
            },
        )
        .unwrap();
        assert_eq!(
            std::fs::read(&full_plan).unwrap(),
            std::fs::read(&only_plan).unwrap(),
            "a plan-only run must save the plan a full run saves"
        );
        // The report describes the assignment, so every level the full run
        // WROTE must be in it (a planned level can still be dropped later, at
        // write time, when all its geometry collapses — pass 2's business,
        // which a plan-only run never reaches).
        assert_eq!(only.input_features, full.input_features);
        assert_eq!(only.path, only_plan);
        assert_eq!(
            only.plan_bytes,
            std::fs::metadata(&only_plan).unwrap().len()
        );
        let only_zooms: Vec<Option<u8>> = only.levels.iter().map(|l| l.zoom).collect();
        for l in &full.levels {
            assert!(
                only_zooms.contains(&l.zoom),
                "plan-only report is missing z{:?} that the full run wrote: {only_zooms:?}",
                l.zoom
            );
        }

        // (2) The capped run built exactly the levels at or coarser than the
        // ceiling — and the cap really did bite, or (3) would be vacuous.
        let want: Vec<&LevelReport> = full
            .levels
            .iter()
            .filter(|l| l.zoom.is_some_and(|z| z <= ceiling))
            .collect();
        assert!(
            !want.is_empty() && want.len() < full.levels.len(),
            "the fixture must straddle the ceiling: full levels {:?}",
            full.levels.iter().map(|l| l.zoom).collect::<Vec<_>>()
        );
        assert_eq!(
            capped.levels.iter().map(|l| l.zoom).collect::<Vec<_>>(),
            want.iter().map(|l| l.zoom).collect::<Vec<_>>(),
            "the capped run must hold exactly the levels at or coarser than z{ceiling}"
        );

        // (3) Row for row, geometry for geometry.
        let full_rdr = Levels::open(&full_out).unwrap();
        let capped_rdr = Levels::open(&capped_out).unwrap();
        for (level, spec) in capped.levels.iter().enumerate() {
            assert_eq!(
                read_level_rows(&capped_rdr, level),
                read_level_rows(&full_rdr, level),
                "level {level} (z{:?}) differs between the capped and full runs",
                spec.zoom
            );
        }

        // (4) The capped file describes itself as partial (#541 review), and
        // is structurally sound otherwise; the full file carries no marker.
        assert_eq!(
            capped_rdr
                .meta()
                .generalization
                .as_ref()
                .and_then(|g| g.zoom_ceiling),
            Some(ceiling),
            "the capped footer must record the ceiling"
        );
        assert_eq!(
            full_rdr
                .meta()
                .generalization
                .as_ref()
                .and_then(|g| g.zoom_ceiling),
            None,
            "a complete file must not carry the partial marker"
        );
        let vr = validate_file(&capped_out).unwrap();
        let failed: Vec<&str> = vr.failures().map(|c| c.name.as_str()).collect();
        assert_eq!(
            failed,
            vec!["complete_pyramid"],
            "a partial overview fails exactly the completeness check: {vr:?}"
        );
        assert!(validate_file(&full_out).unwrap().is_valid());

        // (5) And the serial engine, which derives each level from the full
        // chain, agrees with the one that cascades past the cap.
        let serial_out = dir.join("serial.parquet");
        let serial = convert_to_overviews_strategy(
            &input,
            &serial_out,
            &ConvertOptions {
                zoom_ceiling: Some(ceiling),
                ..base.clone()
            },
            super::super::stream::Pass2Strategy::Serial,
        )
        .unwrap();
        assert_eq!(serial.levels.len(), capped.levels.len());
        let serial_rdr = OverviewReader::open(&serial_out).unwrap();
        for level in 0..capped.levels.len() {
            let serial = read_level_rows(&serial_rdr, level);
            let capped = read_level_rows(&capped_rdr, level);
            assert_eq!(serial.len(), capped.len());
            for (a, b) in serial.iter().zip(&capped) {
                assert!(
                    (a.0, &a.1, a.2) == (b.0, &b.1, b.2) && near(&a.3, &b.3),
                    "level {level}: the engines disagree under a ceiling: {a:?}, {b:?}"
                );
            }
        }
        (full, full_out, capped, capped_out)
    }

    #[test]
    fn level_ceiling_matches_the_full_converts_coarse_levels() {
        let dir = tempfile::tempdir().unwrap();
        let base = ConvertOptions {
            mode: Mode::Duplicating,
            levels: LevelPlan::ZoomRange {
                min_zoom: 1,
                max_zoom: 10,
            },
            // The cascade's most order-sensitive path: a polygon that goes
            // sub-tolerance collapses to the centroid of the geometry AS
            // SIMPLIFIED at that level, and every coarser step passes the
            // point through. Fold from canonical geometry instead and the
            // centroid moves.
            simplify: SimplifyOptions {
                collapse: CollapseMode::Point,
                ..Default::default()
            },
            ..Default::default()
        };
        assert_level_ceiling_parity(dir.path(), &cascade_sensitive_geometries(), &base, 5);
    }

    /// #541 review (S3d): a zoom-band `Point` representation whose band lies
    /// FINER than the ceiling, so the unmaterialized prefix contains the
    /// cascade's revive-from-canonical branch: a small polygon drops at the
    /// finest geometry steps and is revived — from CANONICAL geometry — at
    /// the band's first `Point` step, all inside the prefix the pipelined
    /// engine folds before its first buffered level. Serial, Pipelined and
    /// the full run must agree on every coarse level.
    #[test]
    fn level_ceiling_matches_with_a_point_band_past_the_ceiling() {
        let dir = tempfile::tempdir().unwrap();
        const CEILING: u8 = 5;
        let base = ConvertOptions {
            mode: Mode::Duplicating,
            levels: LevelPlan::ZoomRange {
                min_zoom: 1,
                max_zoom: 10,
            },
            // Drop (the default), not Point: a sub-tolerance polygon must
            // really DROP at the fine geometry steps for the band to revive
            // it.
            // Point bands must run contiguously from the plan's coarsest
            // level; this one ends at z8, three steps finer than the ceiling.
            representation: vec![RepresentationBand {
                min_zoom: 1,
                max_zoom: 8,
                repr: Representation::Point,
            }],
            ..Default::default()
        };
        // Plus isolated ~20 m squares, each alone in its coarse cell: members
        // at every level, but far below the z9 geometry tolerance — the
        // "20 m building" the revival rule exists for.
        let mut geoms = cascade_sensitive_geometries();
        for k in 0..8 {
            let (x, y) = (100.0 + k as f64 * 3.0, 40.0 - k as f64 * 2.0);
            let d = 0.0002;
            geoms.push(Geometry::Polygon(Polygon::new(
                LineString::from(vec![(x, y), (x + d, y), (x + d, y + d), (x, y + d), (x, y)]),
                vec![],
            )));
        }
        let (full, full_out, capped, capped_out) =
            assert_level_ceiling_parity(dir.path(), &geoms, &base, CEILING);

        // Prove the revival branch actually ran inside the prefix: some
        // feature is missing from the full run's finest non-canonical level
        // (dropped by the fold there — it is a member, since duplicating
        // membership is a fine suffix of any level it reaches) yet present
        // at a capped coarse level.
        let ids_at = |path: &Path, level: usize| -> std::collections::BTreeSet<i64> {
            read_level_rows(&Levels::open(path).unwrap(), level)
                .into_iter()
                .map(|r| r.0)
                .collect()
        };
        let finest_simplified = full
            .levels
            .iter()
            .position(|l| l.zoom == Some(9))
            .expect("the full run holds z9");
        let dropped_fine = ids_at(&full_out, finest_simplified);
        let revived: Vec<i64> = (0..capped.levels.len())
            .flat_map(|l| ids_at(&capped_out, l))
            .filter(|id| !dropped_fine.contains(id))
            .collect();
        assert!(
            !revived.is_empty(),
            "the fixture must drop a feature at z9 and revive it at the z8 point step, \
             or the revive-from-canonical branch never ran inside the prefix"
        );
    }

    /// #541 review (S1): whether `coalesced_count` is published must not
    /// depend on which levels a file holds.
    ///
    /// A chain of connected short segments only merges at levels fine enough
    /// to keep them; with a long isolated line holding the coarse levels
    /// open, the capped file's own `coalesced_count` never leaves 1 while the
    /// full file's does. The export used to read that row-group statistic and
    /// so withheld the column from the capped coarse tiles only — the capped
    /// and monolithic coarse archives differed. It now reads the converter's
    /// `coalescing.merged` record, which covers every planned level.
    #[test]
    fn level_ceiling_keeps_coalesced_count_publication_in_step() {
        use crate::overview::export::{export_pmtiles, ExportOptions};

        const CEILING: u8 = 6;
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("lines.parquet");
        // 30 connected ~111 m segments (0.001°), and one long line far away.
        let mut geoms: Vec<Geometry<f64>> = (0..30)
            .map(|k| {
                let x = 10.0 + k as f64 * 0.001;
                Geometry::LineString(LineString::from(vec![(x, 5.0), (x + 0.001, 5.0)]))
            })
            .collect();
        geoms.push(Geometry::LineString(LineString::from(vec![
            (-40.0, -10.0),
            (-20.0, -5.0),
            (0.0, -12.0),
        ])));
        write_input(&input, &geoms, false, None);
        let base = ConvertOptions {
            mode: Mode::Duplicating,
            levels: LevelPlan::ZoomRange {
                min_zoom: 1,
                max_zoom: 12,
            },
            ..Default::default()
        };
        assert!(base.coalesce_lines, "coalescing is on by default");

        let full_out = dir.path().join("full.parquet");
        convert_to_overviews(&input, &full_out, &base).unwrap();
        let capped_out = dir.path().join("capped.parquet");
        convert_to_overviews(
            &input,
            &capped_out,
            &ConvertOptions {
                zoom_ceiling: Some(CEILING),
                ..base.clone()
            },
        )
        .unwrap();

        // The premise: the two files' own counts disagree.
        let full_rdr = Levels::open(&full_out).unwrap();
        let capped_rdr = Levels::open(&capped_out).unwrap();
        let max = |r: &Levels| {
            (0..r.num_levels())
                .flat_map(|k| read_coalesced_counts(r, k))
                .max()
        };
        assert!(
            max(&full_rdr) > Some(1),
            "the full run must merge the chain somewhere"
        );
        assert_eq!(
            max(&capped_rdr),
            Some(1),
            "the chain must merge only finer than the ceiling, or this test proves nothing"
        );
        // ...while the conversion-level record agrees.
        let merged = |r: &Levels| {
            r.meta()
                .generalization
                .as_ref()
                .and_then(|g| g.coalescing.as_ref())
                .and_then(|c| c.merged)
        };
        assert_eq!(merged(&full_rdr), Some(true));
        assert_eq!(merged(&capped_rdr), Some(true));

        let export = |src: &Path, name: &str| -> Vec<u8> {
            let out = dir.path().join(name);
            export_pmtiles(
                src,
                &out,
                &ExportOptions {
                    zoom_ceiling: Some(CEILING),
                    ..Default::default()
                },
            )
            .unwrap();
            std::fs::read(out).unwrap()
        };
        assert_eq!(
            export(&full_out, "full.pmtiles"),
            export(&capped_out, "capped.pmtiles"),
            "the capped and full coarse archives must be byte-identical"
        );
    }

    /// #541 review (S2-1): a partial overview refuses to be exported as more
    /// than it is.
    #[test]
    fn a_partial_overview_refuses_zooms_past_its_ceiling() {
        use crate::overview::export::{export_pmtiles, ExportError, ExportOptions};

        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("in.parquet");
        write_input(&input, &cascade_sensitive_geometries(), false, None);
        let capped = dir.path().join("capped.parquet");
        convert_to_overviews(
            &input,
            &capped,
            &ConvertOptions {
                levels: LevelPlan::ZoomRange {
                    min_zoom: 1,
                    max_zoom: 10,
                },
                zoom_ceiling: Some(5),
                ..Default::default()
            },
        )
        .unwrap();
        let out = dir.path().join("out.pmtiles");
        let export = |ceiling: Option<u8>| {
            export_pmtiles(
                &capped,
                &out,
                &ExportOptions {
                    zoom_ceiling: ceiling,
                    ..Default::default()
                },
            )
        };
        for bad in [None, Some(6), Some(12)] {
            let err = export(bad).unwrap_err();
            assert!(
                matches!(
                    err,
                    ExportError::PartialOverview {
                        recorded: 5,
                        requested,
                    } if requested == bad
                ),
                "ceiling {bad:?}: unexpected {err:?}"
            );
            assert!(err.to_string().contains("partial"), "{err}");
        }
        // What the coarse job does, and anything coarser, still works.
        export(Some(5)).unwrap();
        export(Some(3)).unwrap();
    }

    /// #541 review (S2-2): a ceiling coarser than every level the data
    /// reaches is the coarse job's legal "nothing here", not a `NoData` — and
    /// the saved plan is already on disk when it is returned.
    #[test]
    fn a_ceiling_below_every_planned_level_is_a_distinct_outcome() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("in.parquet");
        // Tiny polygons: auto-clamped (#211) out of every coarse level.
        let geoms: Vec<Geometry<f64>> = (0..20)
            .map(|k| {
                let (x, y) = (k as f64 * 0.01, 0.0);
                Geometry::Polygon(Polygon::new(
                    LineString::from(vec![
                        (x, y),
                        (x + 0.0001, y),
                        (x + 0.0001, y + 0.0001),
                        (x, y + 0.0001),
                        (x, y),
                    ]),
                    vec![],
                ))
            })
            .collect();
        write_input(&input, &geoms, false, None);
        let base = ConvertOptions {
            levels: LevelPlan::ZoomRange {
                min_zoom: 0,
                max_zoom: 14,
            },
            ..Default::default()
        };
        let full = convert_to_overviews(&input, dir.path().join("full.parquet"), &base).unwrap();
        let coarsest = full.levels[0].zoom.unwrap();
        assert!(coarsest > 2, "fixture must clamp away z0..z2: {coarsest}");

        let plan = dir.path().join("coarse.plan");
        let err = convert_to_overviews(
            &input,
            dir.path().join("capped.parquet"),
            &ConvertOptions {
                zoom_ceiling: Some(2),
                save_plan: Some(plan.clone()),
                ..base
            },
        )
        .unwrap_err();
        assert!(
            matches!(err, ConvertError::NothingAtOrBelowCeiling { ceiling: 2 }),
            "unexpected: {err:?}"
        );
        assert!(
            plan.exists(),
            "the plan must be saved before the empty outcome"
        );
    }

    /// The ceiling is a pass-2 knob, and every way of asking for something it
    /// cannot express is refused before any input is opened.
    #[test]
    fn level_ceiling_validation() {
        let refused = |o: ConvertOptions| validate_options(&o).unwrap_err().to_string();
        let too_coarse = refused(ConvertOptions {
            levels: LevelPlan::ZoomRange {
                min_zoom: 4,
                max_zoom: 10,
            },
            zoom_ceiling: Some(3),
            ..Default::default()
        });
        assert!(
            too_coarse.contains("nothing would be built"),
            "unexpected: {too_coarse}"
        );

        let gsd_plan = refused(ConvertOptions {
            levels: LevelPlan::Gsds(vec![1000.0, 500.0]),
            zoom_ceiling: Some(3),
            ..Default::default()
        });
        assert!(
            gsd_plan.contains("zoom-range level plan"),
            "unexpected: {gsd_plan}"
        );

        // #541 review: a data shard owns the zooms PAST the pivot, so a
        // ceiling on top of one keeps nothing.
        let with_shard = refused(ConvertOptions {
            zoom_ceiling: Some(3),
            shard: Some(crate::shard::TileRange::parse("1..2").unwrap()),
            ..Default::default()
        });
        assert!(
            with_shard.contains("data shard range"),
            "unexpected: {with_shard}"
        );

        // Partitioning keeps each feature at its coarsest level only, so a
        // cap would drop features, not levels.
        let partitioning = refused(ConvertOptions {
            mode: Mode::Partitioning,
            zoom_ceiling: Some(3),
            ..Default::default()
        });
        assert!(
            partitioning.contains("duplicating mode"),
            "unexpected: {partitioning}"
        );
    }

    // ---- --plan-only (#560) -------------------------------------------------

    /// A plan-only run's ONLY side effect is the plan. No overview, no
    /// temp file, no checkpoint, nothing half-written — the handover build
    /// that motivated #560 runs this job and then throws the whole working
    /// directory away except this one artifact.
    #[test]
    fn plan_only_writes_nothing_but_the_plan() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("in.parquet");
        write_input(&input, &polygon_fixture(), false, None);

        let workdir = dir.path().join("work");
        std::fs::create_dir(&workdir).unwrap();
        let plan = workdir.join("convert.plan");
        let report = write_convert_plan(
            &input,
            &ConvertOptions {
                levels: LevelPlan::ZoomRange {
                    min_zoom: 0,
                    max_zoom: 8,
                },
                save_plan: Some(plan.clone()),
                ..Default::default()
            },
        )
        .unwrap();

        let left: Vec<String> = std::fs::read_dir(&workdir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            left,
            vec!["convert.plan".to_string()],
            "a plan-only run left more than the plan behind"
        );
        assert!(report.plan_bytes > 0);
        assert_eq!(report.path, plan);

        // The report is the sanity check an operator gets instead of an
        // archive: level counts, the input tallies, and how the ranking that
        // drove the whole assignment was resolved.
        assert!(!report.levels.is_empty());
        assert!(report
            .levels
            .windows(2)
            .all(|w| w[0].planned_level < w[1].planned_level));
        assert!(report.levels.iter().all(|l| l.feature_count > 0));
        assert_eq!(report.input_features, 12);
        assert_eq!(report.input_rows, 12);
        assert_eq!((report.points, report.lines, report.polygons), (0, 0, 12));
        assert_eq!(report.ranking.mode, "size-fallback");
        assert_eq!(report.entry_zoom, None);
        assert_eq!(report.row_groups_read, report.row_groups_total);
        // Pass 1 and the assignment ran; pass 2 did not, and the run is the
        // two of them plus the plan write.
        assert!(report.duration_secs >= report.pass1_secs);
    }

    /// Every way of asking for a plan-only run that cannot produce one is
    /// refused up front, with the flag named.
    #[test]
    fn plan_only_validation() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("in.parquet");
        write_input(&input, &polygon_fixture(), false, None);
        let plan = dir.path().join("p.plan");
        let refused = |o: ConvertOptions| write_convert_plan(&input, &o).unwrap_err().to_string();

        // The plan is the only output: no target, no run.
        let no_target = refused(ConvertOptions::default());
        assert!(no_target.contains("--save-plan"), "unexpected: {no_target}");

        // #541's ceiling bounds what pass 2 materializes, and pass 2 does not
        // run — ignoring it silently would hide a misunderstanding.
        let ceiling = refused(ConvertOptions {
            save_plan: Some(plan.clone()),
            zoom_ceiling: Some(4),
            ..Default::default()
        });
        assert!(
            ceiling.contains("no meaning for a plan-only run"),
            "unexpected: {ceiling}"
        );

        // Replaying a plan and writing one are opposite ends of a run.
        let replay = refused(ConvertOptions {
            save_plan: Some(plan.clone()),
            plan: Some(plan.clone()),
            ..Default::default()
        });
        assert!(
            replay.contains("mutually exclusive"),
            "unexpected: {replay}"
        );

        // A data shard reads a subset, so the plan it would write is useless
        // to the rest of the fleet — the same refusal `--save-plan` already
        // carries, reached through the plan-only entry point.
        let data_shard = refused(ConvertOptions {
            save_plan: Some(plan.clone()),
            shard: Some(crate::shard::TileRange::parse("1..2").unwrap()),
            ..Default::default()
        });
        assert!(
            data_shard.contains("--shard and --save-plan are mutually exclusive"),
            "unexpected: {data_shard}"
        );

        // Every refusal above is a config check, so none of them left a plan
        // behind.
        assert!(!plan.exists(), "a refused plan-only run wrote a plan");
    }

    /// An input with nothing to tile fails the plan-only run with `NoData`, as
    /// it fails a full run — and, the plan being the only output, does not
    /// leave a zero-level plan on disk for a fleet to be launched against.
    #[test]
    fn plan_only_no_data_leaves_no_plan() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("in.parquet");
        write_input(&input, &polygon_fixture(), false, None);
        let plan = dir.path().join("p.plan");

        let err = write_convert_plan(
            &input,
            &ConvertOptions {
                levels: LevelPlan::ZoomRange {
                    min_zoom: 0,
                    max_zoom: 6,
                },
                // Nowhere near the fixture: nothing survives the scan.
                bbox: Some([170.0, 75.0, 179.0, 84.0]),
                save_plan: Some(plan.clone()),
                ..Default::default()
            },
        )
        .unwrap_err();
        assert!(matches!(err, ConvertError::NoData), "got {err:?}");
        assert!(
            !plan.exists(),
            "a NoData plan-only run left its plan behind"
        );
    }

    // ---- zoom-band representation selector (#317 / #279) --------------------

    fn centered_square(cx: f64, cy: f64, half: f64) -> Geometry<f64> {
        Geometry::Polygon(Polygon::new(
            LineString::from(vec![
                (cx - half, cy - half),
                (cx + half, cy - half),
                (cx + half, cy + half),
                (cx - half, cy + half),
                (cx - half, cy - half),
            ]),
            vec![],
        ))
    }

    /// Polygon fixtures spanning sizes from "visible at every zoom" down to
    /// tiny, scattered so they don't all share thinning cells.
    #[cfg(test)]
    fn polygon_fixture() -> Vec<Geometry<f64>> {
        let mut geoms = Vec::new();
        for i in 0..12 {
            let cx = -150.0 + i as f64 * 25.0;
            let cy = -60.0 + (i % 5) as f64 * 27.0;
            // Halves from 20 degrees down to 0.002 degrees.
            let half = 20.0 / (3f64).powi(i % 9);
            geoms.push(centered_square(cx, cy, half));
        }
        geoms
    }

    fn band(min_zoom: u8, max_zoom: u8, repr: Representation) -> RepresentationBand {
        RepresentationBand {
            min_zoom,
            max_zoom,
            repr,
        }
    }

    /// THE #317 acceptance anchor: one convert yields an archive whose point-
    /// band levels contain ONLY points while the finer levels keep polygons —
    /// no two-archive merge.
    #[test]
    fn representation_point_band_points_coarse_polygons_fine() {
        let geoms = polygon_fixture();
        let tin = tempfile::NamedTempFile::new().unwrap();
        let tout = tempfile::NamedTempFile::new().unwrap();
        write_input(tin.path(), &geoms, false, None);

        let opts = ConvertOptions {
            mode: Mode::Duplicating,
            levels: LevelPlan::ZoomRange {
                min_zoom: 2,
                max_zoom: 8,
            },
            representation: vec![band(2, 5, Representation::Point)],
            ..Default::default()
        };
        let report = convert_to_overviews(tin.path(), tout.path(), &opts).unwrap();
        assert!(validate_file(tout.path()).unwrap().is_valid());

        let reader = Levels::open(tout.path()).unwrap();
        for (idx, lvl) in report.levels.iter().enumerate() {
            let rows = read_level_rows(&reader, idx);
            assert!(!rows.is_empty());
            let zoom = lvl.zoom.expect("zoom-range plan records zooms");
            if zoom <= 5 {
                for (id, _, _, g) in &rows {
                    assert!(
                        matches!(g, Geometry::Point(_)),
                        "level z{zoom} feature {id} must be a Point, got {g:?}"
                    );
                }
            } else {
                assert!(
                    rows.iter().any(|(_, _, _, g)| matches!(
                        g,
                        Geometry::Polygon(_) | Geometry::MultiPolygon(_)
                    )),
                    "level z{zoom} must keep polygons"
                );
            }
        }
        // Canonical is verbatim.
        let canonical = read_level_rows(&reader, report.levels.len() - 1);
        assert_eq!(canonical.len(), geoms.len());
        for (i, (_, _, _, g)) in canonical.iter().enumerate() {
            assert!(near(g, &mercator(&geoms[i])), "{g:?}");
        }

        // Point-band levels have full coverage: the visibility gate is
        // bypassed, so the coarsest level carries a dot per surviving
        // thinning cell — more features than the gate-limited polygon run.
        let plain = ConvertOptions {
            representation: Vec::new(),
            ..opts.clone()
        };
        let tout2 = tempfile::NamedTempFile::new().unwrap();
        let plain_report = convert_to_overviews(tin.path(), tout2.path(), &plain).unwrap();
        assert!(
            report.levels[0].feature_count >= plain_report.levels[0].feature_count,
            "point band must not lose coarse coverage vs the gated polygon run"
        );

        // Provenance recorded (§3.5).
        let gen = reader
            .meta()
            .generalization
            .as_ref()
            .expect("generalization block present");
        let bands = gen.representation.as_ref().expect("bands recorded");
        assert_eq!(bands.len(), 1);
        assert_eq!(bands[0].zooms, [2, 5]);
        assert_eq!(bands[0].repr, "point");
        // The default collapse (#745: squares) is recorded like an explicit
        // one; it applies outside the point band.
        assert_eq!(gen.collapse.as_deref(), Some("square"));
    }

    /// Streaming and in-memory pipelines produce identical per-level rows
    /// for a point-band conversion (the #218-style engine equivalence).
    #[test]
    fn representation_point_band_streaming_matches_in_memory() {
        let geoms = polygon_fixture();
        let tin = tempfile::NamedTempFile::new().unwrap();
        write_input(tin.path(), &geoms, false, None);

        let base = ConvertOptions {
            mode: Mode::Duplicating,
            levels: LevelPlan::ZoomRange {
                min_zoom: 2,
                max_zoom: 8,
            },
            representation: vec![band(2, 4, Representation::Point)],
            ..Default::default()
        };
        let t_stream = tempfile::NamedTempFile::new().unwrap();
        let t_mem = tempfile::NamedTempFile::new().unwrap();
        let r1 = convert_to_overviews(tin.path(), t_stream.path(), &base).unwrap();
        let r2 = super::super::source::with_eager_input(true, || {
            convert_to_overviews(tin.path(), t_mem.path(), &base).unwrap()
        });
        assert_eq!(r1.levels.len(), r2.levels.len());

        let rd1 = Levels::open(t_stream.path()).unwrap();
        let rd2 = Levels::open(t_mem.path()).unwrap();
        for lvl in 0..r1.levels.len() {
            assert_eq!(
                read_level_rows(&rd1, lvl),
                read_level_rows(&rd2, lvl),
                "level {lvl} rows must match across engines"
            );
        }
    }

    /// #279: a square band keeps the level type-uniform (`Polygon` only) —
    /// visible polygons simplified, below-tolerance ones dithered into
    /// placeholder squares instead of vanishing.
    #[test]
    fn representation_square_band_type_preserving() {
        // Many tiny polygons clustered plus a few large ones.
        let mut geoms = polygon_fixture();
        for i in 0..30 {
            let cx = 10.0 + (i % 6) as f64 * 0.02;
            let cy = 20.0 + (i / 6) as f64 * 0.02;
            let half = 0.004;
            let ext = LineString::from(vec![
                (cx - half, cy - half),
                (cx + half, cy - half),
                (cx + half, cy + half),
                (cx - half, cy + half),
                (cx - half, cy - half),
            ]);
            geoms.push(Geometry::Polygon(Polygon::new(ext, vec![])));
        }
        let tin = tempfile::NamedTempFile::new().unwrap();
        let tout = tempfile::NamedTempFile::new().unwrap();
        write_input(tin.path(), &geoms, false, None);

        let opts = ConvertOptions {
            mode: Mode::Duplicating,
            levels: LevelPlan::ZoomRange {
                min_zoom: 4,
                max_zoom: 10,
            },
            representation: vec![band(4, 7, Representation::Square)],
            ..Default::default()
        };
        let report = convert_to_overviews(tin.path(), tout.path(), &opts).unwrap();
        assert!(validate_file(tout.path()).unwrap().is_valid());

        let reader = Levels::open(tout.path()).unwrap();
        for (idx, lvl) in report.levels.iter().enumerate() {
            let zoom = lvl.zoom.unwrap();
            let rows = read_level_rows(&reader, idx);
            for (id, _, _, g) in &rows {
                assert!(
                    matches!(g, Geometry::Polygon(_) | Geometry::MultiPolygon(_)),
                    "square band is type-preserving; level z{zoom} feature {id} \
                     is {g:?}"
                );
            }
        }

        // At the band's levels, at least one emitted geometry is an exact
        // GSD-sized placeholder square (5-coordinate ring, side = level
        // tolerance).
        let z4_rows = read_level_rows(&reader, 0);
        let tol = report.levels[0].gsd;
        let squares = z4_rows
            .iter()
            .filter(|(_, _, _, g)| match g {
                Geometry::Polygon(p) => {
                    let r = geo::BoundingRect::bounding_rect(p).unwrap();
                    p.exterior().0.len() == 5
                        && (r.width() - tol).abs() < 1e-6
                        && (r.height() - tol).abs() < 1e-6
                }
                _ => false,
            })
            .count();
        assert!(
            squares > 0,
            "band level must contain dithered placeholder squares"
        );

        let gen = reader.meta().generalization.as_ref().unwrap();
        let bands = gen.representation.as_ref().unwrap();
        assert_eq!(bands[0].repr, "square");
    }

    /// #279 global disposition: `--collapse-square` emits placeholder
    /// squares wherever the drop default would have dropped, at every level,
    /// and records `"square"` provenance.
    #[test]
    fn collapse_square_global_disposition() {
        let geoms = polygon_fixture();
        let tin = tempfile::NamedTempFile::new().unwrap();
        let tout = tempfile::NamedTempFile::new().unwrap();
        write_input(tin.path(), &geoms, false, None);

        let opts = ConvertOptions {
            mode: Mode::Duplicating,
            levels: LevelPlan::ZoomRange {
                min_zoom: 2,
                max_zoom: 8,
            },
            simplify: SimplifyOptions {
                collapse: CollapseMode::Square,
                ..Default::default()
            },
            ..Default::default()
        };
        let report = convert_to_overviews(tin.path(), tout.path(), &opts).unwrap();
        assert!(validate_file(tout.path()).unwrap().is_valid());

        let reader = Levels::open(tout.path()).unwrap();
        // Type-preserving everywhere.
        for idx in 0..report.levels.len() {
            for (_, _, _, g) in read_level_rows(&reader, idx) {
                assert!(matches!(
                    g,
                    Geometry::Polygon(_) | Geometry::MultiPolygon(_)
                ));
            }
        }
        let gen = reader.meta().generalization.as_ref().unwrap();
        assert_eq!(gen.collapse.as_deref(), Some("square"));
        assert!(gen.representation.is_none());
    }

    #[test]
    fn representation_validation_rejects_bad_bands() {
        let mk = |mode: Mode, levels: LevelPlan, bands: Vec<RepresentationBand>| ConvertOptions {
            mode,
            levels,
            representation: bands,
            ..Default::default()
        };
        let zr = |lo: u8, hi: u8| LevelPlan::ZoomRange {
            min_zoom: lo,
            max_zoom: hi,
        };

        // Partitioning rejected.
        let err = validate_options(&mk(
            Mode::Partitioning,
            zr(0, 6),
            vec![band(0, 3, Representation::Point)],
        ))
        .unwrap_err();
        assert!(matches!(err, ConvertError::InvalidConfig(_)), "{err}");

        // Explicit-GSD plan rejected.
        let err = validate_options(&mk(
            Mode::Duplicating,
            LevelPlan::Gsds(vec![1000.0, 100.0]),
            vec![band(0, 3, Representation::Point)],
        ))
        .unwrap_err();
        assert!(matches!(err, ConvertError::InvalidConfig(_)), "{err}");

        // Band covering the canonical zoom rejected.
        let err = validate_options(&mk(
            Mode::Duplicating,
            zr(0, 6),
            vec![band(0, 6, Representation::Point)],
        ))
        .unwrap_err();
        assert!(matches!(err, ConvertError::InvalidConfig(_)), "{err}");

        // Overlapping bands rejected.
        let err = validate_options(&mk(
            Mode::Duplicating,
            zr(0, 8),
            vec![
                band(0, 3, Representation::Point),
                band(3, 5, Representation::Square),
            ],
        ))
        .unwrap_err();
        assert!(matches!(err, ConvertError::InvalidConfig(_)), "{err}");

        // Non-prefix point band rejected (coarser geom levels would still
        // receive the cascaded point).
        let err = validate_options(&mk(
            Mode::Duplicating,
            zr(0, 8),
            vec![band(3, 5, Representation::Point)],
        ))
        .unwrap_err();
        assert!(matches!(err, ConvertError::InvalidConfig(_)), "{err}");

        // Mid-plan square band is fine (disposition only, type-preserving).
        validate_options(&mk(
            Mode::Duplicating,
            zr(0, 8),
            vec![band(3, 5, Representation::Square)],
        ))
        .expect("mid-plan square band is valid");

        // Point prefix + square continuation is fine.
        validate_options(&mk(
            Mode::Duplicating,
            zr(0, 8),
            vec![
                band(0, 3, Representation::Point),
                band(4, 6, Representation::Square),
            ],
        ))
        .expect("point prefix + square band is valid");
    }

    #[test]
    fn parse_representation_spec_grammar() {
        let bands = parse_representation_spec("0-7:point,8-14:geom").unwrap();
        assert_eq!(bands.len(), 2);
        assert_eq!(bands[0], band(0, 7, Representation::Point));
        assert_eq!(bands[1], band(8, 14, Representation::Geometry));

        let bands = parse_representation_spec(" 0-5 : square ").unwrap();
        assert_eq!(bands, vec![band(0, 5, Representation::Square)]);

        // Single-zoom entry and the "geometry" alias.
        let bands = parse_representation_spec("3:geometry").unwrap();
        assert_eq!(bands, vec![band(3, 3, Representation::Geometry)]);

        assert!(parse_representation_spec("").is_err());
        assert!(parse_representation_spec("0-7").is_err());
        assert!(parse_representation_spec("0-7:blob").is_err());
        assert!(parse_representation_spec("x-7:point").is_err());
    }

    /// #439: the `--entry-zoom` grammar lives in core so every binding
    /// shares the validation and the error messages.
    #[test]
    fn parse_entry_zoom_grammar() {
        use crate::overview::ladder::EntryZoomKind;

        let ok = |spec: &str| parse_entry_zoom(spec).unwrap_or_else(|e| panic!("{spec:?}: {e}"));

        let s = ok("density:5000=4,1000=6,200=8");
        assert_eq!(s.column, "density");
        match &s.kind {
            EntryZoomKind::Explicit(pairs) => {
                assert_eq!(pairs, &[(5000.0, 4), (1000.0, 6), (200.0, 8)]);
            }
            other => panic!("expected explicit rungs, got {other:?}"),
        }

        // Whitespace and a trailing comma are tolerated.
        let s = ok("density: 5000 = 4 , 200 = 8 ,");
        match &s.kind {
            EntryZoomKind::Explicit(pairs) => assert_eq!(pairs, &[(5000.0, 4), (200.0, 8)]),
            other => panic!("{other:?}"),
        }

        for bad in [
            "density",          // no ':'
            ":5000=4",          // empty column
            "density:",         // no pairs
            "density:5000",     // missing '='
            "density:x=4",      // value not a number
            "density:5000=z",   // zoom not a number
            "density:5000=-1",  // negative zoom
            "density:5000=999", // beyond u8
        ] {
            assert!(parse_entry_zoom(bad).is_err(), "{bad:?} must be rejected");
        }

        // #428's class-rank rule applies to rungs too: `f64::from_str`
        // accepts `nan`/`inf`, a NaN rung is unordered against every value,
        // and an `inf` rung snaps to the SMALLEST observed value — the
        // inverse of the ladder this flag documents.
        for bad in [
            "density:nan=4",
            "density:NaN=4",
            "density:inf=4",
            "density:-inf=4,100=8",
            "density:infinity=4",
        ] {
            let err = parse_entry_zoom(bad).unwrap_err().to_ascii_lowercase();
            assert!(
                err.contains("finite"),
                "{bad:?} must be rejected as non-finite, got: {err}"
            );
        }
        // #709 item 3: the message quotes the value as typed, not as parsed
        // (`"infinity"`, not `inf`), so the user can find it in their spec.
        let err = parse_entry_zoom("density:infinity=4").unwrap_err();
        assert!(err.contains("\"infinity\" is not a finite number"), "{err}");
        let err = parse_entry_zoom("density: NaN =4").unwrap_err();
        assert!(err.contains("\"NaN\" is not a finite number"), "{err}");
    }

    /// #428: `f64::from_str` accepts `nan`, `inf` and `-inf`, and either one
    /// breaks `--class-rank`'s contract. A NaN is not ordered, so the cell
    /// incumbent would silently keep every cell it contests; worse, the
    /// `unknown_rank` derivation uses `f64::min`, which IGNORES NaN — one
    /// `nan` entry leaves the fold at `+inf`, so unlisted values would
    /// outrank every named class, the inverse of the documented rule. The
    /// parser rejects them with an explanation rather than producing that.
    #[test]
    fn parse_class_rank_rejects_non_finite_ranks() {
        for spec in [
            "cls:motorway=nan,trunk=2",
            "cls:motorway=NaN",
            "cls:motorway=inf,trunk=2",
            "cls:motorway=-inf",
            "cls:motorway=infinity",
        ] {
            let err = parse_class_rank(spec).unwrap_err().to_ascii_lowercase();
            assert!(
                err.contains("finite"),
                "'{spec}' must be rejected as non-finite, got: {err}"
            );
        }

        // Control: ordinary ranks still parse, and the unknown rank is
        // min(ranks) - 1 — below every named class, above a null.
        let cr = parse_class_rank("cls:motorway=3,trunk=2,primary=1").unwrap();
        assert_eq!(cr.column, "cls");
        assert_eq!(cr.unknown_rank, 0.0);
        assert_eq!(cr.ranks.len(), 3);
    }

    #[test]
    fn class_ranking_new_derives_the_unknown_rank_below_every_class() {
        let cr =
            ClassRanking::new("cls", vec![("a".into(), 3.0), ("b".into(), -2.0)], None).unwrap();
        assert_eq!(cr.column, "cls");
        assert_eq!(cr.unknown_rank, -3.0);
        let cr = ClassRanking::new("cls", vec![("a".into(), 3.0)], Some(10.0)).unwrap();
        assert_eq!(cr.unknown_rank, 10.0);
    }

    #[test]
    fn class_ranking_new_rejects_empty_and_non_finite() {
        use crate::error::{Classify, ErrorKind};
        let err = ClassRanking::new("c", vec![], None).unwrap_err();
        assert_eq!(err, ClassRankingError::Empty);
        assert_eq!(err.kind(), ErrorKind::Usage);
        // The pre-typed (String) messages, byte for byte.
        assert_eq!(err.to_string(), "at least one class rank is required");
        for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let err = ClassRanking::new("c", vec![("a".into(), bad)], None).unwrap_err();
            assert!(
                matches!(err, ClassRankingError::NotFinite { class: Some(ref c), .. } if c == "a")
            );
            assert_eq!(
                err.to_string(),
                format!(
                    "rank {bad} for class \"a\" must be a finite number (NaN and infinity \
                     cannot be ordered against other classes)"
                )
            );
            let err = ClassRanking::new("c", vec![("a".into(), 1.0)], Some(bad)).unwrap_err();
            assert!(matches!(
                err,
                ClassRankingError::NotFinite { class: None, .. }
            ));
            assert_eq!(
                err.to_string(),
                format!(
                    "rank {bad} for unknown (unlisted) classes must be a finite number (NaN \
                     and infinity cannot be ordered against other classes)"
                )
            );
        }
    }

    /// The rest of the `--class-rank` grammar (#439): trimmed parts, and the
    /// malformed shapes each named in the error.
    #[test]
    fn parse_class_rank_grammar() {
        let cr = parse_class_rank(" cls : a = 2 , b = 1 ,").unwrap();
        assert_eq!(cr.column, "cls");
        assert_eq!(
            cr.ranks,
            vec![("a".to_string(), 2.0), ("b".to_string(), 1.0)]
        );
        assert_eq!(cr.unknown_rank, 0.0);

        assert!(parse_class_rank("cls").is_err(), "missing ':'");
        assert!(parse_class_rank(":a=1").is_err(), "empty column");
        assert!(parse_class_rank("cls:").is_err(), "no entries");
        assert!(parse_class_rank("cls:a").is_err(), "missing '='");
        assert!(parse_class_rank("cls:=1").is_err(), "empty value");
        assert!(parse_class_rank("cls:a=x").is_err(), "rank not a number");
    }

    /// The `--accumulate-attribute` grammar (#439): `COL:OP`, ops
    /// case-insensitive and trimmed.
    #[test]
    fn parse_accumulate_grammar() {
        use crate::overview::cluster::AccumulateOp;

        let s = parse_accumulate("population:sum").unwrap();
        assert_eq!(s.column, "population");
        assert_eq!(s.op, AccumulateOp::Sum);

        // Case-insensitive op, trimmed parts.
        let s = parse_accumulate(" confidence : MEAN ").unwrap();
        assert_eq!(s.column, "confidence");
        assert_eq!(s.op, AccumulateOp::Mean);

        let s = parse_accumulate("x:min").unwrap();
        assert_eq!(s.op, AccumulateOp::Min);
        let s = parse_accumulate("x:max").unwrap();
        assert_eq!(s.op, AccumulateOp::Max);

        assert!(parse_accumulate("population").is_err(), "missing op");
        assert!(parse_accumulate(":sum").is_err(), "empty column");
        assert!(parse_accumulate("pop:median").is_err(), "unknown op");
        assert!(parse_accumulate("pop:").is_err(), "empty op");
    }

    #[test]
    fn partitioning_total_equals_input() {
        let geoms = synthetic_geometries();
        let tin = tempfile::NamedTempFile::new().unwrap();
        let tout = tempfile::NamedTempFile::new().unwrap();
        write_input(tin.path(), &geoms, false, None);

        let opts = ConvertOptions {
            mode: Mode::Partitioning,
            levels: LevelPlan::ZoomRange {
                min_zoom: 2,
                max_zoom: 8,
            },
            ..Default::default()
        };
        let report = convert_to_overviews(tin.path(), tout.path(), &opts).unwrap();

        let vr = validate_file(tout.path()).unwrap();
        assert!(
            vr.is_valid(),
            "failures: {:?}",
            vr.failures().collect::<Vec<_>>()
        );

        let reader = OverviewReader::open(tout.path()).unwrap();
        assert_eq!(reader.mode(), Mode::Partitioning);

        // Total rows across all levels == input (each feature exactly once).
        assert_eq!(report.total_rows, geoms.len());

        // Union of all levels reproduces the input id set.
        let mut all_ids = Vec::new();
        for level in 0..reader.num_levels() {
            for (id, _, _, _) in read_level_rows(&reader, level) {
                all_ids.push(id);
            }
        }
        all_ids.sort();
        assert_eq!(all_ids, (0..geoms.len() as i64).collect::<Vec<_>>());

        // Partitioning: geometry verbatim at every level.
        for level in 0..reader.num_levels() {
            for (id, _, _, geom) in read_level_rows(&reader, level) {
                assert_eq!(
                    geom,
                    mercator(&geoms[id as usize]),
                    "partitioning geometry verbatim"
                );
            }
        }
    }

    #[test]
    fn explicit_gsd_list_works() {
        let geoms = synthetic_geometries();
        let tin = tempfile::NamedTempFile::new().unwrap();
        let tout = tempfile::NamedTempFile::new().unwrap();
        write_input(tin.path(), &geoms, false, None);

        let opts = ConvertOptions {
            mode: Mode::Duplicating,
            levels: LevelPlan::Gsds(vec![gsd(3), gsd(6), gsd(9)]),
            ..Default::default()
        };
        let report = convert_to_overviews(tin.path(), tout.path(), &opts).unwrap();
        assert!(validate_file(tout.path()).unwrap().is_valid());
        // gsds recorded strictly decreasing.
        for w in report.levels.windows(2) {
            assert!(w[0].gsd > w[1].gsd);
        }
        assert_eq!(report.levels.last().unwrap().feature_count, geoms.len());
    }

    #[test]
    fn default_gsd_base_footer_gsds_match_const() {
        // Regression: a default-flag (gsd_base == GSD_TILE_BASE) conversion must
        // produce footer GSDs byte-identical to the constant-base `gsd(z)` —
        // i.e. this knob is inert at its default, so default output is unchanged.
        use crate::overview::level::gsd;
        let geoms = synthetic_geometries();
        let tin = tempfile::NamedTempFile::new().unwrap();
        let tout = tempfile::NamedTempFile::new().unwrap();
        write_input(tin.path(), &geoms, false, None);

        let opts = ConvertOptions {
            mode: Mode::Duplicating,
            levels: LevelPlan::ZoomRange {
                min_zoom: 2,
                max_zoom: 8,
            },
            ..Default::default()
        };
        assert_eq!(
            opts.gsd_base, GSD_TILE_BASE,
            "default must be the const base"
        );
        convert_to_overviews(tin.path(), tout.path(), &opts).unwrap();

        let reader = Levels::open(tout.path()).unwrap();
        // Footer GSDs equal the const-base gsd(z) for each level's zoom, exactly.
        for level in &reader.meta().levels {
            let z = level.zoom.expect("zoom-range plan records zooms");
            assert_eq!(level.gsd, gsd(z), "footer gsd must match const gsd(z={z})");
        }
        // Default base is NOT echoed into provenance (implied by the GSDs).
        assert_eq!(
            reader.meta().generalization.as_ref().unwrap().gsd_base,
            None,
            "default gsd_base must be absent from provenance"
        );
    }

    #[test]
    fn nondefault_gsd_base_scales_footer_gsds() {
        // Footer GSDs scale with `--gsd-base`: doubling the base halves every
        // level GSD, and the non-default base is recorded in provenance.
        use crate::overview::level::{gsd_with_base, GSD_TILE_BASE};
        let geoms = synthetic_geometries();
        let tin = tempfile::NamedTempFile::new().unwrap();
        let tout = tempfile::NamedTempFile::new().unwrap();
        write_input(tin.path(), &geoms, false, None);

        let base = GSD_TILE_BASE * 2.0;
        let opts = ConvertOptions {
            mode: Mode::Duplicating,
            levels: LevelPlan::ZoomRange {
                min_zoom: 2,
                max_zoom: 8,
            },
            gsd_base: base,
            ..Default::default()
        };
        convert_to_overviews(tin.path(), tout.path(), &opts).unwrap();

        let reader = Levels::open(tout.path()).unwrap();
        assert!(validate_file(tout.path()).unwrap().is_valid());
        for level in &reader.meta().levels {
            let z = level.zoom.unwrap();
            assert_eq!(
                level.gsd,
                gsd_with_base(z, base),
                "scaled footer gsd (z={z})"
            );
        }
        // Non-default base recorded in provenance.
        assert_eq!(
            reader.meta().generalization.as_ref().unwrap().gsd_base,
            Some(base),
            "non-default gsd_base must be recorded"
        );
    }

    #[test]
    fn rejects_unsupported_crs() {
        let geoms = synthetic_geometries();
        let tin = tempfile::NamedTempFile::new().unwrap();
        let tout = tempfile::NamedTempFile::new().unwrap();

        // ESRI:54009 (Mollweide): neither 4326 nor 3857, and no EPSG code
        // to reproject it from (#670).
        let projjson = serde_json::json!({
            "type": "ProjectedCRS",
            "name": "World_Mollweide",
            "id": { "authority": "ESRI", "code": 54009 }
        });
        let md = geoarrow::datatypes::Metadata::new(
            geoarrow::datatypes::Crs::from_projjson(projjson),
            None,
        );
        write_input(tin.path(), &geoms, false, Some(md));

        // #452: both pipelines, and auto-zoom's own read, name the file.
        for eager in [false, true] {
            let err = super::super::source::with_eager_input(eager, || {
                convert_to_overviews(tin.path(), tout.path(), &ConvertOptions::default())
            })
            .unwrap_err();
            assert!(
                matches!(err, ConvertError::UnsupportedCrs { .. }),
                "expected UnsupportedCrs, got {err:?}"
            );
            let msg = err.to_string();
            assert!(msg.contains(&tin.path().display().to_string()), "{msg}");
        }
        let source = ConvertSource::resolve_path(tin.path()).unwrap();
        let msg = super::super::auto_zoom::estimate_with(
            &source,
            0,
            16,
            None,
            None,
            None,
            MemoryProfile::default(),
        )
        .unwrap_err()
        .to_string();
        assert!(msg.contains(&tin.path().display().to_string()), "{msg}");
    }

    /// Build the "geo" key-value metadata for a single WKB geometry column
    /// with the given `crs` value (a PROJJSON object or a string).
    fn kv_geo_with_crs(crs: serde_json::Value) -> Vec<tylertoo_io::KeyValue> {
        let geo = serde_json::json!({
            "version": "1.1.0",
            "primary_column": "geometry",
            "columns": { "geometry": { "encoding": "WKB", "crs": crs } }
        });
        vec![tylertoo_io::KeyValue::new(
            "geo".to_string(),
            geo.to_string(),
        )]
    }

    /// #518 (2)/(3): a GeoPandas-shaped EPSG:3857 file declares PROJJSON whose
    /// name is "WGS 84 / Pseudo-Mercator". The session CRS must come out
    /// EPSG:3857 — detecting 4326 there is what turned a metre file into a
    /// silently EMPTY archive (the bbox stayed in degrees, so every row group
    /// was pruned and the #429 out-of-range warning never fired because
    /// nothing was read).
    #[test]
    fn detect_crs_reads_pseudo_mercator_projjson_as_3857() {
        let projjson = serde_json::json!({
            "type": "ProjectedCRS",
            "name": "WGS 84 / Pseudo-Mercator",
            "base_crs": { "name": "WGS 84", "id": { "authority": "EPSG", "code": 4326 } },
            "id": { "authority": "EPSG", "code": 3857 }
        });
        let kv = kv_geo_with_crs(projjson);
        assert_eq!(
            detect_crs_from_kv(
                Some(&kv),
                "t.parquet",
                &crate::diagnostics::Diagnostics::default()
            )
            .unwrap(),
            Crs::Epsg3857
        );

        // String forms resolve the same way.
        for id in ["EPSG:3857", "EPSG:900913"] {
            let kv = kv_geo_with_crs(serde_json::Value::String(id.to_string()));
            assert_eq!(
                detect_crs_from_kv(
                    Some(&kv),
                    "t.parquet",
                    &crate::diagnostics::Diagnostics::default()
                )
                .unwrap(),
                Crs::Epsg3857,
                "{id}"
            );
        }
        // And a real 4326 file is untouched.
        let kv = kv_geo_with_crs(serde_json::json!({
            "type": "GeographicCRS",
            "name": "WGS 84",
            "id": { "authority": "EPSG", "code": 4326 }
        }));
        assert_eq!(
            detect_crs_from_kv(
                Some(&kv),
                "t.parquet",
                &crate::diagnostics::Diagnostics::default()
            )
            .unwrap(),
            Crs::Epsg4326
        );

        // A UTM zone — whose name also starts "WGS 84 /" — is reprojected to
        // lon/lat by the reader (#670), not read as degrees; a CRS with no
        // EPSG code is rejected.
        let kv = kv_geo_with_crs(serde_json::json!({
            "type": "ProjectedCRS",
            "name": "WGS 84 / UTM zone 33N",
            "id": { "authority": "EPSG", "code": 32633 }
        }));
        assert_eq!(
            detect_crs_from_kv(
                Some(&kv),
                "t.parquet",
                &crate::diagnostics::Diagnostics::default()
            )
            .unwrap(),
            Crs::Epsg4326
        );
        let kv = kv_geo_with_crs(serde_json::json!({
            "type": "ProjectedCRS",
            "name": "World_Mollweide",
            "id": { "authority": "ESRI", "code": 54009 }
        }));
        assert!(matches!(
            detect_crs_from_kv(
                Some(&kv),
                "t.parquet",
                &crate::diagnostics::Diagnostics::default()
            ),
            Err(ConvertError::UnsupportedCrs { .. })
        ));
    }

    /// End-to-end #518 probe: a `--bbox` extract of an EPSG:3857 file whose
    /// PROJJSON is named "WGS 84 / Pseudo-Mercator" must convert its features,
    /// not produce a successful empty archive. The bbox is given in degrees
    /// (always) and must be converted to metres before it meets the file's
    /// metre row-group statistics.
    #[test]
    fn bbox_extract_of_a_pseudo_mercator_file_is_not_silently_empty() {
        // Four row groups, one point each, around lon 40..41.5 / lat 5..5.75.
        let lonlat = [(40.0, 5.0), (40.5, 5.25), (41.0, 5.5), (41.5, 5.75)];
        let metres: Vec<(f64, f64)> = lonlat
            .iter()
            .map(|&(lon, lat)| crate::world::lnglat_to_metres(lon, lat))
            .collect();
        let projjson = serde_json::json!({
            "type": "ProjectedCRS",
            "name": "WGS 84 / Pseudo-Mercator",
            "id": { "authority": "EPSG", "code": 3857 }
        });
        let md = geoarrow::datatypes::Metadata::new(
            geoarrow::datatypes::Crs::from_projjson(projjson),
            None,
        );
        let tin = tempfile::NamedTempFile::new().unwrap();
        write_multi_rg_input_with_crs(tin.path(), &metres, true, Some(md));

        // Sanity: the file really does declare 3857.
        let meta =
            tylertoo_io::read_parquet_metadata(&std::fs::File::open(tin.path()).unwrap()).unwrap();
        let kv = meta.file_metadata().key_value_metadata().cloned();
        assert_eq!(
            detect_crs_from_kv(
                kv.as_ref(),
                "t.parquet",
                &crate::diagnostics::Diagnostics::default()
            )
            .unwrap(),
            Crs::Epsg3857
        );

        let tout = tempfile::NamedTempFile::new().unwrap();
        let opts = ConvertOptions {
            mode: Mode::Duplicating,
            levels: LevelPlan::ZoomRange {
                min_zoom: 6,
                max_zoom: 6,
            },
            // Degrees around the first two points.
            bbox: Some([39.9, 4.9, 40.6, 5.3]),
            ..Default::default()
        };
        let report = convert_to_overviews(tin.path(), tout.path(), &opts)
            .expect("a 3857 bbox extract must not fail/NoData");
        let overview = Levels::open(tout.path()).unwrap();
        let ids = read_all_ids(&overview);
        assert_eq!(
            ids,
            vec![0, 1],
            "the bbox must be converted to metres before meeting metre statistics \
             (report: {}/{} row groups read)",
            report.row_groups_read,
            report.row_groups_total
        );
    }

    /// [`crate::resolved_schema::ResolvedSchema::geometry_index`] and
    /// [`crate::resolved_schema::ResolvedSchema::geometry_name`] must name the SAME
    /// column, or pruning drops what the reader would have kept (#518).
    #[test]
    fn find_geometry_column_honors_the_primary_column() {
        let geo = r#"{"version":"1.1.0","primary_column":"centroid","columns":{"centroid":{"encoding":"WKB"}}}"#;
        let fields = vec![
            Field::new("centroid", DataType::Binary, true),
            Field::new("geom_shape", DataType::Binary, true),
        ];
        let with_geo = Schema::new_with_metadata(
            fields.clone(),
            [("geo".to_string(), geo.to_string())].into_iter().collect(),
        );
        assert_eq!(
            crate::resolved_schema::ResolvedSchema::resolve(&with_geo)
                .ok()
                .and_then(|s| s.geometry_index()),
            Some(0),
            "primary_column is authoritative"
        );

        // No "geo" metadata: the name heuristic, unchanged.
        let bare = Schema::new(fields);
        assert_eq!(
            crate::resolved_schema::ResolvedSchema::resolve(&bare)
                .ok()
                .and_then(|s| s.geometry_index()),
            Some(1),
            "first `geom*` column"
        );

        // A primary_column naming a column that isn't there falls back.
        let stale = r#"{"version":"1.1.0","primary_column":"nope","columns":{}}"#;
        let with_stale = Schema::new_with_metadata(
            vec![
                Field::new("centroid", DataType::Binary, true),
                Field::new("geom_shape", DataType::Binary, true),
            ],
            [("geo".to_string(), stale.to_string())]
                .into_iter()
                .collect(),
        );
        assert_eq!(
            crate::resolved_schema::ResolvedSchema::resolve(&with_stale)
                .ok()
                .and_then(|s| s.geometry_index()),
            Some(1)
        );
    }

    /// #519: whatever shape the input declares its CRS in, the OUTPUT
    /// geometry field must end up with PROJJSON — `geoparquet`'s default CRS
    /// transform silently drops every other representation on write, and a
    /// dropped 3857 declaration is the silent-empty-archive bug itself.
    #[test]
    fn output_geometry_metadata_is_always_projjson_or_nothing() {
        fn schema_with_crs(crs: Option<serde_json::Value>) -> Schema {
            let geo = serde_json::json!({
                "version": "1.1.0",
                "primary_column": "geometry",
                "columns": { "geometry": {
                    "encoding": "WKB",
                    "crs": crs,
                }}
            });
            Schema::new_with_metadata(
                vec![
                    Field::new("id", DataType::Int64, false),
                    Field::new("geometry", DataType::Binary, true),
                ],
                [("geo".to_string(), geo.to_string())].into_iter().collect(),
            )
        }
        let projjson_of = |md: &geoarrow::datatypes::Metadata| -> Option<serde_json::Value> {
            match md.crs().crs_value() {
                Some(v @ serde_json::Value::Object(_)) => Some(v.clone()),
                _ => None,
            }
        };

        // A string CRS cannot survive the writer, so it is re-expressed as
        // canonical PROJJSON for the CRS the conversion ran in.
        let s = schema_with_crs(Some(serde_json::json!("EPSG:3857")));
        let md = geometry_field_metadata(&s, 1);
        let v = projjson_of(&md).expect("a 3857 overview must declare its CRS as PROJJSON");
        assert_eq!(
            crate::quality::classify_crs_projjson(&v),
            crate::quality::CrsKind::WebMercator
        );

        // An input PROJJSON is carried verbatim, not flattened.
        let rich = serde_json::json!({
            "type": "ProjectedCRS",
            "name": "WGS 84 / Pseudo-Mercator",
            "id": { "authority": "EPSG", "code": 3857 },
            "scope": "Web mapping and visualisation."
        });
        let s = schema_with_crs(Some(rich.clone()));
        assert_eq!(projjson_of(&geometry_field_metadata(&s, 1)), Some(rich));

        // null / absent, 3857 session ⇒ still declared.
        for declared in [Some(serde_json::Value::Null), None] {
            let s = schema_with_crs(declared);
            assert!(
                projjson_of(&geometry_field_metadata(&s, 1)).is_some(),
                "a 3857 conversion must never emit an undeclared overview"
            );
        }
        // A lon/lat input's own declaration does not describe the overview.
        let s = schema_with_crs(Some(serde_json::json!({
            "type": "GeographicCRS",
            "name": "WGS 84",
            "id": { "authority": "OGC", "code": "CRS84" }
        })));
        let v = projjson_of(&geometry_field_metadata(&s, 1)).unwrap();
        assert_eq!(
            crate::quality::classify_crs_projjson(&v),
            crate::quality::CrsKind::WebMercator
        );
    }

    /// #519: the "geo" key lookup must be case-INSENSITIVE, like both footer
    /// readers ([`crate::covering::get_geo_metadata`] and
    /// [`crate::quality::crs_info_from_kv_metadata`] both lowercase it). A
    /// file spelling it "GEO" would otherwise leave the reader on the name
    /// heuristic (`geom_shape`) while pruning followed `primary_column`
    /// (`centroid`) — exactly the reader/pruner disagreement #518 closed,
    /// left open on this side.
    #[test]
    fn find_geometry_column_reads_the_geo_key_case_insensitively() {
        let geo = r#"{"version":"1.1.0","primary_column":"centroid","columns":{"centroid":{"encoding":"WKB"}}}"#;
        for key in ["geo", "GEO", "Geo"] {
            let schema = Schema::new_with_metadata(
                vec![
                    Field::new("centroid", DataType::Binary, true),
                    Field::new("geom_shape", DataType::Binary, true),
                ],
                [(key.to_string(), geo.to_string())].into_iter().collect(),
            );
            assert_eq!(
                crate::resolved_schema::ResolvedSchema::resolve(&schema)
                    .ok()
                    .and_then(|s| s.geometry_index()),
                Some(0),
                "primary_column must be honored for a {key:?} key"
            );
        }
    }

    /// The alignment above only holds if the "geo" key-value metadata really
    /// does reach the Arrow schema the pipeline reads. Pin that.
    #[test]
    fn input_arrow_schema_carries_the_geo_metadata() {
        let coords = [(0.0, 0.0), (1.0, 1.0)];
        let tin = tempfile::NamedTempFile::new().unwrap();
        write_multi_rg_input(tin.path(), &coords, true);
        let file = std::fs::File::open(tin.path()).unwrap();
        let builder = tylertoo_io::open_parquet(file).unwrap();
        let schema = builder.schema();
        assert!(
            schema.metadata().contains_key("geo"),
            "arrow must surface the geo key-value metadata: {:?}",
            schema.metadata().keys().collect::<Vec<_>>()
        );
        assert_eq!(
            crate::resolved_schema::ResolvedSchema::resolve(schema)
                .ok()
                .and_then(|s| s.geometry_index()),
            Some(
                crate::covering::resolve_geometry_column_name(builder.metadata())
                    .and_then(|n| schema.fields().iter().position(|f| *f.name() == n))
                    .unwrap()
            ),
            "reader and pruning must resolve the same geometry column"
        );
    }

    #[test]
    fn renames_existing_level_column() {
        // #288: an input `level` property must be auto-renamed (not rejected)
        // so flagship data (Overture buildings' floor-number `level`) converts.
        // The reserved `level` output column stays authoritative; the source
        // column becomes `level_`.
        let geoms = synthetic_geometries();
        let tin = tempfile::NamedTempFile::new().unwrap();
        let tout = tempfile::NamedTempFile::new().unwrap();
        write_input(tin.path(), &geoms, true, None);

        let opts = ConvertOptions::default();
        convert_to_overviews(tin.path(), tout.path(), &opts)
            .expect("colliding `level` column must be auto-renamed, not rejected");

        // Output validates and carries exactly one authoritative `level` column
        // plus the renamed source column `level_`.
        let report = crate::overview::check::validate_file(tout.path()).unwrap();
        assert!(
            report.is_valid(),
            "failures: {:?}",
            report.failures().collect::<Vec<_>>()
        );
        let names = published_names(tout.path());
        assert_eq!(
            names
                .iter()
                .filter(|n| n.eq_ignore_ascii_case("level"))
                .count(),
            1,
            "exactly one authoritative `level` column, names={names:?}"
        );
        assert!(
            names.iter().any(|n| n == "level_"),
            "renamed source column `level_` present, names={names:?}"
        );
    }

    #[test]
    fn resolver_renames_and_loops_suffix() {
        // `level` collides; `level_` already exists → the suffix loop keeps
        // appending until free (`level__`). Order and other columns are kept.
        let schema = Arc::new(Schema::new(vec![
            Field::new("id", DataType::Int64, false),
            Field::new("level", DataType::Int32, false),
            Field::new("level_", DataType::Int32, false),
            Field::new("geometry", DataType::Binary, false),
        ]));
        let mut opts = ConvertOptions::default();
        let (out, renames) = resolve_reserved_column_collisions(
            &crate::resolved_schema::ResolvedSchema::resolve(&schema).unwrap(),
            &mut opts,
            &crate::diagnostics::Diagnostics::default(),
        );
        assert_eq!(renames, vec![("level".to_string(), "level__".to_string())]);
        let names: Vec<_> = out.fields().iter().map(|f| f.name().clone()).collect();
        assert_eq!(names, vec!["id", "level__", "level_", "geometry"]);
    }

    #[test]
    fn resolver_rewrites_option_column_references() {
        // A `--sort-key` that named the (case-insensitive) reserved column must
        // follow the rename, or ranking would fail with SortKeyColumnMissing.
        let schema = Arc::new(Schema::new(vec![
            Field::new("level", DataType::Int32, false),
            Field::new("geometry", DataType::Binary, false),
        ]));
        let mut opts = ConvertOptions {
            sort_key: Some("LEVEL".to_string()),
            ..Default::default()
        };
        let (_out, renames) = resolve_reserved_column_collisions(
            &crate::resolved_schema::ResolvedSchema::resolve(&schema).unwrap(),
            &mut opts,
            &crate::diagnostics::Diagnostics::default(),
        );
        assert_eq!(renames.len(), 1);
        assert_eq!(opts.sort_key.as_deref(), Some("level_"));
    }

    /// #364 + #288: the motivating ladder column is named `level`, which is
    /// also the reserved overview column — so a `--magnitude-ladder level`
    /// must follow the rename, or the conversion fails with "column not found"
    /// on the very case the feature exists for.
    #[test]
    fn entry_zoom_provenance_caps_the_rung_map_and_keys_matched_values() {
        // #446: the footer block describes the resolved ladder. Past 64 rungs
        // the map is omitted and `rung_count` alone remains; under the cap the
        // keys are the column values the rungs matched, so an `f32` column's
        // `0.3` reads back as its widened value, which a reader can match
        // exactly.
        use super::super::ladder::{EntryZoomKind, EntryZoomSpec};

        let specs: Vec<(f64, Option<u8>)> = (0..=6u8)
            .map(|z| (1.0 / f64::from(z + 1), Some(z)))
            .collect();
        let explicit = |pairs: Vec<(f64, u8)>| ConvertOptions {
            entry_zoom: Some(EntryZoomSpec {
                column: "v".to_string(),
                kind: EntryZoomKind::Explicit(pairs),
            }),
            ..Default::default()
        };

        let many: Vec<f64> = (0..70).map(f64::from).collect();
        let values: Vec<Option<f64>> = many.iter().copied().map(Some).collect();
        let options = explicit(many.iter().map(|&v| (v, 3)).collect());
        let p = resolve_entry_levels(
            &options,
            &values,
            &specs,
            &crate::diagnostics::Diagnostics::default(),
        )
        .unwrap()
        .unwrap()
        .provenance
        .expect("the ladder placed every row");
        assert_eq!(p.rung_count, 70);
        assert_eq!(
            p.rungs, None,
            "a 70-rung map is omitted, like ranking.ranks"
        );

        // Duplicate requests collapse before the cap is applied: 70 pairs
        // naming 2 values give a 2-rung map.
        let dupes = explicit((0..70).map(|i| (f64::from(i % 2), 3)).collect());
        let p = resolve_entry_levels(
            &dupes,
            &values,
            &specs,
            &crate::diagnostics::Diagnostics::default(),
        )
        .unwrap()
        .unwrap()
        .provenance
        .unwrap();
        assert_eq!(p.rung_count, 2);
        assert_eq!(p.rungs.map(|r| r.len()), Some(2));

        let widened = f64::from(0.3_f32);
        let p = resolve_entry_levels(
            &explicit(vec![(0.3, 2)]),
            &[Some(widened)],
            &specs,
            &crate::diagnostics::Diagnostics::default(),
        )
        .unwrap()
        .unwrap()
        .provenance
        .unwrap();
        assert_eq!(
            p.rungs,
            Some(std::collections::BTreeMap::from([(widened.to_string(), 2)])),
            "keyed by the matched value"
        );
        assert_eq!(widened.to_string(), "0.30000001192092896");
    }

    #[test]
    fn resolver_rewrites_the_entry_zoom_column() {
        use super::super::ladder::{EntryZoomKind, EntryZoomSpec};

        let schema = Arc::new(Schema::new(vec![
            Field::new("level", DataType::Float64, false),
            Field::new("geometry", DataType::Binary, false),
        ]));
        let mut opts = ConvertOptions {
            entry_zoom: Some(EntryZoomSpec {
                column: "level".to_string(),
                kind: EntryZoomKind::DenseRank { step: 1 },
            }),
            ..Default::default()
        };
        let (_out, renames) = resolve_reserved_column_collisions(
            &crate::resolved_schema::ResolvedSchema::resolve(&schema).unwrap(),
            &mut opts,
            &crate::diagnostics::Diagnostics::default(),
        );
        assert_eq!(renames.len(), 1);
        assert_eq!(
            opts.entry_zoom.as_ref().unwrap().column,
            "level_",
            "the ladder column must follow the reserved-column rename"
        );
    }

    #[test]
    fn resolver_noop_when_no_collision() {
        // No reserved-name collision preserves the schema and adds no renames.
        let schema = Arc::new(Schema::new(vec![
            Field::new("id", DataType::Int64, false),
            Field::new("geometry", DataType::Binary, false),
        ]));
        let mut opts = ConvertOptions::default();
        let (out, renames) = resolve_reserved_column_collisions(
            &crate::resolved_schema::ResolvedSchema::resolve(&schema).unwrap(),
            &mut opts,
            &crate::diagnostics::Diagnostics::default(),
        );
        assert!(renames.is_empty());
        assert_eq!(out, schema);
    }

    #[test]
    fn resolver_reserves_count_columns_only_when_enabled() {
        // `point_count` is a normal passthrough property unless clustering is
        // on; likewise `coalesced_count` needs coalescing.
        let schema = Arc::new(Schema::new(vec![
            Field::new("point_count", DataType::Int64, false),
            Field::new("geometry", DataType::Binary, false),
        ]));
        // Clustering off, coalescing off → no collision.
        let mut off = ConvertOptions {
            cluster: false,
            coalesce_lines: false,
            ..Default::default()
        };
        let (_out, renames) = resolve_reserved_column_collisions(
            &crate::resolved_schema::ResolvedSchema::resolve(&schema).unwrap(),
            &mut off,
            &crate::diagnostics::Diagnostics::default(),
        );
        assert!(
            renames.is_empty(),
            "point_count is a passthrough without --cluster"
        );
        // Clustering on → reserved, so renamed.
        let mut on = ConvertOptions {
            cluster: true,
            ..Default::default()
        };
        let (_out, renames) = resolve_reserved_column_collisions(
            &crate::resolved_schema::ResolvedSchema::resolve(&schema).unwrap(),
            &mut on,
            &crate::diagnostics::Diagnostics::default(),
        );
        assert_eq!(
            renames,
            vec![("point_count".to_string(), "point_count_".to_string())]
        );
    }

    /// Write a GeoParquet file with `id` (Int64) + `road_class` (Utf8) +
    /// geometry, for the class-ranking tests. Uses the default (WGS84) CRS.
    fn write_class_input(path: &Path, geoms: &[Geometry<f64>], classes: &[Option<&str>]) {
        let n = geoms.len();
        assert_eq!(n, classes.len());
        let id = Int64Array::from((0..n as i64).collect::<Vec<_>>());
        let class = StringArray::from(classes.to_vec());
        let geom_arr = build_geometry_array(geoms);
        let geom_field = geom_arr.data_type().to_field("geometry", true);

        let fields = vec![
            Arc::new(Field::new("id", DataType::Int64, false)),
            Arc::new(Field::new("road_class", DataType::Utf8, true)),
            Arc::new(geom_field),
        ];
        let columns: Vec<Arc<dyn Array>> =
            vec![Arc::new(id), Arc::new(class), geom_arr.to_array_ref()];
        let schema = Arc::new(Schema::new(fields));
        let batch = RecordBatch::try_new(schema.clone(), columns).unwrap();

        let gpq_options = GeoParquetWriterOptionsBuilder::default()
            .set_encoding(GeoParquetWriterEncoding::WKB)
            .set_generate_covering(true)
            .build();
        let encoder = GeoParquetRecordBatchEncoder::try_new(&schema, &gpq_options).unwrap();
        let target_schema = encoder.target_schema();
        let file = std::fs::File::create(path).unwrap();
        let mut writer = ArrowWriter::try_new(file, target_schema, None).unwrap();
        let mut encoder = encoder;
        let encoded = encoder.encode_record_batch(&batch).unwrap();
        writer.write(&encoded).unwrap();
        writer.append_key_value_metadata(encoder.into_keyvalue().unwrap());
        writer.close().unwrap();
    }

    /// Coarsest (min) level each `id` appears at, scanned across all levels.
    fn min_level_by_id(reader: &Levels) -> std::collections::HashMap<i64, usize> {
        use arrow_array::cast::AsArray;
        use arrow_array::types::Int64Type;
        let mut out: std::collections::HashMap<i64, usize> = std::collections::HashMap::new();
        for level in 0..reader.num_levels() {
            let rdr = reader.read_level(level, None).unwrap();
            for batch in rdr {
                let batch = batch.unwrap();
                let ids = batch
                    .column(batch.schema().index_of("id").unwrap())
                    .as_primitive::<Int64Type>()
                    .clone();
                for i in 0..batch.num_rows() {
                    let id = ids.value(i);
                    out.entry(id)
                        .and_modify(|l| *l = (*l).min(level))
                        .or_insert(level);
                }
            }
        }
        out
    }

    // --- Q1 class-ranking unit tests ----------------------------------------

    #[test]
    fn class_rank_maps_named_unknown_null() {
        // named → its rank; present-but-unlisted → unknown_rank; null → None.
        let col = StringArray::from(vec![
            Some("motorway"),
            Some("driveway"), // unlisted → unknown_rank
            None,             // null → None
        ]);
        let ranking = ClassRanking {
            column: "road_class".to_string(),
            ranks: vec![("motorway".to_string(), 5.0)],
            unknown_rank: 0.0,
        };
        let keys = extract_class_ranks(&col, &ranking).unwrap();
        assert_eq!(keys, vec![Some(5.0), Some(0.0), None]);
    }

    #[test]
    fn class_rank_rejects_non_string_column() {
        let col = Float64Array::from(vec![1.0, 2.0]);
        let ranking = ClassRanking {
            column: "road_class".to_string(),
            ranks: vec![("x".to_string(), 1.0)],
            unknown_rank: 0.0,
        };
        let err = extract_class_ranks(&col, &ranking).unwrap_err();
        assert!(matches!(err, ConvertError::ClassRankColumnNotString { .. }));
    }

    #[test]
    fn overture_road_ranking_spine_is_ordered() {
        let cr = overture_road_ranking("road_class".to_string());
        let rank = |v: &str| -> f64 {
            cr.ranks
                .iter()
                .find(|(k, _)| k == v)
                .map(|(_, r)| *r)
                .unwrap()
        };
        // Spine strictly descending.
        let spine = [
            "motorway",
            "trunk",
            "primary",
            "secondary",
            "tertiary",
            "residential",
            "unclassified",
            "service",
        ];
        for w in spine.windows(2) {
            assert!(rank(w[0]) > rank(w[1]), "{} !> {}", w[0], w[1]);
        }
        // Tail classes all rank below service, above unknown_rank.
        for tail in ["living_street", "footway", "path", "cycleway", "track"] {
            assert!(rank(tail) < rank("service"), "{tail} !< service");
            assert!(rank(tail) > cr.unknown_rank, "{tail} !> unknown");
        }
        // Rail / literal-unknown are not named → fall to unknown_rank.
        assert!(cr.ranks.iter().all(|(k, _)| k != "standard_gauge"));
    }

    // --- Q1 mutual-exclusion + auto-detection tests -------------------------

    #[test]
    fn sort_key_and_class_ranking_conflict() {
        let geoms = synthetic_geometries();
        let tin = tempfile::NamedTempFile::new().unwrap();
        let tout = tempfile::NamedTempFile::new().unwrap();
        write_input(tin.path(), &geoms, false, None);

        let opts = ConvertOptions {
            sort_key: Some("rank".to_string()),
            class_ranking: Some(ClassRanking {
                column: "road_class".to_string(),
                ranks: vec![("motorway".to_string(), 1.0)],
                unknown_rank: 0.0,
            }),
            ..Default::default()
        };
        let err = convert_to_overviews(tin.path(), tout.path(), &opts).unwrap_err();
        assert!(matches!(err, ConvertError::RankingConflict));
    }

    /// Lines with 5+ distinct Overture road classes, spread apart so each wins
    /// its own coarse cell — used to exercise auto-detection provenance.
    fn overture_line_geoms() -> (Vec<Geometry<f64>>, Vec<Option<&'static str>>) {
        let classes = [
            "motorway",
            "trunk",
            "primary",
            "residential",
            "footway",
            "service",
        ];
        let mut geoms = Vec::new();
        let mut cls = Vec::new();
        for (i, c) in classes.iter().enumerate() {
            let base = i as f64 * 2.0; // far apart → distinct cells
            let ls = LineString::from(vec![(base, 0.0), (base + 0.5, 0.3)]);
            geoms.push(Geometry::LineString(ls));
            cls.push(Some(*c));
        }
        (geoms, cls)
    }

    fn ranking_mode_of(path: &Path) -> String {
        let reader = Levels::open(path).unwrap();
        reader
            .meta()
            .generalization
            .as_ref()
            .unwrap()
            .ranking
            .as_ref()
            .unwrap()
            .mode
            .clone()
    }

    #[test]
    fn auto_detect_overture_roads_triggers() {
        let (geoms, classes) = overture_line_geoms();
        let tin = tempfile::NamedTempFile::new().unwrap();
        let tout = tempfile::NamedTempFile::new().unwrap();
        write_class_input(tin.path(), &geoms, &classes);

        let opts = ConvertOptions {
            levels: LevelPlan::ZoomRange {
                min_zoom: 4,
                max_zoom: 10,
            },
            ..Default::default()
        };
        convert_to_overviews(tin.path(), tout.path(), &opts).unwrap();
        assert_eq!(ranking_mode_of(tout.path()), "auto-overture-roads");
    }

    #[test]
    fn auto_detect_disabled_falls_back_to_size() {
        let (geoms, classes) = overture_line_geoms();
        let tin = tempfile::NamedTempFile::new().unwrap();
        let tout = tempfile::NamedTempFile::new().unwrap();
        write_class_input(tin.path(), &geoms, &classes);

        let opts = ConvertOptions {
            levels: LevelPlan::ZoomRange {
                min_zoom: 4,
                max_zoom: 10,
            },
            no_auto_rank: true,
            ..Default::default()
        };
        convert_to_overviews(tin.path(), tout.path(), &opts).unwrap();
        assert_eq!(ranking_mode_of(tout.path()), "size-fallback");
    }

    #[test]
    fn auto_detect_non_trigger_without_class_column() {
        // synthetic_geometries has no road_class column → size fallback.
        let geoms = synthetic_geometries();
        let tin = tempfile::NamedTempFile::new().unwrap();
        let tout = tempfile::NamedTempFile::new().unwrap();
        write_input(tin.path(), &geoms, false, None);

        let opts = ConvertOptions::default();
        convert_to_overviews(tin.path(), tout.path(), &opts).unwrap();
        assert_eq!(ranking_mode_of(tout.path()), "size-fallback");
    }

    #[test]
    fn class_rank_provenance_recorded() {
        let (geoms, classes) = overture_line_geoms();
        let tin = tempfile::NamedTempFile::new().unwrap();
        let tout = tempfile::NamedTempFile::new().unwrap();
        write_class_input(tin.path(), &geoms, &classes);

        let opts = ConvertOptions {
            levels: LevelPlan::ZoomRange {
                min_zoom: 4,
                max_zoom: 10,
            },
            class_ranking: Some(ClassRanking {
                column: "road_class".to_string(),
                ranks: vec![("motorway".to_string(), 5.0), ("footway".to_string(), 1.0)],
                unknown_rank: 0.0,
            }),
            ..Default::default()
        };
        convert_to_overviews(tin.path(), tout.path(), &opts).unwrap();
        let reader = Levels::open(tout.path()).unwrap();
        let r = reader
            .meta()
            .generalization
            .as_ref()
            .unwrap()
            .ranking
            .clone()
            .unwrap();
        assert_eq!(r.mode, "class-ranking");
        assert_eq!(r.column.as_deref(), Some("road_class"));
        let ranks = r.ranks.unwrap();
        assert_eq!(ranks.len(), 2);
        assert_eq!(ranks.get("motorway"), Some(&5.0));
        assert_eq!(ranks.get("footway"), Some(&1.0));
        assert_eq!(r.unknown_rank, Some(0.0));

        // §3.5 (v0.2.0): the footer JSON carries ranks as an object map, not
        // an array of pairs.
        let json = overviews_footer_json(tout.path());
        assert!(
            json.contains(r#""ranks":{"footway":1.0,"motorway":5.0}"#),
            "footer must serialize ranks as an object map, got {json}"
        );
    }

    // --- Q1 regression: high class beats larger low class in a shared cell ---

    #[test]
    fn high_class_small_feature_wins_coarse_cell() {
        // Two lines sharing one coarse cell. The high-class line is SMALLER
        // (shorter bbox diagonal) than the low-class line. Under size-only
        // ranking the big low-class line would win the coarse level; with class
        // ranking the small high-class line must win it (coarser min_level).
        // Both clear the level-0 line visibility gate.
        //
        // 4326 units. gsd(4) ≈ 2445.98 m ⇒ 0.02197°; line gate = 2·gsd ⇒
        // 0.04394°; cell size = 2·gsd ⇒ 0.04394°. Both bboxes centered at
        // (0.02, 0.01) ⇒ same cell (0,0).
        let big_low = Geometry::LineString(LineString::from(vec![
            (-0.03, -0.04),
            (0.07, 0.06), // diag ≈ 0.1414° (well over gate), larger
        ]));
        let small_high = Geometry::LineString(LineString::from(vec![
            (0.0, 0.0),
            (0.04, 0.02), // diag ≈ 0.0447° (just over gate), smaller
        ]));
        let geoms = vec![big_low, small_high];
        let classes = vec![Some("footway"), Some("motorway")];

        let tin = tempfile::NamedTempFile::new().unwrap();

        // Baseline: size-fallback → the BIG low-class line (id 0) wins coarse.
        {
            let tout = tempfile::NamedTempFile::new().unwrap();
            write_class_input(tin.path(), &geoms, &classes);
            let opts = ConvertOptions {
                levels: LevelPlan::ZoomRange {
                    min_zoom: 4,
                    max_zoom: 10,
                },
                no_auto_rank: true, // force size fallback
                ..ConvertOptions::pre_964()
            };
            convert_to_overviews(tin.path(), tout.path(), &opts).unwrap();
            let reader = Levels::open(tout.path()).unwrap();
            let ml = min_level_by_id(&reader);
            assert!(
                ml[&0] < ml[&1],
                "size fallback: big low-class (id0) should win coarse, got {ml:?}"
            );
        }

        // Class ranking: the SMALL high-class line (id 1) wins the coarse cell.
        {
            let tout = tempfile::NamedTempFile::new().unwrap();
            write_class_input(tin.path(), &geoms, &classes);
            let opts = ConvertOptions {
                levels: LevelPlan::ZoomRange {
                    min_zoom: 4,
                    max_zoom: 10,
                },
                class_ranking: Some(ClassRanking {
                    column: "road_class".to_string(),
                    ranks: vec![("motorway".to_string(), 5.0), ("footway".to_string(), 1.0)],
                    unknown_rank: 0.0,
                }),
                ..ConvertOptions::pre_964()
            };
            convert_to_overviews(tin.path(), tout.path(), &opts).unwrap();
            let reader = Levels::open(tout.path()).unwrap();
            let ml = min_level_by_id(&reader);
            assert!(
                ml[&1] < ml[&0],
                "class ranking: small high-class (id1) must win coarse, got {ml:?}"
            );
            assert_eq!(ml[&1], 0, "high-class line should reach the coarsest level");
        }
    }

    // --- Q2 density budget --------------------------------------------------

    fn density_provenance_of(path: &Path) -> Option<crate::overview::level::DensityProvenance> {
        let reader = Levels::open(path).unwrap();
        reader
            .meta()
            .generalization
            .as_ref()
            .unwrap()
            .density_drop
            .clone()
    }

    /// Many points on a grid, spread so cell-winner keeps them all at fine
    /// levels — enough features that the density budget binds at a mid level.
    fn grid_points(n: usize) -> Vec<Geometry<f64>> {
        (0..n)
            .map(|i| {
                let x = (i % 40) as f64 * 0.3 - 6.0;
                let y = (i / 40) as f64 * 0.3 - 6.0;
                Geometry::Point(Point::new(x, y))
            })
            .collect()
    }

    #[test]
    fn density_provenance_recorded_by_default() {
        let geoms = synthetic_geometries();
        let tin = tempfile::NamedTempFile::new().unwrap();
        let tout = tempfile::NamedTempFile::new().unwrap();
        write_input(tin.path(), &geoms, false, None);

        let opts = ConvertOptions {
            levels: LevelPlan::ZoomRange {
                min_zoom: 2,
                max_zoom: 8,
            },
            ..Default::default()
        };
        convert_to_overviews(tin.path(), tout.path(), &opts).unwrap();
        let d = density_provenance_of(tout.path()).expect("default run records density_drop");
        assert_eq!(d.drop_rate, DensityBudgetConfig::default().drop_rate);
        assert_eq!(d.gamma, DensityBudgetConfig::default().gamma);
        assert_eq!(d.supercell_gsd_factor, SUPERCELL_GSD_FACTOR);
    }

    #[test]
    fn density_disabled_omits_provenance_and_keeps_canonical() {
        let geoms = grid_points(600);
        let tin = tempfile::NamedTempFile::new().unwrap();
        let tout = tempfile::NamedTempFile::new().unwrap();
        write_input(tin.path(), &geoms, false, None);

        let opts = ConvertOptions {
            levels: LevelPlan::ZoomRange {
                min_zoom: 0,
                max_zoom: 8,
            },
            density: DensityBudgetConfig {
                enabled: false,
                ..DensityBudgetConfig::default()
            },
            ..Default::default()
        };
        let report = convert_to_overviews(tin.path(), tout.path(), &opts).unwrap();
        // Off switch: no density_drop provenance (footer matches pre-Q2).
        assert!(
            density_provenance_of(tout.path()).is_none(),
            "disabled budget must not emit provenance"
        );
        assert!(validate_file(tout.path()).unwrap().is_valid());
        assert_eq!(report.levels.last().unwrap().feature_count, geoms.len());
    }

    #[test]
    fn density_thins_midlevels_keeps_canonical() {
        let geoms = grid_points(600);
        let tin = tempfile::NamedTempFile::new().unwrap();
        let tout_on = tempfile::NamedTempFile::new().unwrap();
        let tout_off = tempfile::NamedTempFile::new().unwrap();
        write_input(tin.path(), &geoms, false, None);

        let base = ConvertOptions {
            levels: LevelPlan::ZoomRange {
                min_zoom: 0,
                max_zoom: 8,
            },
            ..Default::default()
        };
        let on = convert_to_overviews(tin.path(), tout_on.path(), &base).unwrap();
        let off = convert_to_overviews(
            tin.path(),
            tout_off.path(),
            &ConvertOptions {
                density: DensityBudgetConfig {
                    enabled: false,
                    ..DensityBudgetConfig::default()
                },
                ..base.clone()
            },
        )
        .unwrap();

        // Canonical fidelity: both keep every feature at the finest level.
        assert_eq!(on.levels.last().unwrap().feature_count, geoms.len());
        assert_eq!(off.levels.last().unwrap().feature_count, geoms.len());
        assert!(validate_file(tout_on.path()).unwrap().is_valid());

        // The budget removes mid-level features that cell-winner alone retained:
        // the on-budget run writes strictly fewer total rows than the off run.
        assert!(
            on.total_rows < off.total_rows,
            "density budget should thin mid levels: on={} off={}",
            on.total_rows,
            off.total_rows
        );
        // Counts remain monotone non-decreasing coarse→fine under the budget.
        for w in on.levels.windows(2) {
            assert!(w[0].feature_count <= w[1].feature_count);
        }
    }

    // --- H3 streaming / in-memory equivalence -------------------------------

    /// Raw `geo:overviews` footer JSON of an overview file.
    fn overviews_footer_json(path: &Path) -> String {
        let file = std::fs::File::open(path).unwrap();
        let b = tylertoo_io::open_parquet(file).unwrap();
        b.metadata()
            .file_metadata()
            .key_value_metadata()
            .unwrap()
            .iter()
            .find(|kv| kv.key == crate::overview::level::OVERVIEWS_KEY)
            .expect("geo:overviews key")
            .value
            .clone()
            .unwrap()
    }

    /// Convert the same input through the in-memory and streaming paths and
    /// assert equivalent outputs: per-level feature/vertex counts, footer
    /// metadata (byte-identical JSON), and row values in order at every level.
    /// Assumes a `write_input`-shaped file (id/name/rank/geometry columns).
    fn assert_streaming_equivalent(input: &Path, base: &ConvertOptions) {
        let mem_out = tempfile::NamedTempFile::new().unwrap();
        let stream_out = tempfile::NamedTempFile::new().unwrap();

        let mem = super::super::source::with_eager_input(true, || {
            convert_to_overviews(input, mem_out.path(), base).unwrap()
        });
        let strm = convert_to_overviews(input, stream_out.path(), base).unwrap();

        // Reports agree on everything but duration.
        assert_eq!(mem.mode, strm.mode);
        assert_eq!(mem.input_features, strm.input_features);
        assert_eq!(mem.total_rows, strm.total_rows);
        assert_eq!(mem.total_vertices, strm.total_vertices);
        assert_eq!(mem.levels.len(), strm.levels.len());
        for (a, b) in mem.levels.iter().zip(&strm.levels) {
            assert_eq!(a.level, b.level);
            assert_eq!(a.gsd, b.gsd, "level {} gsd", a.level);
            assert_eq!(a.zoom, b.zoom, "level {} zoom", a.level);
            assert_eq!(
                a.feature_count, b.feature_count,
                "level {} feature count",
                a.level
            );
            assert_eq!(
                a.vertex_count, b.vertex_count,
                "level {} vertex count",
                a.level
            );
        }

        // Footer metadata byte-identical; both files validate.
        assert_eq!(
            overviews_footer_json(mem_out.path()),
            overviews_footer_json(stream_out.path()),
            "geo:overviews footers differ"
        );
        assert!(validate_file(mem_out.path()).unwrap().is_valid());
        assert!(validate_file(stream_out.path()).unwrap().is_valid());

        // Row-level equality per level (ids, attributes, geometry, order).
        let mr = open_levels(mem_out.path());
        let sr = open_levels(stream_out.path());
        assert_eq!(mr.num_levels(), sr.num_levels());
        for level in 0..mr.num_levels() {
            assert_eq!(
                read_level_rows(&*mr, level),
                read_level_rows(&*sr, level),
                "level {level} rows differ"
            );
        }
    }

    /// Assert two overview output files are structurally + logically identical:
    /// same row-group layout (the deterministic on-disk structure), same footer
    /// `geo:overviews` metadata, and same per-level row content (ids, attrs,
    /// geometry, order). This is the meaningful "byte-identical" invariant — the
    /// Parquet writer's footer metadata region is not byte-deterministic
    /// run-to-run (serial-vs-serial also differs by a few bytes there), so a raw
    /// `Vec<u8>` compare is not a valid equivalence check.
    fn assert_outputs_equivalent(a: &Path, b: &Path, ctx: &str) {
        // Row-group layout (num groups, rows per group, column count).
        let layout = |p: &Path| -> Vec<(i64, usize)> {
            let md = tylertoo_io::read_parquet_metadata(&std::fs::File::open(p).unwrap()).unwrap();
            (0..md.num_row_groups())
                .map(|i| (md.row_group(i).num_rows(), md.row_group(i).columns().len()))
                .collect()
        };
        assert_eq!(layout(a), layout(b), "{ctx}: row-group layout differs");

        // Footer geo:overviews metadata (semantic).
        assert_eq!(
            overviews_footer_json(a),
            overviews_footer_json(b),
            "{ctx}: geo:overviews footer differs"
        );

        // Per-level row content + order.
        let ra = OverviewReader::open(a).unwrap();
        let rb = OverviewReader::open(b).unwrap();
        assert_eq!(
            ra.num_levels(),
            rb.num_levels(),
            "{ctx}: level count differs"
        );
        for level in 0..ra.num_levels() {
            assert_eq!(
                read_level_rows(&ra, level),
                read_level_rows(&rb, level),
                "{ctx}: level {level} rows differ"
            );
        }
    }

    /// The single-read pipelined engine (#213/#212) must produce output
    /// identical to the serial per-level-re-read reference — across both modes,
    /// both sink backings (speed = RAM, bounded = Arrow IPC spill), and the
    /// clustering feature. The bounded case also proves the spill round-trip is
    /// lossless.
    #[test]
    fn pipelined_matches_serial() {
        use super::super::level::MemoryProfile;
        use super::super::stream::Pass2Strategy;

        // A polygon set (duplicating/clustering simplify paths) and a dense
        // point grid (partitioning fans many features across several levels, so
        // the engine buffers/spills multiple non-finest levels).
        let poly_in = tempfile::NamedTempFile::new().unwrap();
        write_input(poly_in.path(), &synthetic_geometries(), false, None);
        let grid_in = tempfile::NamedTempFile::new().unwrap();
        write_input(grid_in.path(), &grid_points(600), false, None);

        let cases: Vec<(&str, &Path, ConvertOptions)> = vec![
            (
                "duplicating",
                poly_in.path(),
                ConvertOptions {
                    mode: Mode::Duplicating,
                    levels: LevelPlan::ZoomRange {
                        min_zoom: 1,
                        max_zoom: 10,
                    },
                    ..Default::default()
                },
            ),
            (
                "partitioning",
                grid_in.path(),
                ConvertOptions {
                    mode: Mode::Partitioning,
                    levels: LevelPlan::ZoomRange {
                        min_zoom: 1,
                        max_zoom: 9,
                    },
                    ..Default::default()
                },
            ),
            (
                "clustering",
                grid_in.path(),
                ConvertOptions {
                    mode: Mode::Duplicating,
                    cluster: true,
                    levels: LevelPlan::ZoomRange {
                        min_zoom: 1,
                        max_zoom: 9,
                    },
                    ..Default::default()
                },
            ),
        ];

        for (name, input, base) in &cases {
            let serial_out = tempfile::NamedTempFile::new().unwrap();
            convert_to_overviews_strategy(input, serial_out.path(), base, Pass2Strategy::Serial)
                .unwrap();

            // Auto included (#294): its workload-based backing choice must not
            // change output — on this tiny input it resolves to RAM, matching
            // Speed; the pipeline unit tests cover the large-input Spill flip,
            // and the Bounded case proves the Spill round-trip is lossless.
            for profile in [
                MemoryProfile::Speed,
                MemoryProfile::Bounded,
                MemoryProfile::Auto,
            ] {
                let opts = ConvertOptions {
                    profile,
                    ..base.clone()
                };
                let piped_out = tempfile::NamedTempFile::new().unwrap();
                convert_to_overviews_strategy(
                    input,
                    piped_out.path(),
                    &opts,
                    Pass2Strategy::Pipelined,
                )
                .unwrap();
                assert_outputs_equivalent(
                    serial_out.path(),
                    piped_out.path(),
                    &format!("{name}/{profile:?}"),
                );
            }
        }
    }

    /// Many minimal-vertex squares (FTW-like: 4-point rings RDP can't shrink
    /// without collapsing them entirely) spread across a wide grid so none
    /// collide during simplification. Adjacent ladder levels commonly
    /// simplify these to byte-identical geometry — exactly the case #499's
    /// cascade Arc-sharing targets.
    #[cfg(test)]
    fn minimal_square_fixture(n: usize) -> Vec<Geometry<f64>> {
        let mut geoms = Vec::with_capacity(n);
        for i in 0..n {
            let cx = -170.0 + (i % 20) as f64 * 17.0;
            let cy = -80.0 + (i / 20) as f64 * 15.0;
            let half = 0.05; // ~5.5km diagonal: survives many fine levels
                             // unchanged, then drops once the visibility gate passes it.
            geoms.push(centered_square(cx, cy, half));
        }
        geoms
    }

    /// #499: the pipelined cascade fold's Arc-sharing of identical
    /// simplification steps must not change a single output byte. FTW-shaped
    /// minimal-vertex squares exercise the sharing path hard — RDP can't
    /// remove any more vertices from a 4-point ring without collapsing it, so
    /// most of a long ladder's levels produce identical geometry. Serial
    /// (`process_level_batch`, never shares — the "forced-clone" reference
    /// path) must still match Pipelined (`process_batch_cascade`, shares via
    /// `Arc`) row-for-row and level-for-level.
    #[test]
    fn cascade_shared_steps_produce_identical_batches() {
        use super::super::stream::Pass2Strategy;

        let geoms = minimal_square_fixture(80);
        let tin = tempfile::NamedTempFile::new().unwrap();
        write_input(tin.path(), &geoms, false, None);

        let opts = ConvertOptions {
            mode: Mode::Duplicating,
            levels: LevelPlan::ZoomRange {
                min_zoom: 0,
                max_zoom: 12,
            },
            ..Default::default()
        };

        let serial_out = tempfile::NamedTempFile::new().unwrap();
        convert_to_overviews_strategy(tin.path(), serial_out.path(), &opts, Pass2Strategy::Serial)
            .unwrap();
        let piped_out = tempfile::NamedTempFile::new().unwrap();
        convert_to_overviews_strategy(
            tin.path(),
            piped_out.path(),
            &opts,
            Pass2Strategy::Pipelined,
        )
        .unwrap();

        assert_outputs_equivalent(serial_out.path(), piped_out.path(), "minimal_square_ladder");
    }

    /// Cascade revive-semantics guard (#499): the fold's Point / Square band
    /// steps revive from canonical geometry when the fine-level fold already
    /// dropped a feature (see `simplify_cascade`'s doc comment) — sharing
    /// must not collapse a revived step onto an earlier dropped one. A ladder
    /// with Geometry levels at the fine end, a Square band in the middle, and
    /// a Point band at the coarse end exercises every representation
    /// transition the fold's `has_band_upto` / revival logic handles.
    #[test]
    fn cascade_mixed_point_square_bands_pipelined_matches_serial() {
        use super::super::stream::Pass2Strategy;

        let geoms = polygon_fixture();
        let tin = tempfile::NamedTempFile::new().unwrap();
        write_input(tin.path(), &geoms, false, None);

        let opts = ConvertOptions {
            mode: Mode::Duplicating,
            levels: LevelPlan::ZoomRange {
                min_zoom: 1,
                max_zoom: 10,
            },
            // Fine levels (7-10) default to full geometry; 4-6 replace
            // below-tolerance polygons with placeholder squares; 1-3 replace
            // every polygon with its representative point.
            representation: vec![
                band(1, 3, Representation::Point),
                band(4, 6, Representation::Square),
            ],
            ..Default::default()
        };

        let serial_out = tempfile::NamedTempFile::new().unwrap();
        convert_to_overviews_strategy(tin.path(), serial_out.path(), &opts, Pass2Strategy::Serial)
            .unwrap();
        let piped_out = tempfile::NamedTempFile::new().unwrap();
        convert_to_overviews_strategy(
            tin.path(),
            piped_out.path(),
            &opts,
            Pass2Strategy::Pipelined,
        )
        .unwrap();

        assert_outputs_equivalent(
            serial_out.path(),
            piped_out.path(),
            "mixed_point_square_bands",
        );
    }

    /// Pipelined output must be invariant to batching/overlap/read knobs
    /// (`read_batch_size`, `in_flight_batches`, `read_workers`) — proving the
    /// ordered-sink / no-reorder-buffer invariant holds regardless of how the
    /// single read is chunked, how many batches overlap in flight, or how many
    /// threads produced them.
    ///
    /// The fixture is written with SMALL ROW GROUPS on purpose. Every other
    /// real-data fixture in this suite is a single row group, which cannot be
    /// split at all — a `read_workers` sweep over one of those exercises the
    /// sequential path four times and proves nothing about the in-order merge.
    #[test]
    fn pipelined_invariant_to_batching_knobs() {
        use super::super::stream::Pass2Strategy;
        use crate::input_set::ConvertSource;

        let geoms = grid_points(600);
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("in.parquet");
        // 15 row groups of 40 rows: splittable at every read-ahead depth the
        // memory model can pick (its segment target is `(depth - 1) ×
        // read_batch_size`, i.e. 21 rows at the floor depth of 4 and 217 at
        // the ceiling of 32 for the reference `read_batch_size` of 7).
        write_input_partition(&input, &geoms, 0..geoms.len(), Some(40));

        // Guard the guard: if this fixture ever stops splitting, the
        // read_workers arms below silently become a sequential-path sweep.
        let src = ConvertSource::resolve(input.to_str().unwrap()).unwrap();
        for target in [3 * 7, 31 * 7] {
            let segments = src.read_segments(None, target).unwrap();
            assert!(
                segments.len() > 1,
                "fixture must split into reader segments at target {target}: got {} segment(s)",
                segments.len()
            );
        }
        drop(src);

        let base = ConvertOptions {
            mode: Mode::Duplicating,
            levels: LevelPlan::ZoomRange {
                min_zoom: 1,
                max_zoom: 9,
            },
            ..Default::default()
        };

        let convert = |read_batch_size: usize, in_flight_batches: usize, read_workers: usize| {
            let opts = ConvertOptions {
                read_batch_size,
                in_flight_batches,
                read_workers,
                ..base.clone()
            };
            let out = tempfile::NamedTempFile::new().unwrap();
            convert_to_overviews_strategy(&input, out.path(), &opts, Pass2Strategy::Pipelined)
                .unwrap();
            out
        };

        // The reference is the single sequential reader at the smallest
        // chunking, which is the shape every other arm must reproduce. Its
        // `in_flight_batches` of 1 is also a compute window of 1 (#494): the
        // one-batch-at-a-time consumer, which the wide-window arm below
        // (16 → 8 batches at once) must match byte for byte. Each arm is a
        // full convert, so the uneven splits (5 → 3 + 2) and wider windows
        // are left to the CLI's `thread_count_determinism` (slow tier).
        let reference = convert(7, 1, 1);
        // `ifb`/`workers` of 0 are the AUTO sentinels: they must produce the
        // same output as any explicit value (auto only changes overlap and
        // thread count, not level assignment or write order). The small
        // `read_batch_size` arms are the ones that actually take the parallel
        // path — a large batch makes the whole fixture one segment again.
        for (rbs, ifb, workers) in [
            (7usize, 1usize, 2usize),
            (7, 4, 4),
            (7, 2, 0),
            (7, 16, 1),
            (64, 4, 3),
            (4096, 8, 2),
            (8192, 0, 0),
        ] {
            let candidate = convert(rbs, ifb, workers);
            assert_outputs_equivalent(
                reference.path(),
                candidate.path(),
                &format!("read_batch_size={rbs} in_flight_batches={ifb} read_workers={workers}"),
            );
        }
    }

    /// The worker pool defaults to every core under `auto` and `speed` and
    /// to the cores capped at 40 under `bounded` (#876); an explicit
    /// `RAYON_NUM_THREADS` wins, and one Rayon ignores leaves the default.
    #[test]
    fn worker_threads_cap_the_cores_unless_rayon_num_threads_is_set() {
        use MemoryProfile::{Auto, Bounded, Speed};
        let w = resolve_worker_threads_with;
        assert_eq!(w(None, 64, Bounded), 40);
        assert_eq!(w(None, 8, Bounded), 8);
        assert_eq!(w(None, 64, Auto), 64);
        assert_eq!(w(None, 96, Speed), 96);
        assert_eq!(w(None, 1, Auto), 1);
        assert_eq!(w(Some("64"), 64, Bounded), 64);
        assert_eq!(w(Some("4"), 64, Auto), 4);
        assert_eq!(w(Some("0"), 64, Bounded), 40);
        assert_eq!(w(Some("x"), 8, Auto), 8);
        // #876: the `workers` option wins over everything.
        assert_eq!(resolve_worker_threads(Bounded, Some(3)), 3);
        assert_eq!(resolve_worker_threads(Speed, Some(200)), 200);
    }

    /// #876: a chosen worker count caps the cores every core-derived width
    /// is sized from, so on 64 cores `workers = 12` sizes the readers and
    /// in-flight batches as a 12-core host would; unchosen, nothing changes.
    #[test]
    fn chosen_workers_size_core_derived_widths_as_a_smaller_host() {
        assert_eq!(run_cores_with(64, None), 64);
        assert_eq!(run_cores_with(64, Some(12)), 12);
        assert_eq!(run_cores_with(8, Some(48)), 8);
        let read = |cores| {
            [ReadPass::Scan, ReadPass::Build]
                .map(|pass| resolve_read_workers_with_cores(pass, READ_WORKERS_AUTO, cores))
        };
        let in_flight = |cores| resolve_in_flight_batches_with_cores(IN_FLIGHT_BATCHES_AUTO, cores);
        assert_eq!(read(run_cores_with(4, None)), [2, 1]);
        assert_eq!(read(run_cores_with(64, Some(4))), [2, 1]);
        assert_eq!(in_flight(run_cores_with(64, None)), 16);
        assert_eq!(in_flight(run_cores_with(64, Some(12))), 12);
    }

    /// #876: `workers` and `memory_limit` of 0 are refused at validation, on
    /// convert and export alike; unset and positive values pass.
    #[test]
    fn zero_workers_or_memory_limit_is_refused() {
        let msg = |e: &dyn std::fmt::Display| e.to_string();
        let convert = |workers, memory_limit| {
            let o = ConvertOptions {
                workers,
                memory_limit,
                ..ConvertOptions::default()
            };
            o.check().err().map(|e| msg(&e))
        };
        let export = |workers, memory_limit| {
            let o = super::super::export::ExportOptions {
                workers,
                memory_limit,
                ..Default::default()
            };
            o.check().err().map(|e| msg(&e))
        };
        for check in [&convert as &dyn Fn(_, _) -> _, &export] {
            assert_eq!(check(None, None), None);
            assert_eq!(check(Some(4), Some(1 << 30)), None);
            let workers = check(Some(0), None).expect("0 workers");
            assert!(
                workers.contains("--workers / workers must be at least 1"),
                "{workers}"
            );
            let limit = check(None, Some(0)).expect("0 bytes");
            assert!(
                limit.contains("--memory-limit / memory_limit must be more than 0"),
                "{limit}"
            );
        }
    }

    #[test]
    fn resolve_in_flight_batches_auto_and_explicit() {
        // Auto (0) sizes from available parallelism, clamped to [MIN, MAX].
        let auto = resolve_in_flight_batches(IN_FLIGHT_BATCHES_AUTO);
        assert!(
            (IN_FLIGHT_BATCHES_MIN..=IN_FLIGHT_BATCHES_MAX).contains(&auto),
            "auto in-flight {auto} outside [{IN_FLIGHT_BATCHES_MIN}, {IN_FLIGHT_BATCHES_MAX}]"
        );
        let cores = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(IN_FLIGHT_BATCHES_MIN);
        assert_eq!(
            auto,
            cores.clamp(IN_FLIGHT_BATCHES_MIN, IN_FLIGHT_BATCHES_MAX),
            "auto must equal core count clamped to the configured range"
        );
        // Explicit values pass through verbatim, including above the auto cap.
        assert_eq!(resolve_in_flight_batches(1), 1);
        assert_eq!(resolve_in_flight_batches(7), 7);
        assert_eq!(
            resolve_in_flight_batches(IN_FLIGHT_BATCHES_MAX + 100),
            IN_FLIGHT_BATCHES_MAX + 100
        );
    }

    /// #723: pass 1 and pass 2 resolve their auto reader counts
    /// independently. Profiled on Moldova (632k rows, 13 row groups, z0-14,
    /// `.788/PROFILE-LOG.md`): pass 1's readers do 0.88 core-s of read against
    /// 0.76 core-s of consumer work (decode + scan), pass 2's 1.94 against
    /// 12.4 (decode + simplify + build). Pinned to 4 cores, `--read-workers 2`
    /// took pass 1 from 0.72-0.75 s to 0.45-0.48 s while pass 2 stayed flat,
    /// yet auto gives both passes `4 / 4 = 1` reader.
    #[test]
    fn pass1_and_pass2_auto_reader_counts_resolve_independently() {
        use super::super::read::ReadPass;
        let auto = |pass, cores| resolve_read_workers_with_cores(pass, READ_WORKERS_AUTO, cores);
        // Pass 2 keeps the quarter rule it was swept for.
        for cores in [1, 2, 4, 8, 16, 64] {
            assert_eq!(
                auto(ReadPass::Build, cores),
                (cores / 4).clamp(1, READ_WORKERS_MAX)
            );
        }
        // Pass 1's light consumer affords more readers than pass 2's on the
        // same box, and never fewer.
        assert!(
            auto(ReadPass::Scan, 4) >= 2,
            "4 cores: pass 1 gets {} reader(s)",
            auto(ReadPass::Scan, 4)
        );
        for cores in [1, 2, 4, 8, 16, 64] {
            assert!(auto(ReadPass::Scan, cores) >= auto(ReadPass::Build, cores));
            assert!(auto(ReadPass::Scan, cores) <= READ_WORKERS_MAX.max(cores));
        }
        // Export's level reads take the quarter too, up to a higher ceiling:
        // on 64 cores four readers left whole-file segments' levels waiting.
        assert_eq!(
            [1, 4, 16, 31, 32, 64].map(|cores| auto(ReadPass::Level, cores)),
            [1, 1, 4, 7, 8, 8]
        );
        // An explicit count applies to both passes.
        for pass in [ReadPass::Scan, ReadPass::Build] {
            assert_eq!(resolve_read_workers_with_cores(pass, 3, 4), 3);
        }
    }

    /// Pass 1's auto reader count is half the cores, at least two where two
    /// cores exist, within [`READ_WORKERS_MAX`].
    #[test]
    fn pass1_auto_readers_are_half_the_cores() {
        use super::super::read::ReadPass;
        let auto =
            |cores| resolve_read_workers_with_cores(ReadPass::Scan, READ_WORKERS_AUTO, cores);
        assert_eq!(
            [1, 2, 3, 4, 6, 64].map(auto),
            [1, 2, 2, 2, 3, READ_WORKERS_MAX]
        );
    }

    /// The `--read-workers` resolution contract (#494): auto stays inside the
    /// conservative cap, explicit values are honoured, and an explicit value
    /// above the ceiling is clamped rather than spawning it (or, as the
    /// decrement loop in `resolve_read_shape` used to, hanging on it).
    #[test]
    fn resolve_read_workers_auto_and_explicit() {
        // Auto takes a quarter of the cores, clamped to [1, READ_WORKERS_MAX].
        let auto = resolve_read_workers(READ_WORKERS_AUTO);
        assert!(
            (1..=READ_WORKERS_MAX).contains(&auto),
            "auto read-workers {auto} outside [1, {READ_WORKERS_MAX}]"
        );
        let cores = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4);
        assert_eq!(
            auto,
            (cores / 4).clamp(1, READ_WORKERS_MAX),
            "auto must equal a quarter of the core count, clamped"
        );

        // The ceiling is at least the auto cap, and at least 2 cores' worth.
        let ceiling = read_workers_ceiling();
        assert!(ceiling >= READ_WORKERS_MAX);

        // Explicit values pass through verbatim up to the ceiling — including
        // above the AUTO cap, which is the whole point of passing one.
        assert_eq!(resolve_read_workers(1), 1);
        assert_eq!(resolve_read_workers(ceiling), ceiling);
        assert_eq!(resolve_read_workers(READ_WORKERS_MAX), READ_WORKERS_MAX);

        // Validation owns explicit bounds; expansion handles only auto.
        assert!(ConvertOptions {
            read_workers: ceiling + 1,
            ..Default::default()
        }
        .validate()
        .is_err());
    }

    #[test]
    fn streaming_matches_in_memory_duplicating() {
        let geoms = synthetic_geometries();
        let tin = tempfile::NamedTempFile::new().unwrap();
        write_input(tin.path(), &geoms, false, None);

        let base = ConvertOptions {
            mode: Mode::Duplicating,
            levels: LevelPlan::ZoomRange {
                min_zoom: 1,
                max_zoom: 10,
            },
            // The cascade's most order-sensitive path: a polygon that goes
            // sub-tolerance collapses to the centroid of the geometry AS
            // SIMPLIFIED at that level, and every coarser step passes the
            // point through. Fold from canonical geometry instead and the
            // centroid moves.
            simplify: SimplifyOptions {
                collapse: CollapseMode::Point,
                ..Default::default()
            },
            ..Default::default()
        };
        assert_streaming_equivalent(tin.path(), &base);
    }

    #[test]
    fn streaming_matches_in_memory_partitioning() {
        let geoms = synthetic_geometries();
        let tin = tempfile::NamedTempFile::new().unwrap();
        write_input(tin.path(), &geoms, false, None);

        let base = ConvertOptions {
            mode: Mode::Partitioning,
            levels: LevelPlan::ZoomRange {
                min_zoom: 2,
                max_zoom: 8,
            },
            ..Default::default()
        };
        assert_streaming_equivalent(tin.path(), &base);
    }

    #[test]
    fn streaming_matches_with_small_read_batches_and_density_budget() {
        // Many features + a tiny read batch: exercises batch-boundary handling
        // in both passes AND the Q2 density-budget cuts in the winner tables.
        let geoms = grid_points(600);
        let tin = tempfile::NamedTempFile::new().unwrap();
        write_input(tin.path(), &geoms, false, None);

        let base = ConvertOptions {
            levels: LevelPlan::ZoomRange {
                min_zoom: 0,
                max_zoom: 8,
            },
            read_batch_size: 7,
            ..Default::default()
        };
        assert_streaming_equivalent(tin.path(), &base);
    }

    #[test]
    fn streaming_matches_with_explicit_sort_key() {
        let geoms = synthetic_geometries();
        let tin = tempfile::NamedTempFile::new().unwrap();
        write_input(tin.path(), &geoms, false, None);

        let base = ConvertOptions {
            levels: LevelPlan::ZoomRange {
                min_zoom: 2,
                max_zoom: 8,
            },
            sort_key: Some("rank".to_string()),
            ..Default::default()
        };
        assert_streaming_equivalent(tin.path(), &base);
    }

    /// A dense grid of points, close enough together that many of them
    /// collide into the same coarse-level winner cell.
    fn dense_point_grid(n_side: usize, spacing: f64) -> Vec<Geometry<f64>> {
        (0..n_side)
            .flat_map(|i| (0..n_side).map(move |j| (i, j)))
            .map(|(i, j)| Geometry::Point(Point::new(i as f64 * spacing, j as f64 * spacing)))
            .collect()
    }

    /// #460 (pass-1 parallelization) oracle: with no sort key and
    /// `no_auto_rank`, every feature's `sort_key` is `None` (`RankPlan::SizeFallback`
    /// with points — no bbox area to measure), so `Priority::beats` falls
    /// through entirely to `stable_hash(AssignFeature::index)` for every
    /// cell-winner tie. `AssignFeature::index` is exactly the value the
    /// chunked pass-1 scan (`overview::stream::run_pass1`) rebases per chunk
    /// (`chunk_base + i`, #460) — any off-by-one or double-rebase there would
    /// silently reshuffle which point wins each cell, which this test would
    /// catch as a row-level mismatch between the streaming and in-memory
    /// engines. 3,025 points (> `PASS1_CHUNK_ROWS` = 1024, the PRODUCTION
    /// chunk size — this exercises `run_pass1` itself, not the
    /// `run_pass1_with_chunk_rows` test hook) packed into a ~0.027° box, so
    /// level 0 alone forces thousands of ties into a handful of cells.
    #[test]
    fn pass1_chunked_scan_matches_in_memory_for_size_fallback_ties() {
        let geoms = dense_point_grid(55, 0.0005); // 3,025 points
        assert!(geoms.len() > 1024, "must exceed the production chunk size");
        let tin = tempfile::NamedTempFile::new().unwrap();
        write_input(tin.path(), &geoms, false, None);

        let base = ConvertOptions {
            levels: LevelPlan::ZoomRange {
                min_zoom: 0,
                max_zoom: 6,
            },
            no_auto_rank: true, // no sort key: force RankPlan::SizeFallback
            ..Default::default()
        };
        assert_streaming_equivalent(tin.path(), &base);
    }

    /// Many small, mutually isolated chains of touching line segments, laid
    /// out on a grid so no two chains' endpoints coincide (coalescing would
    /// silently merge across chains, and the test would no longer isolate
    /// what it wants to check). Each chain reproduces `fragment_chain_geoms`'s
    /// proven-working shape (6 segments of 0.01°, well above the coarse-level
    /// line visibility gate as a merged chain, below it as fragments).
    fn many_fragment_chains(
        cols: usize,
        rows: usize,
        chain_len: usize,
        spacing: f64,
    ) -> Vec<Geometry<f64>> {
        let mut geoms = Vec::with_capacity(cols * rows * chain_len);
        for r in 0..rows {
            for c in 0..cols {
                let base_x = c as f64 * spacing;
                let base_y = r as f64 * spacing;
                for i in 0..chain_len {
                    let x0 = base_x + i as f64 * 0.01;
                    geoms.push(Geometry::LineString(LineString::from(vec![
                        (x0, base_y),
                        (x0 + 0.01, base_y),
                    ])));
                }
            }
        }
        geoms
    }

    /// A grid of small, mutually isolated polygons, sized to collapse to a
    /// placeholder square (`CollapseMode::Square`) at the coarser levels of
    /// the test's zoom range.
    fn many_small_polygons(n: usize, cols: usize, spacing: f64, half: f64) -> Vec<Geometry<f64>> {
        (0..n)
            .map(|i| {
                let (row, col) = (i / cols, i % cols);
                let cx = -60.0 + col as f64 * spacing;
                let cy = -40.0 - row as f64 * spacing;
                centered_square(cx, cy, half)
            })
            .collect()
    }

    /// #460 (pass-1 parallelization) oracle: line coalescing (Q3, the
    /// `line_rows`/`line_feat_pos`/`line_geoms` rebasing in
    /// `merge_pass1_chunks`) and the tiny-polygon accumulator (#384, the
    /// `want_areas`/`areas` rebasing) are pass 1's other two order-sensitive
    /// merges besides `AssignFeature::index` — this exercises both at once, at
    /// the PRODUCTION chunk size (1,800 lines + 400 polygons = 2,200 rows >
    /// `PASS1_CHUNK_ROWS` = 1024). `assert_streaming_equivalent` is the
    /// independent oracle (in-memory buffered engine, never calls
    /// `run_pass1`); the `coalesced_count` check after it guards against the
    /// comparison going vacuous (both engines agreeing only because nothing
    /// actually coalesced).
    #[test]
    fn pass1_chunked_scan_matches_in_memory_for_coalescing_and_tiny_polygons() {
        let mut geoms = many_fragment_chains(20, 15, 6, 0.5); // 1,800 line fragments
        let n_lines = geoms.len();
        geoms.extend(many_small_polygons(400, 20, 0.3, 0.02));
        assert!(geoms.len() > 1024, "must exceed the production chunk size");
        let tin = tempfile::NamedTempFile::new().unwrap();
        write_input(tin.path(), &geoms, false, None);

        let base = ConvertOptions {
            levels: LevelPlan::ZoomRange {
                min_zoom: 4,
                max_zoom: 10,
            },
            no_auto_rank: true,
            simplify: SimplifyOptions {
                collapse: CollapseMode::Square, // #384 tiny-polygon accumulator on
                ..Default::default()
            },
            ..ConvertOptions::pre_964() // coalesce_lines is on by default
        };
        assert_streaming_equivalent(tin.path(), &base);

        // Guard against a vacuous pass: the coarse levels must actually show
        // at least one coalesced (merged) line, not just N singletons.
        let tout = tempfile::NamedTempFile::new().unwrap();
        convert_to_overviews(tin.path(), tout.path(), &base).unwrap();
        let reader = Levels::open(tout.path()).unwrap();
        let coarse_counts = read_coalesced_counts(&reader, 0);
        assert!(
            coarse_counts.iter().any(|&c| c > 1),
            "fixture must produce at least one coalesced (merged) line at the \
             coarsest level, or this test cannot catch a coalesce-rebasing \
             regression: counts={coarse_counts:?}"
        );
        assert!(n_lines > 0, "sanity: fixture must include lines");
    }

    #[test]
    fn streaming_auto_rank_matches_in_memory() {
        // Auto-detected Overture road-class ranking must resolve identically in
        // the streaming pass-1 (incremental vocab scan) and in-memory paths.
        let (geoms, classes) = overture_line_geoms();
        let tin = tempfile::NamedTempFile::new().unwrap();
        write_class_input(tin.path(), &geoms, &classes);

        let base = ConvertOptions {
            levels: LevelPlan::ZoomRange {
                min_zoom: 4,
                max_zoom: 10,
            },
            read_batch_size: 2,
            ..Default::default()
        };
        let mem_out = tempfile::NamedTempFile::new().unwrap();
        let stream_out = tempfile::NamedTempFile::new().unwrap();
        super::super::source::with_eager_input(true, || {
            convert_to_overviews(tin.path(), mem_out.path(), &base)
        })
        .unwrap();
        convert_to_overviews(tin.path(), stream_out.path(), &base).unwrap();

        assert_eq!(ranking_mode_of(mem_out.path()), "auto-overture-roads");
        assert_eq!(ranking_mode_of(stream_out.path()), "auto-overture-roads");
        assert_eq!(
            overviews_footer_json(mem_out.path()),
            overviews_footer_json(stream_out.path())
        );
        let mr = Levels::open(mem_out.path()).unwrap();
        let sr = Levels::open(stream_out.path()).unwrap();
        assert_eq!(min_level_by_id(&mr), min_level_by_id(&sr));
    }

    // --- Q4 point clustering -------------------------------------------------

    fn read_count_column<T: arrow_array::types::ArrowPrimitiveType>(
        reader: &Levels,
        level: usize,
        name: &str,
    ) -> Vec<T::Native> {
        use arrow_array::cast::AsArray;
        let rdr = reader.read_level(level, None).unwrap();
        let mut out = Vec::new();
        for batch in rdr {
            let batch = batch.unwrap();
            let idx = batch.schema().index_of(name).unwrap();
            let col = batch.column(idx).as_primitive::<T>().clone();
            assert_eq!(col.null_count(), 0, "{name} must be NOT NULL");
            out.extend(col.values().iter().copied());
        }
        out
    }

    /// Read the `point_count` column for one level, in row order.
    fn read_point_counts(reader: &Levels, level: usize) -> Vec<i64> {
        read_count_column::<arrow_array::types::Int64Type>(reader, level, "point_count")
    }

    /// Read a Float64 column for one level, in row order (None = null).
    fn read_f64_column(reader: &Levels, level: usize, name: &str) -> Vec<Option<f64>> {
        use arrow_array::cast::AsArray;
        use arrow_array::types::Float64Type;
        let rdr = reader.read_level(level, None).unwrap();
        let mut out = Vec::new();
        for batch in rdr {
            let batch = batch.unwrap();
            let idx = batch.schema().index_of(name).unwrap();
            let col = batch.column(idx).as_primitive::<Float64Type>().clone();
            for i in 0..col.len() {
                out.push(if col.is_null(i) {
                    None
                } else {
                    Some(col.value(i))
                });
            }
        }
        out
    }

    #[test]
    fn cluster_duplicating_end_to_end_counts_partition_every_level() {
        // 600 grid points, clustering on: every level's point_count sums to
        // the source count, canonical counts are all 1, file validates.
        let geoms = grid_points(600);
        let tin = tempfile::NamedTempFile::new().unwrap();
        let tout = tempfile::NamedTempFile::new().unwrap();
        write_input(tin.path(), &geoms, false, None);

        let opts = ConvertOptions {
            levels: LevelPlan::ZoomRange {
                min_zoom: 0,
                max_zoom: 8,
            },
            cluster: true,
            ..Default::default()
        };
        let report = convert_to_overviews(tin.path(), tout.path(), &opts).unwrap();
        let vr = validate_file(tout.path()).unwrap();
        assert!(
            vr.is_valid(),
            "failures: {:?}",
            vr.failures().collect::<Vec<_>>()
        );

        let reader = Levels::open(tout.path()).unwrap();
        let canonical = reader.num_levels() - 1;
        for level in 0..reader.num_levels() {
            let counts = read_point_counts(&reader, level);
            assert!(counts.iter().all(|&c| c >= 1), "level {level} counts >= 1");
            assert_eq!(
                counts.iter().sum::<i64>(),
                geoms.len() as i64,
                "level {level}: sum(point_count) must equal source count"
            );
        }
        // Canonical: every cluster is a singleton.
        assert!(read_point_counts(&reader, canonical)
            .iter()
            .all(|&c| c == 1));
        // Density budget bites mid-levels: some coarse level must actually
        // cluster (a count > 1), or this test tests nothing.
        let coarse = read_point_counts(&reader, 0);
        assert!(coarse.iter().any(|&c| c > 1), "no clustering happened");
        assert!(coarse.len() < geoms.len());
        assert_eq!(report.levels.last().unwrap().feature_count, geoms.len());
    }

    /// #827: `--cluster-categories` adds one count column per kept value plus
    /// `other`; every row's counts sum to its `point_count`, every level
    /// conserves each value's total, and the file validates.
    #[test]
    fn cluster_categories_count_members_per_value() {
        use arrow_array::cast::AsArray;
        use arrow_array::types::Int64Type;
        // 600 distinct names, each once: the 100 smallest by value keep a
        // column, the other 500 count as `other`.
        let geoms = grid_points(600);
        let tin = tempfile::NamedTempFile::new().unwrap();
        let tout = tempfile::NamedTempFile::new().unwrap();
        write_input(tin.path(), &geoms, false, None);
        let opts = ConvertOptions {
            levels: LevelPlan::ZoomRange {
                min_zoom: 0,
                max_zoom: 8,
            },
            cluster: true,
            cluster_categories: Some("name".to_string()),
            ..Default::default()
        };
        convert_to_overviews(tin.path(), tout.path(), &opts).unwrap();
        let vr = validate_file(tout.path()).unwrap();
        assert!(vr.is_valid(), "{:?}", vr.failures().collect::<Vec<_>>());

        let reader = Levels::open(tout.path()).unwrap();
        let mut clustered = false;
        for level in 0..reader.num_levels() {
            let mut totals: HashMap<String, i64> = HashMap::new();
            for batch in reader.read_level(level, None).unwrap() {
                let batch = batch.unwrap();
                let schema = batch.schema();
                let cats: Vec<usize> = (0..schema.fields().len())
                    .filter(|&i| schema.field(i).name().starts_with("name:"))
                    .collect();
                assert_eq!(cats.len(), 101, "100 kept values + other");
                let pc = batch
                    .column_by_name("point_count")
                    .unwrap()
                    .as_primitive::<Int64Type>();
                for row in 0..batch.num_rows() {
                    let mut sum = 0;
                    for &c in &cats {
                        let col = batch.column(c).as_primitive::<Int64Type>();
                        if col.is_valid(row) {
                            sum += col.value(row);
                            *totals.entry(schema.field(c).name().clone()).or_default() +=
                                col.value(row);
                        }
                    }
                    assert_eq!(sum, pc.value(row), "level {level} row {row}");
                    clustered |= pc.value(row) > 1;
                }
            }
            assert_eq!(totals["name:other"], 500, "level {level}");
            assert_eq!(totals["name:f0"], 1, "level {level}");
            assert!(
                totals.contains_key("name:f107"),
                "f107 sorts among the 100 smallest"
            );
        }
        assert!(clustered, "no clustering happened");
    }

    /// §12.1 sum-invariant property across knob combinations: clustering
    /// crossed with the density budget (on/off), point-thinning grid sizes,
    /// and both pipelines (streaming / in-memory) — every produced file must
    /// partition the source point set at every level, pass the
    /// `cluster_sum_invariant` validator rule, and keep a singleton-only
    /// canonical band. Coalescing stays at its default (on): it only touches
    /// lines and must not interact with point accounting.
    #[test]
    fn cluster_sum_invariant_across_knob_combinations() {
        let geoms = grid_points(300);
        let tin = tempfile::NamedTempFile::new().unwrap();
        write_input(tin.path(), &geoms, false, None);

        for streaming in [true, false] {
            super::super::source::with_eager_input(!streaming, || {
                for density in [true, false] {
                    for thinning in [2.0, 8.0] {
                        let tout = tempfile::NamedTempFile::new().unwrap();
                        let mut opts = ConvertOptions {
                            levels: LevelPlan::ZoomRange {
                                min_zoom: 0,
                                max_zoom: 6,
                            },
                            cluster: true,
                            ..Default::default()
                        };
                        opts.density.enabled = density;
                        opts.assign.point_thinning = thinning;
                        let label =
                            format!("streaming={streaming} density={density} thinning={thinning}");
                        convert_to_overviews(tin.path(), tout.path(), &opts)
                            .unwrap_or_else(|e| panic!("{label}: {e}"));

                        let vr = validate_file(tout.path()).unwrap();
                        assert!(
                            vr.is_valid(),
                            "{label}: failures: {:?}",
                            vr.failures().collect::<Vec<_>>()
                        );

                        let reader = Levels::open(tout.path()).unwrap();
                        let canonical = reader.num_levels() - 1;
                        for level in 0..reader.num_levels() {
                            let counts = read_point_counts(&reader, level);
                            assert!(
                                !counts.is_empty(),
                                "{label}: level {level} thinned points to zero"
                            );
                            assert_eq!(
                                counts.iter().sum::<i64>(),
                                geoms.len() as i64,
                                "{label}: level {level} must partition the source set"
                            );
                        }
                        assert!(
                            read_point_counts(&reader, canonical)
                                .iter()
                                .all(|&c| c == 1),
                            "{label}: canonical band must be singleton-only"
                        );
                    }
                }
            });
        }
    }

    #[test]
    fn cluster_accumulate_sum_and_mean_consistent() {
        // The `rank` column (Float64, values n..1) accumulated as sum: every
        // level's Σ rank over rows must equal the source Σ (clusters
        // partition the source set and sum is additive). Canonical stays
        // verbatim.
        let geoms = grid_points(400);
        let n = geoms.len();
        let tin = tempfile::NamedTempFile::new().unwrap();
        write_input(tin.path(), &geoms, false, None);
        let source_sum: f64 = (1..=n).map(|v| v as f64).sum();

        // sum
        let tout = tempfile::NamedTempFile::new().unwrap();
        let opts = ConvertOptions {
            levels: LevelPlan::ZoomRange {
                min_zoom: 0,
                max_zoom: 8,
            },
            cluster: true,
            accumulate: vec![AccumulateSpec {
                column: "rank".to_string(),
                op: super::super::cluster::AccumulateOp::Sum,
            }],
            ..Default::default()
        };
        convert_to_overviews(tin.path(), tout.path(), &opts).unwrap();
        let reader = Levels::open(tout.path()).unwrap();
        for level in 0..reader.num_levels() {
            let ranks = read_f64_column(&reader, level, "rank");
            let total: f64 = ranks.iter().flatten().sum();
            assert!(
                (total - source_sum).abs() < 1e-6,
                "level {level}: rank sum {total} != source {source_sum}"
            );
        }
        // Canonical: verbatim source values (id i has rank n - i).
        let canonical = reader.num_levels() - 1;
        let rows = read_level_rows(&reader, canonical);
        for (id, _, rank, _) in rows {
            assert_eq!(rank, (n as i64 - id) as f64, "canonical rank verbatim");
        }

        // mean: Σ (mean_i × point_count_i) must reproduce the source sum at
        // every level (mean computed from source values, not mean-of-means).
        let tout2 = tempfile::NamedTempFile::new().unwrap();
        let opts_mean = ConvertOptions {
            accumulate: vec![AccumulateSpec {
                column: "rank".to_string(),
                op: super::super::cluster::AccumulateOp::Mean,
            }],
            ..opts.clone()
        };
        convert_to_overviews(tin.path(), tout2.path(), &opts_mean).unwrap();
        let reader2 = Levels::open(tout2.path()).unwrap();
        for level in 0..reader2.num_levels() {
            let means = read_f64_column(&reader2, level, "rank");
            let counts = read_point_counts(&reader2, level);
            let total: f64 = means
                .iter()
                .zip(&counts)
                .map(|(m, &c)| m.unwrap() * c as f64)
                .sum();
            assert!(
                (total - source_sum).abs() < 1e-6,
                "level {level}: Σ mean×count {total} != source {source_sum}"
            );
        }
    }

    #[test]
    fn cluster_footer_provenance_recorded() {
        let geoms = grid_points(100);
        let tin = tempfile::NamedTempFile::new().unwrap();
        let tout = tempfile::NamedTempFile::new().unwrap();
        write_input(tin.path(), &geoms, false, None);

        let opts = ConvertOptions {
            cluster: true,
            accumulate: vec![AccumulateSpec {
                column: "rank".to_string(),
                op: super::super::cluster::AccumulateOp::Mean,
            }],
            ..Default::default()
        };
        convert_to_overviews(tin.path(), tout.path(), &opts).unwrap();
        let reader = Levels::open(tout.path()).unwrap();
        let c = reader
            .meta()
            .generalization
            .as_ref()
            .unwrap()
            .clustering
            .clone()
            .expect("clustering provenance recorded");
        assert!(c.enabled);
        assert_eq!(c.point_count_column, "point_count");
        assert_eq!(c.accumulated.len(), 1);
        assert_eq!(c.accumulated[0].column, "rank");
        assert_eq!(c.accumulated[0].op, "mean");

        // Off by default: no clustering block, no point_count column.
        let tout_off = tempfile::NamedTempFile::new().unwrap();
        convert_to_overviews(tin.path(), tout_off.path(), &ConvertOptions::default()).unwrap();
        let r_off = Levels::open(tout_off.path()).unwrap();
        assert!(r_off
            .meta()
            .generalization
            .as_ref()
            .unwrap()
            .clustering
            .is_none());
    }

    #[test]
    fn cluster_option_errors() {
        let geoms = grid_points(20);
        let tin = tempfile::NamedTempFile::new().unwrap();
        let tout = tempfile::NamedTempFile::new().unwrap();
        write_input(tin.path(), &geoms, false, None);

        // Partitioning + cluster is rejected.
        let err = convert_to_overviews(
            tin.path(),
            tout.path(),
            &ConvertOptions {
                mode: Mode::Partitioning,
                cluster: true,
                ..Default::default()
            },
        )
        .unwrap_err();
        assert!(matches!(err, ConvertError::ClusterPartitioningUnsupported));

        // Accumulate without cluster is rejected.
        let err = convert_to_overviews(
            tin.path(),
            tout.path(),
            &ConvertOptions {
                accumulate: vec![AccumulateSpec {
                    column: "rank".to_string(),
                    op: super::super::cluster::AccumulateOp::Sum,
                }],
                ..Default::default()
            },
        )
        .unwrap_err();
        assert!(matches!(err, ConvertError::AccumulateWithoutCluster));

        // Missing accumulate column is rejected (both pipelines).
        for streaming in [true, false] {
            super::super::source::with_eager_input(!streaming, || {
                let err = convert_to_overviews(
                    tin.path(),
                    tout.path(),
                    &ConvertOptions {
                        cluster: true,
                        accumulate: vec![AccumulateSpec {
                            column: "nonexistent".to_string(),
                            op: super::super::cluster::AccumulateOp::Sum,
                        }],
                        ..Default::default()
                    },
                )
                .unwrap_err();
                assert!(
                    matches!(err, ConvertError::AccumulateColumnMissing { .. }),
                    "streaming={streaming}: got {err:?}"
                );
            });
        }

        // Non-numeric accumulate column is rejected.
        let err = convert_to_overviews(
            tin.path(),
            tout.path(),
            &ConvertOptions {
                cluster: true,
                accumulate: vec![AccumulateSpec {
                    column: "name".to_string(),
                    op: super::super::cluster::AccumulateOp::Max,
                }],
                ..Default::default()
            },
        )
        .unwrap_err();
        assert!(matches!(
            err,
            ConvertError::AccumulateColumnNotNumeric { .. }
        ));
    }

    #[test]
    fn cluster_renames_existing_point_count_column() {
        // #288: an input already carrying a `point_count` column (case-
        // insensitively) is auto-renamed when clustering, and is an ordinary
        // passthrough property when clustering is off.
        let geoms = grid_points(10);
        let n = geoms.len();
        let tin = tempfile::NamedTempFile::new().unwrap();
        {
            let id = Int64Array::from((0..n as i64).collect::<Vec<_>>());
            let pc = Int64Array::from(vec![7i64; n]);
            let geom_arr = build_geometry_array(&geoms);
            let geom_field = geom_arr.data_type().to_field("geometry", true);
            let fields = vec![
                Arc::new(Field::new("id", DataType::Int64, false)),
                Arc::new(Field::new("Point_Count", DataType::Int64, false)),
                Arc::new(geom_field),
            ];
            let columns: Vec<Arc<dyn Array>> =
                vec![Arc::new(id), Arc::new(pc), geom_arr.to_array_ref()];
            let schema = Arc::new(Schema::new(fields));
            let batch = RecordBatch::try_new(schema.clone(), columns).unwrap();
            let gpq_options = GeoParquetWriterOptionsBuilder::default()
                .set_encoding(GeoParquetWriterEncoding::WKB)
                .set_generate_covering(true)
                .build();
            let mut encoder = GeoParquetRecordBatchEncoder::try_new(&schema, &gpq_options).unwrap();
            let target_schema = encoder.target_schema();
            let file = std::fs::File::create(tin.path()).unwrap();
            let mut writer = ArrowWriter::try_new(file, target_schema, None).unwrap();
            writer
                .write(&encoder.encode_record_batch(&batch).unwrap())
                .unwrap();
            writer.append_key_value_metadata(encoder.into_keyvalue().unwrap());
            writer.close().unwrap();
        }

        let tout = tempfile::NamedTempFile::new().unwrap();
        convert_to_overviews(
            tin.path(),
            tout.path(),
            &ConvertOptions {
                cluster: true,
                ..Default::default()
            },
        )
        .expect("colliding `Point_Count` column must be auto-renamed, not rejected");
        let names = published_names(tout.path());
        assert!(
            names.iter().any(|n| n == "Point_Count_"),
            "renamed source column present, names={names:?}"
        );
        assert_eq!(
            names
                .iter()
                .filter(|n| n.eq_ignore_ascii_case("point_count"))
                .count(),
            1,
            "one authoritative `point_count`, names={names:?}"
        );

        // Without clustering the column is an ordinary passthrough property
        // (kept verbatim, no reserved column added).
        convert_to_overviews(tin.path(), tout.path(), &ConvertOptions::default()).unwrap();
        let names = published_names(tout.path());
        assert!(
            names.iter().any(|n| n == "Point_Count"),
            "passthrough column kept verbatim, names={names:?}"
        );
    }

    #[test]
    fn streaming_matches_in_memory_clustering() {
        // Clustering + accumulation must be byte-equivalent between the
        // streaming and in-memory pipelines, including with tiny read batches
        // and the density budget's orphan-cell handling.
        let geoms = grid_points(600);
        let tin = tempfile::NamedTempFile::new().unwrap();
        write_input(tin.path(), &geoms, false, None);

        let base = ConvertOptions {
            levels: LevelPlan::ZoomRange {
                min_zoom: 0,
                max_zoom: 8,
            },
            read_batch_size: 7,
            cluster: true,
            accumulate: vec![
                AccumulateSpec {
                    column: "rank".to_string(),
                    op: super::super::cluster::AccumulateOp::Sum,
                },
                AccumulateSpec {
                    column: "rank".to_string(),
                    op: super::super::cluster::AccumulateOp::Mean,
                },
            ],
            ..Default::default()
        };
        // NOTE: two specs on one column — the LAST rewrite wins per column;
        // exercised here purely for pipeline equivalence.
        assert_streaming_equivalent(tin.path(), &base);

        // Explicitly compare point_count per level too (read_level_rows in
        // the shared helper does not include it).
        let mem_out = tempfile::NamedTempFile::new().unwrap();
        let stream_out = tempfile::NamedTempFile::new().unwrap();
        super::super::source::with_eager_input(true, || {
            convert_to_overviews(tin.path(), mem_out.path(), &base)
        })
        .unwrap();
        convert_to_overviews(tin.path(), stream_out.path(), &base).unwrap();
        let mr = Levels::open(mem_out.path()).unwrap();
        let sr = Levels::open(stream_out.path()).unwrap();
        for level in 0..mr.num_levels() {
            assert_eq!(
                read_point_counts(&mr, level),
                read_point_counts(&sr, level),
                "level {level} point_count differs"
            );
        }
    }

    // --- Q3 line coalescing ---------------------------------------------------

    /// Read the `coalesced_count` column for one level, in row order.
    fn read_coalesced_counts(reader: &Levels, level: usize) -> Vec<i32> {
        read_count_column::<arrow_array::types::Int32Type>(reader, level, "coalesced_count")
    }

    /// A chain of `n` touching collinear segments (each 0.01° long) starting
    /// at (0,0), plus one far-away point. Each segment alone is below the
    /// coarse-level line visibility gate; the chain is well above it.
    #[cfg(test)]
    fn fragment_chain_geoms(n: usize) -> Vec<Geometry<f64>> {
        let mut geoms: Vec<Geometry<f64>> = (0..n)
            .map(|i| {
                let x0 = i as f64 * 0.01;
                Geometry::LineString(LineString::from(vec![(x0, 0.0), (x0 + 0.01, 0.0)]))
            })
            .collect();
        geoms.push(Geometry::Point(Point::new(5.0, 5.0)));
        geoms
    }

    #[test]
    fn coalesce_reclaims_sub_visibility_fragments_and_keeps_canonical() {
        // z4 gsd ≈ 2446 m ⇒ gate 2·gsd ≈ 0.0439°. Segments are 0.01° (fail
        // alone); the 6-segment chain is 0.06° (passes). Without coalescing
        // the coarse level holds only the point; with it, point + one artery.
        let geoms = fragment_chain_geoms(6);
        let tin = tempfile::NamedTempFile::new().unwrap();
        write_input(tin.path(), &geoms, false, None);

        let opts = ConvertOptions {
            levels: LevelPlan::ZoomRange {
                min_zoom: 4,
                max_zoom: 10,
            },
            no_auto_rank: true,
            ..ConvertOptions::pre_964() // coalescing is ON by default
        };

        // Baseline (opt-out): fragments vanish from the coarse level.
        let tout_off = tempfile::NamedTempFile::new().unwrap();
        let off = convert_to_overviews(
            tin.path(),
            tout_off.path(),
            &ConvertOptions {
                coalesce_lines: false,
                ..opts.clone()
            },
        )
        .unwrap();
        assert_eq!(
            off.levels[0].feature_count, 1,
            "without coalescing only the point survives level 0: {:?}",
            off.levels
        );

        // Coalescing (default): the chain survives as ONE feature, count 6.
        let tout = tempfile::NamedTempFile::new().unwrap();
        let report = convert_to_overviews(tin.path(), tout.path(), &opts).unwrap();
        assert_eq!(
            report.levels[0].feature_count, 2,
            "chain + point at level 0: {:?}",
            report.levels
        );

        let vr = validate_file(tout.path()).unwrap();
        assert!(
            vr.is_valid(),
            "failures: {:?}",
            vr.failures().collect::<Vec<_>>()
        );

        let reader = Levels::open(tout.path()).unwrap();
        let counts0 = read_coalesced_counts(&reader, 0);
        let mut sorted = counts0.clone();
        sorted.sort_unstable();
        assert_eq!(sorted, vec![1, 6], "point=1, merged chain=6: {counts0:?}");

        // Canonical level: every source row verbatim, all counts 1.
        let canonical = reader.num_levels() - 1;
        let rows = read_level_rows(&reader, canonical);
        assert_eq!(rows.len(), geoms.len());
        for (id, _, _, geom) in &rows {
            assert!(
                near(geom, &mercator(&geoms[*id as usize])),
                "canonical geometry is the source's (never coalesced): {geom:?}"
            );
        }
        assert!(read_coalesced_counts(&reader, canonical)
            .iter()
            .all(|&c| c == 1));
    }

    /// One line wrapped in a `MultiLineString` joins, end to end, as the
    /// plain line does; a true multi-part line beside it does not.
    #[test]
    fn coalesce_joins_one_part_multilinestrings() {
        use geo::MultiLineString;
        let mut plain = fragment_chain_geoms(6);
        // Two parts, the first touching the chain's far end.
        plain.push(Geometry::MultiLineString(MultiLineString::new(vec![
            LineString::from(vec![(0.06, 0.0), (0.16, 0.0)]),
            LineString::from(vec![(0.3, 0.3), (0.4, 0.3)]),
        ])));
        let wrap = |every: usize| -> Vec<Geometry<f64>> {
            let one_part = |(i, g): (usize, &Geometry<f64>)| match g {
                Geometry::LineString(l) if i % every == 0 => {
                    Geometry::MultiLineString(MultiLineString::new(vec![l.clone()]))
                }
                g => g.clone(),
            };
            plain.iter().enumerate().map(one_part).collect()
        };
        let opts = ConvertOptions {
            levels: LevelPlan::ZoomRange {
                min_zoom: 4,
                max_zoom: 10,
            },
            no_auto_rank: true,
            ..ConvertOptions::pre_964()
        };
        let coarse = |geoms: &[Geometry<f64>], streaming: bool| {
            let tin = tempfile::NamedTempFile::new().unwrap();
            let tout = tempfile::NamedTempFile::new().unwrap();
            write_input(tin.path(), geoms, false, None);
            super::super::source::with_eager_input(!streaming, || {
                convert_to_overviews(tin.path(), tout.path(), &opts).unwrap()
            });
            assert!(validate_file(tout.path()).unwrap().is_valid());
            let reader = Levels::open(tout.path()).unwrap();
            let canonical = reader.num_levels() - 1;
            for (id, _, _, geom) in read_level_rows(&reader, canonical) {
                assert!(
                    near(&geom, &mercator(&geoms[id as usize])),
                    "canonical stays verbatim: {geom:?}"
                );
            }
            (
                read_level_rows(&reader, 0),
                read_coalesced_counts(&reader, 0),
            )
        };
        let want = coarse(&plain, true);
        assert!(want.1.contains(&6), "the plain lines chain: {:?}", want.1);
        for every in [1, 2] {
            for streaming in [true, false] {
                assert_eq!(
                    coarse(&wrap(every), streaming),
                    want,
                    "every {every}th wrapped"
                );
            }
        }
    }

    #[test]
    fn coalesce_groups_by_auto_detected_class() {
        // Two touching motorway segments merge; the footway touching the
        // same chain end does not (class mismatch). Extra far-away classed
        // lines trigger the Overture auto-detection vocab gate.
        let mut geoms = vec![
            Geometry::LineString(LineString::from(vec![(0.0, 0.0), (0.1, 0.0)])),
            Geometry::LineString(LineString::from(vec![(0.1, 0.0), (0.2, 0.0)])),
            Geometry::LineString(LineString::from(vec![(0.2, 0.0), (0.2, 0.1)])),
        ];
        let mut classes = vec![Some("motorway"), Some("motorway"), Some("footway")];
        for (i, c) in ["primary", "service", "residential"].iter().enumerate() {
            geoms.push(Geometry::LineString(LineString::from(vec![
                (3.0 + i as f64, 3.0),
                (3.1 + i as f64, 3.05),
            ])));
            classes.push(Some(*c));
        }
        let tin = tempfile::NamedTempFile::new().unwrap();
        let tout = tempfile::NamedTempFile::new().unwrap();
        write_class_input(tin.path(), &geoms, &classes);

        let opts = ConvertOptions {
            levels: LevelPlan::ZoomRange {
                min_zoom: 4,
                max_zoom: 10,
            },
            coalesce_lines: true,
            ..Default::default()
        };
        convert_to_overviews(tin.path(), tout.path(), &opts).unwrap();
        assert_eq!(ranking_mode_of(tout.path()), "auto-overture-roads");

        let reader = Levels::open(tout.path()).unwrap();
        let counts0 = read_coalesced_counts(&reader, 0);
        assert_eq!(
            counts0.iter().filter(|&&c| c == 2).count(),
            1,
            "exactly one 2-segment motorway chain: {counts0:?}"
        );
        assert!(
            counts0.iter().all(|&c| c <= 2),
            "footway never merges into the motorway chain: {counts0:?}"
        );
    }

    #[test]
    fn coalesce_inert_in_partitioning() {
        // Partitioning cannot represent merged chains (§13.5); with
        // coalescing on by default, partitioning conversions proceed
        // WITHOUT it: no coalesced_count column, no coalescing provenance.
        let geoms = fragment_chain_geoms(3);
        let tin = tempfile::NamedTempFile::new().unwrap();
        write_input(tin.path(), &geoms, false, None);

        for streaming in [true, false] {
            super::super::source::with_eager_input(!streaming, || {
                let tout = tempfile::NamedTempFile::new().unwrap();
                let report = convert_to_overviews(
                    tin.path(),
                    tout.path(),
                    &ConvertOptions {
                        mode: Mode::Partitioning,
                        coalesce_lines: true, // the default; explicit for clarity
                        ..Default::default()
                    },
                )
                .unwrap();
                // Feature-once: total rows == input rows, no merging happened.
                assert_eq!(report.total_rows, geoms.len(), "streaming={streaming}");
                let reader = OverviewReader::open(tout.path()).unwrap();
                assert!(
                    reader
                        .meta()
                        .generalization
                        .as_ref()
                        .unwrap()
                        .coalescing
                        .is_none(),
                    "no coalescing provenance in partitioning mode"
                );
                let batch_schema = reader.read_level(0, None).unwrap().next().unwrap().unwrap();
                assert!(
                    batch_schema.schema().index_of("coalesced_count").is_err(),
                    "no coalesced_count column in partitioning mode"
                );
                assert!(validate_file(tout.path()).unwrap().is_valid());
            });
        }
    }

    #[test]
    fn coalesce_renames_existing_coalesced_count_column() {
        // #288: an input already carrying a `coalesced_count` column (case-
        // insensitively) is auto-renamed when coalescing, and is an ordinary
        // passthrough property when coalescing is off.
        let geoms = fragment_chain_geoms(2);
        let n = geoms.len();
        let tin = tempfile::NamedTempFile::new().unwrap();
        {
            let id = Int64Array::from((0..n as i64).collect::<Vec<_>>());
            let cc = arrow_array::Int32Array::from(vec![7i32; n]);
            let geom_arr = build_geometry_array(&geoms);
            let geom_field = geom_arr.data_type().to_field("geometry", true);
            let fields = vec![
                Arc::new(Field::new("id", DataType::Int64, false)),
                Arc::new(Field::new("Coalesced_Count", DataType::Int32, false)),
                Arc::new(geom_field),
            ];
            let columns: Vec<Arc<dyn Array>> =
                vec![Arc::new(id), Arc::new(cc), geom_arr.to_array_ref()];
            let schema = Arc::new(Schema::new(fields));
            let batch = RecordBatch::try_new(schema.clone(), columns).unwrap();
            let gpq_options = GeoParquetWriterOptionsBuilder::default()
                .set_encoding(GeoParquetWriterEncoding::WKB)
                .set_generate_covering(true)
                .build();
            let mut encoder = GeoParquetRecordBatchEncoder::try_new(&schema, &gpq_options).unwrap();
            let target_schema = encoder.target_schema();
            let file = std::fs::File::create(tin.path()).unwrap();
            let mut writer = ArrowWriter::try_new(file, target_schema, None).unwrap();
            writer
                .write(&encoder.encode_record_batch(&batch).unwrap())
                .unwrap();
            writer.append_key_value_metadata(encoder.into_keyvalue().unwrap());
            writer.close().unwrap();
        }

        let tout = tempfile::NamedTempFile::new().unwrap();
        for streaming in [true, false] {
            super::super::source::with_eager_input(!streaming, || {
                convert_to_overviews(
                    tin.path(),
                    tout.path(),
                    &ConvertOptions {
                        coalesce_lines: true,
                        ..Default::default()
                    },
                )
                .unwrap_or_else(|e| {
                    panic!("streaming={streaming}: `Coalesced_Count` must be auto-renamed, got {e}")
                });
                let names = published_names(tout.path());
                assert!(
                    names.iter().any(|n| n == "Coalesced_Count_"),
                    "streaming={streaming}: renamed source column present, names={names:?}"
                );
            });
        }
        // With coalescing disabled the column is an ordinary passthrough
        // property (kept verbatim).
        convert_to_overviews(
            tin.path(),
            tout.path(),
            &ConvertOptions {
                coalesce_lines: false,
                ..Default::default()
            },
        )
        .unwrap();
        let names = published_names(tout.path());
        assert!(
            names.iter().any(|n| n == "Coalesced_Count"),
            "passthrough column kept verbatim, names={names:?}"
        );
    }

    #[test]
    fn coalesce_footer_provenance_recorded() {
        let geoms = fragment_chain_geoms(3);
        let tin = tempfile::NamedTempFile::new().unwrap();
        let tout = tempfile::NamedTempFile::new().unwrap();
        write_input(tin.path(), &geoms, false, None);

        let opts = ConvertOptions {
            coalesce_lines: true,
            coalesce_snap: 1.5,
            coalesce_junction_angle: 30.0,
            coalesce_max_level_rows: Some(123_456),
            ..Default::default()
        };
        convert_to_overviews(tin.path(), tout.path(), &opts).unwrap();
        let reader = Levels::open(tout.path()).unwrap();
        let c = reader
            .meta()
            .generalization
            .as_ref()
            .unwrap()
            .coalescing
            .clone()
            .expect("coalescing provenance recorded");
        assert!(c.enabled);
        assert_eq!(c.snap_tolerance_gsd_factor, 1.5);
        // §13.4 (v0.2.0): junction angle + memory-guard ceiling recorded so
        // the generalization is reproducible from the file alone.
        assert_eq!(c.junction_angle, Some(30.0));
        assert_eq!(c.max_level_rows, Some(123_456));
        assert_eq!(c.coalesced_count_column, "coalesced_count");

        // Opt-out (`--no-coalesce-lines`): no coalescing block recorded.
        let tout_off = tempfile::NamedTempFile::new().unwrap();
        convert_to_overviews(
            tin.path(),
            tout_off.path(),
            &ConvertOptions {
                coalesce_lines: false,
                ..Default::default()
            },
        )
        .unwrap();
        let r_off = Levels::open(tout_off.path()).unwrap();
        assert!(r_off
            .meta()
            .generalization
            .as_ref()
            .unwrap()
            .coalescing
            .is_none());
    }

    #[test]
    fn coalesce_guard_skips_chaining_but_keeps_column() {
        // A max-level-rows guard smaller than the line count: no chaining
        // happens (fragments still vanish at coarse levels) but the schema
        // and provenance stay stable (coalesced_count all 1).
        let geoms = fragment_chain_geoms(6);
        let tin = tempfile::NamedTempFile::new().unwrap();
        let tout = tempfile::NamedTempFile::new().unwrap();
        write_input(tin.path(), &geoms, false, None);

        let opts = ConvertOptions {
            levels: LevelPlan::ZoomRange {
                min_zoom: 4,
                max_zoom: 10,
            },
            no_auto_rank: true,
            coalesce_lines: true,
            coalesce_max_level_rows: Some(2), // < 6 lines → guard trips
            ..Default::default()
        };
        let report = convert_to_overviews(tin.path(), tout.path(), &opts).unwrap();
        assert_eq!(
            report.levels[0].feature_count, 1,
            "guard-skipped run behaves like non-coalesced: {:?}",
            report.levels
        );
        let reader = Levels::open(tout.path()).unwrap();
        for level in 0..reader.num_levels() {
            assert!(read_coalesced_counts(&reader, level)
                .iter()
                .all(|&c| c == 1));
        }
        assert!(validate_file(tout.path()).unwrap().is_valid());
    }

    /// #449: the guard's byte limb. A row count does not bound memory, so
    /// the ceiling also trips on the geometry those rows retain
    /// (`coalesce_max_level_rows × COALESCE_NOMINAL_BYTES_PER_LINE`).
    ///
    /// The streaming engine now enforces the ceiling *while* collecting and
    /// the buffered engine still measures it after the fact, so the two
    /// agreeing here is the proof that the early release changed nothing but
    /// peak RSS.
    #[test]
    fn coalesce_guard_trips_on_geometry_bytes_not_just_rows() {
        // 6 chainable 300-vertex lines: 6 rows, ~29 KiB of retained geometry.
        let geoms: Vec<Geometry<f64>> = (0..6)
            .map(|i| {
                let x0 = i as f64 * 0.01;
                let coords: Vec<(f64, f64)> = (0..300)
                    .map(|k| (x0 + k as f64 * (0.01 / 299.0), 0.0))
                    .collect();
                Geometry::LineString(LineString::from(coords))
            })
            .collect();
        let tin = tempfile::NamedTempFile::new().unwrap();
        write_input(tin.path(), &geoms, false, None);

        let base = ConvertOptions {
            levels: LevelPlan::ZoomRange {
                min_zoom: 4,
                max_zoom: 10,
            },
            no_auto_rank: true,
            coalesce_lines: true,
            read_batch_size: 2,
            ..Default::default()
        };

        // 6 rows fit a 1000-row ceiling and ~29 KiB fits its 500 KiB byte
        // limb: the fragments chain into one visible artery.
        let roomy = ConvertOptions {
            coalesce_max_level_rows: Some(1000),
            ..base.clone()
        };
        let t_roomy = tempfile::NamedTempFile::new().unwrap();
        convert_to_overviews(tin.path(), t_roomy.path(), &roomy).unwrap();
        let r_roomy = Levels::open(t_roomy.path()).unwrap();
        assert!(
            read_coalesced_counts(&r_roomy, 0).iter().any(|&c| c > 1),
            "inside both limbs the chain must form"
        );
        assert_streaming_equivalent(tin.path(), &roomy);

        // 6 rows still fit a 40-row ceiling — but ~29 KiB does not fit its
        // 40 × 512 = 20 KiB byte limb, so coalescing is skipped.
        let tight = ConvertOptions {
            coalesce_max_level_rows: Some(40),
            ..base.clone()
        };
        let t_tight = tempfile::NamedTempFile::new().unwrap();
        convert_to_overviews(tin.path(), t_tight.path(), &tight).unwrap();
        let r_tight = Levels::open(t_tight.path()).unwrap();
        for level in 0..r_tight.num_levels() {
            assert!(
                read_coalesced_counts(&r_tight, level)
                    .iter()
                    .all(|&c| c == 1),
                "byte limb must skip chaining at level {level}"
            );
        }
        assert!(validate_file(t_tight.path()).unwrap().is_valid());
        assert_streaming_equivalent(tin.path(), &tight);
    }

    /// "Never guard" (`usize::MAX`) still skips coalescing on more lines than
    /// one level's chaining can index, rather than reaching the join's u32
    /// packing (#851 review). Totals only: no lines are built.
    #[test]
    fn coalesce_guard_caps_rows_at_what_chaining_can_index() {
        let options = ConvertOptions {
            coalesce_lines: true,
            coalesce_max_level_rows: Some(usize::MAX),
            ..ConvertOptions::default()
        };
        let cap = super::super::coalesce::MAX_CHAIN_LINES;
        let diagnostics = crate::diagnostics::Diagnostics::default();
        let budget = super::super::memory::MemoryBudget::with_available(Some(1));
        assert!(coalesce_effective(&options, &budget, cap, 0, &diagnostics));
        assert!(!coalesce_effective(
            &options,
            &budget,
            cap + 1,
            0,
            &diagnostics
        ));
    }

    /// #964: with no ceiling named, a join above the old 2M ceiling must fit
    /// the run's memory, and `bounded` keeps that ceiling. A named one joins.
    #[test]
    fn an_unnamed_coalesce_ceiling_yields_to_memory() {
        // The review's input: 9.5M lines of 8 vertices.
        let (lines, bytes) = (9_500_000, 9_500_000 * (56 + 8 * 16));
        let joins = |rows, profile, gib: u64, lines, bytes| {
            let options = ConvertOptions {
                coalesce_max_level_rows: rows,
                profile,
                ..ConvertOptions::default()
            };
            let budget = super::super::memory::MemoryBudget::with_available(Some(gib << 30));
            let diagnostics = crate::diagnostics::Diagnostics::default();
            let joins = coalesce_effective(&options, &budget, lines, bytes, &diagnostics);
            (joins, diagnostics.snapshot())
        };
        use MemoryProfile::{Auto, Bounded, Speed};
        let (joined, warnings) = joins(None, Auto, 4, lines, bytes);
        assert!(!joined);
        let text = format!("{warnings:?}");
        assert!(text.contains("--coalesce-max-level-rows"), "{text}");
        assert!(joins(None, Auto, 30, lines, bytes).0);
        assert!(joins(None, Speed, 4, lines, bytes).0);
        assert!(!joins(None, Bounded, 100, lines, bytes).0);
        assert!(joins(Some(10_000_000), Bounded, 4, lines, bytes).0);
        // At the old ceiling the join never asks for memory, as before.
        assert!(joins(None, Bounded, 1, 2_000_000, 1_024_000_000).0);
        assert!(joins(None, Auto, 1, 2_000_000, 1_024_000_000).0);
        // Both limbs of the default ceiling still hold.
        assert!(!joins(None, Auto, 1000, 10_000_001, 0).0);
    }

    /// #569 review: the skip warning names the limb that tripped and prints
    /// small ceilings in units that keep them distinguishable.
    #[test]
    fn coalesce_skipped_message_names_the_tripped_limb() {
        let rows = coalesce_skipped_message(9, 700, 8, 8 * 512);
        assert!(rows.contains("the line-count limb"), "{rows}");
        assert!(
            rows.contains("700 B of modelled geometry (ceiling 4.00 KiB"),
            "{rows}"
        );

        let bytes = coalesce_skipped_message(6, 29_136, 40, 40 * 512);
        assert!(bytes.contains("the retained-geometry limb"), "{bytes}");
        assert!(
            bytes.contains("28.5 KiB") && bytes.contains("20.0 KiB"),
            "{bytes}"
        );

        let both = coalesce_skipped_message(3_000_000, 2 << 30, 2_000_000, 1_024_000_000);
        assert!(
            both.contains("line count AND retained-geometry limbs"),
            "{both}"
        );
        assert!(
            both.contains("2.00 GiB") && both.contains("977 MiB"),
            "{both}"
        );

        // Never "1 MiB … ceiling 1 MiB": a total just over its ceiling
        // falls back to exact bytes when the rounded units would collide.
        let close = coalesce_skipped_message(2, 1_048_577, 2048, 1_048_576);
        assert!(
            close.contains("1048577 B") && close.contains("1048576 B"),
            "{close}"
        );
        assert_ne!(human_bytes(1_100_000), human_bytes(1_048_576));
        assert_eq!(human_bytes(0), "0 B");
        assert_eq!(human_bytes(1023), "1023 B");
        assert_eq!(human_bytes(1024), "1.00 KiB");
    }

    #[test]
    fn streaming_matches_in_memory_coalescing() {
        // Coalescing must be byte-equivalent between the streaming and
        // in-memory pipelines, including with tiny read batches (chain reps
        // scattered across batch boundaries).
        let geoms = fragment_chain_geoms(6);
        let tin = tempfile::NamedTempFile::new().unwrap();
        write_input(tin.path(), &geoms, false, None);

        let base = ConvertOptions {
            levels: LevelPlan::ZoomRange {
                min_zoom: 4,
                max_zoom: 10,
            },
            no_auto_rank: true,
            coalesce_lines: true,
            read_batch_size: 2,
            ..Default::default()
        };
        assert_streaming_equivalent(tin.path(), &base);

        // Explicitly compare coalesced_count per level too.
        let mem_out = tempfile::NamedTempFile::new().unwrap();
        let stream_out = tempfile::NamedTempFile::new().unwrap();
        super::super::source::with_eager_input(true, || {
            convert_to_overviews(tin.path(), mem_out.path(), &base)
        })
        .unwrap();
        convert_to_overviews(tin.path(), stream_out.path(), &base).unwrap();
        let mr = Levels::open(mem_out.path()).unwrap();
        let sr = Levels::open(stream_out.path()).unwrap();
        for level in 0..mr.num_levels() {
            assert_eq!(
                read_coalesced_counts(&mr, level),
                read_coalesced_counts(&sr, level),
                "level {level} coalesced_count differs"
            );
        }
    }

    #[test]
    fn streaming_matches_in_memory_coalescing_with_class_groups() {
        // Same equivalence with the auto-detected class ranking driving the
        // compatibility groups (interner parity across batch boundaries).
        let mut geoms = vec![
            Geometry::LineString(LineString::from(vec![(0.0, 0.0), (0.1, 0.0)])),
            Geometry::LineString(LineString::from(vec![(0.1, 0.0), (0.2, 0.0)])),
            Geometry::LineString(LineString::from(vec![(0.2, 0.0), (0.2, 0.1)])),
        ];
        let mut classes = vec![Some("motorway"), Some("motorway"), Some("footway")];
        for (i, c) in ["primary", "service", "residential", "trunk"]
            .iter()
            .enumerate()
        {
            geoms.push(Geometry::LineString(LineString::from(vec![
                (3.0 + i as f64, 3.0),
                (3.1 + i as f64, 3.05),
            ])));
            classes.push(Some(*c));
        }
        let tin = tempfile::NamedTempFile::new().unwrap();
        write_class_input(tin.path(), &geoms, &classes);

        let base = ConvertOptions {
            levels: LevelPlan::ZoomRange {
                min_zoom: 4,
                max_zoom: 10,
            },
            coalesce_lines: true,
            read_batch_size: 2,
            ..Default::default()
        };
        let mem_out = tempfile::NamedTempFile::new().unwrap();
        let stream_out = tempfile::NamedTempFile::new().unwrap();
        super::super::source::with_eager_input(true, || {
            convert_to_overviews(tin.path(), mem_out.path(), &base)
        })
        .unwrap();
        convert_to_overviews(tin.path(), stream_out.path(), &base).unwrap();
        assert_eq!(
            overviews_footer_json(mem_out.path()),
            overviews_footer_json(stream_out.path())
        );
        let mr = Levels::open(mem_out.path()).unwrap();
        let sr = Levels::open(stream_out.path()).unwrap();
        assert_eq!(mr.num_levels(), sr.num_levels());
        for level in 0..mr.num_levels() {
            assert_eq!(
                read_coalesced_counts(&mr, level),
                read_coalesced_counts(&sr, level),
                "level {level} coalesced_count differs"
            );
        }
    }

    #[test]
    fn sort_key_column_missing_errors() {
        let geoms = synthetic_geometries();
        let tin = tempfile::NamedTempFile::new().unwrap();
        let tout = tempfile::NamedTempFile::new().unwrap();
        write_input(tin.path(), &geoms, false, None);

        let opts = ConvertOptions {
            sort_key: Some("nonexistent".to_string()),
            ..Default::default()
        };
        let err = convert_to_overviews(tin.path(), tout.path(), &opts).unwrap_err();
        assert!(matches!(err, ConvertError::SortKeyColumnMissing { .. }));
    }

    // ========================================================================
    // Bbox row-group filtering tests (#102)
    // ========================================================================

    /// Fixture writers shared with `overview::stream`'s tests (#422).
    use super::super::testutil::{write_multi_rg_input, write_multi_rg_input_with_crs};

    /// One 1-degree segment per row group along lat 10, from lng -60 to 60
    /// (one chain at the coarse levels, its rep far west of a z4 shard at
    /// lng 22.5..45), and the plan a coarse job capped at z3 saves for it.
    fn coarse_plan_over_one_chain() -> (tempfile::TempDir, PathBuf, LevelPlan, PathBuf) {
        use geo::{coord, LineString};

        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("in.parquet");
        let segments: Vec<Geometry<f64>> = (-60..60)
            .map(|x| {
                let x = f64::from(x);
                Geometry::LineString(LineString::new(vec![
                    coord! { x: x, y: 10.0 },
                    coord! { x: x + 1.0, y: 10.0 },
                ]))
            })
            .collect();
        super::super::testutil::write_one_row_groups(&input, &segments, true, None);
        let levels = LevelPlan::ZoomRange {
            min_zoom: 0,
            max_zoom: 7,
        };
        let plan = dir.path().join("convert.plan");
        convert_to_overviews(
            &input,
            dir.path().join("coarse.parquet"),
            &ConvertOptions {
                levels: levels.clone(),
                zoom_ceiling: Some(5),
                save_plan: Some(plan.clone()),
                ..Default::default()
            },
        )
        .unwrap();
        (dir, input, levels, plan)
    }

    /// #546 review: a data shard whose coalesced chains widen its read
    /// selection must build the same overview from the eager (test-only)
    /// input as from the stream. The chain's rep lies in a row group west of,
    /// and before, the ones the shard's window selects.
    #[test]
    fn shard_chain_widening_matches_on_eager_and_streaming_input() {
        let (dir, input, levels, plan) = coarse_plan_over_one_chain();
        // The z6 tile over lng 39.4..45: its window (nine pivot tiles of
        // margin, #768) stops at lng -11.3, east of the chain's start.
        let id = crate::pmtiles_writer::tile_id(6, 39, 30);
        let shard = ConvertOptions {
            levels,
            plan: Some(plan),
            shard: Some(crate::shard::TileRange::new(6, id, id).unwrap()),
            ..Default::default()
        };
        let build = |eager: bool| {
            let out = dir.path().join(format!("shard-{eager}.parquet"));
            super::super::source::with_eager_input(eager, || {
                convert_to_overviews(&input, &out, &shard).unwrap()
            });
            let reader = Levels::open(&out).unwrap();
            (0..reader.num_levels())
                .flat_map(|l| reader.read_level(l, None).unwrap().map(|b| b.unwrap()))
                .collect::<Vec<RecordBatch>>()
        };
        let streaming = build(false);
        let chains = streaming
            .iter()
            .filter_map(|b| b.column_by_name("coalesced_count"))
            .flat_map(|c| {
                c.as_any()
                    .downcast_ref::<arrow_array::Int32Array>()
                    .unwrap()
                    .values()
                    .to_vec()
            })
            .filter(|&n| n > 1)
            .count();
        assert!(chains > 0, "the shard must carry merged chains");
        assert_eq!(build(true), streaming);
        // Levels below the pivot are not the shard's to export, so their
        // emptiness is not the shard's to warn about.
        let report = convert_to_overviews(&input, dir.path().join("s.parquet"), &shard).unwrap();
        let empty: Vec<&String> = report
            .diagnostics
            .iter()
            .filter_map(|d| match d {
                crate::diagnostics::Diagnostic::Advisory { message, .. }
                    if message.contains("became empty") =>
                {
                    Some(message)
                }
                _ => None,
            })
            .collect();
        assert!(empty.is_empty(), "{empty:#?}");
    }

    /// A data shard takes its coalesce chains from the plan instead of
    /// rebuilding them from the whole dataset's lines (#546 review: the
    /// rebuild cost every shard 70–100% of a single machine's peak). A
    /// count planted in the plan comes out in the shard's output.
    #[test]
    fn shard_takes_its_chains_from_the_plan() {
        let (dir, input, levels, plan_path) = coarse_plan_over_one_chain();
        let mut plan = super::super::plan_state::ConvertPlan::load(&plan_path).unwrap();
        let chains = plan.chains.as_mut().expect("the plan carries the chains");
        assert!(
            chains.entries.iter().any(|c| c.level >= 6),
            "chains above the coarse job's ceiling are saved too"
        );
        for c in &mut chains.entries {
            c.count = 777;
        }
        plan.save(&plan_path).unwrap();

        let id = crate::pmtiles_writer::tile_id(6, 39, 30);
        let out = dir.path().join("shard.parquet");
        convert_to_overviews(
            &input,
            &out,
            &ConvertOptions {
                levels,
                plan: Some(plan_path),
                shard: Some(crate::shard::TileRange::new(6, id, id).unwrap()),
                ..Default::default()
            },
        )
        .unwrap();
        let reader = Levels::open(&out).unwrap();
        let counts: Vec<i32> = (0..reader.num_levels())
            .flat_map(|l| reader.read_level(l, None).unwrap().map(|b| b.unwrap()))
            .filter_map(|b| b.column_by_name("coalesced_count").cloned())
            .flat_map(|c| {
                c.as_any()
                    .downcast_ref::<arrow_array::Int32Array>()
                    .unwrap()
                    .values()
                    .to_vec()
            })
            .collect();
        assert!(counts.contains(&777), "{counts:?}");
    }

    /// Read all ids from all levels of an overview file.
    fn read_all_ids(reader: &Levels) -> Vec<i64> {
        use arrow_array::cast::AsArray;
        let mut ids = Vec::new();
        for level in 0..reader.num_levels() {
            let rdr = reader.read_level(level, None).unwrap();
            for batch in rdr {
                let batch = batch.unwrap();
                let col = batch
                    .column(batch.schema().index_of("id").unwrap())
                    .as_primitive::<arrow_array::types::Int64Type>();
                ids.extend(col.iter().flatten());
            }
        }
        ids.sort_unstable();
        ids.dedup();
        ids
    }

    #[test]
    fn bbox_filter_matches_posthoc_filter() {
        // 4 row groups with points at (0,0), (10,10), (20,20), (30,30).
        // A bbox around (10,10) should keep only id=1.
        let coords = vec![(0.0, 0.0), (10.0, 10.0), (20.0, 20.0), (30.0, 30.0)];
        let tin = tempfile::NamedTempFile::new().unwrap();
        write_multi_rg_input(tin.path(), &coords, true);

        // Full unfiltered conversion.
        let tout_full = tempfile::NamedTempFile::new().unwrap();
        let opts_full = ConvertOptions {
            mode: Mode::Duplicating,
            levels: LevelPlan::ZoomRange {
                min_zoom: 6,
                max_zoom: 6,
            },
            ..Default::default()
        };
        let report_full = convert_to_overviews(tin.path(), tout_full.path(), &opts_full).unwrap();
        assert_eq!(report_full.row_groups_total, 4);
        assert_eq!(report_full.row_groups_read, 4);
        let reader_full = Levels::open(tout_full.path()).unwrap();
        let ids_full = read_all_ids(&reader_full);

        // Bbox-filtered conversion: keep only (10,10).
        let tout_bbox = tempfile::NamedTempFile::new().unwrap();
        let opts_bbox = ConvertOptions {
            bbox: Some([9.0, 9.0, 11.0, 11.0]),
            ..opts_full.clone()
        };
        let report_bbox = convert_to_overviews(tin.path(), tout_bbox.path(), &opts_bbox).unwrap();
        // The bbox intersects only one row group, so pruning should fire.
        assert_eq!(report_bbox.row_groups_total, 4);
        assert_eq!(report_bbox.source_row_ranges, vec![(1, 2)]);
        assert!(report_bbox.source_losses.is_empty());
        assert_eq!(
            report_bbox.row_groups_read, 1,
            "bbox pruning did not fire: read {} row groups",
            report_bbox.row_groups_read
        );
        let reader_bbox = Levels::open(tout_bbox.path()).unwrap();
        let ids_bbox = read_all_ids(&reader_bbox);
        assert_eq!(ids_bbox, vec![1], "bbox filter kept wrong ids");

        // Correctness: filtered == unfiltered then post-hoc filtered.
        let ids_posthoc: Vec<i64> = ids_full
            .into_iter()
            .filter(|&id| {
                let (x, y) = coords[id as usize];
                (9.0..=11.0).contains(&x) && (9.0..=11.0).contains(&y)
            })
            .collect();
        assert_eq!(ids_bbox, ids_posthoc);
    }

    #[test]
    fn loss_row_addresses_survive_footer_pruning_and_saved_plan_replay() {
        let input = tempfile::NamedTempFile::new().unwrap();
        crate::overview::testutil::write_input_with_f64_row_groups(
            input.path(),
            &[
                Some(Geometry::Point(Point::new(1.0, 1.0))),
                Some(Geometry::Point(Point::new(2.0, 2.0))),
                None,
                Some(Geometry::Point(Point::new(3.0, 3.0))),
            ],
            "keep",
            &[0.0, 0.0, 1.0, 1.0],
            Some(2),
        );
        let dir = tempfile::tempdir().unwrap();
        let plan = dir.path().join("convert.plan");
        let options = ConvertOptions {
            filter: Some("keep > 0".into()),
            save_plan: Some(plan.clone()),
            levels: LevelPlan::ZoomRange {
                min_zoom: 6,
                max_zoom: 6,
            },
            coalesce_lines: false,
            ..Default::default()
        };
        let fresh =
            convert_to_overviews(input.path(), dir.path().join("fresh.parquet"), &options).unwrap();
        let replay = convert_to_overviews(
            input.path(),
            dir.path().join("replay.parquet"),
            &ConvertOptions {
                save_plan: None,
                plan: Some(plan),
                ..options
            },
        )
        .unwrap();
        assert_eq!(fresh.input_rows, 2);
        assert_eq!(fresh.row_groups_read, 1);
        assert_eq!(fresh.source_row_ranges, vec![(2, 4)]);
        assert_eq!(fresh.source_losses.len(), 1);
        assert_eq!(fresh.source_losses.iter().next().unwrap().unwrap().id, 2);
        assert_eq!(fresh.source_losses, replay.source_losses);
        assert_eq!(fresh.source_row_ranges, replay.source_row_ranges);
    }

    #[test]
    fn bbox_rejections_are_accounted_for_in_scanned_domain() {
        let input = tempfile::NamedTempFile::new().unwrap();
        crate::overview::testutil::write_input(
            input.path(),
            &[
                Some(Geometry::Point(Point::new(0.0, 0.0))),
                Some(Geometry::Point(Point::new(30.0, 30.0))),
                Some(Geometry::Point(Point::new(1.0, 1.0))),
            ],
            false,
            None,
        );
        let output = tempfile::NamedTempFile::new().unwrap();
        let report = convert_to_overviews(
            input.path(),
            output.path(),
            &ConvertOptions {
                bbox: Some([-2.0, -2.0, 2.0, 2.0]),
                levels: LevelPlan::ZoomRange {
                    min_zoom: 6,
                    max_zoom: 6,
                },
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(report.input_rows, 3);
        assert_eq!(report.input_features, 2);
        assert_eq!(report.source_losses.len(), 1);
        assert_eq!(report.source_losses.iter().next().unwrap().unwrap().id, 1);
        assert_eq!(
            report.source_losses.iter().next().unwrap().unwrap().cause,
            crate::diagnostics::SourceLossCause::OutsideBbox
        );
    }

    fn write_mask(dir: &tempfile::TempDir, geojson: &str) -> super::super::mask::MaskSource {
        let path = dir.path().join("mask.geojson");
        std::fs::write(&path, geojson).unwrap();
        super::super::mask::MaskSource::Path(path)
    }

    /// #826: a concave mask keeps exactly the features that intersect it,
    /// not every feature in its bbox, and accounts for the rest.
    #[test]
    fn mask_keeps_only_intersecting_features() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("in.parquet");
        crate::overview::testutil::write_input(
            &input,
            &[
                Some(Geometry::Point(Point::new(1.0, 1.0))),   // inside
                Some(Geometry::Point(Point::new(3.0, 3.0))),   // in the notch
                Some(Geometry::Point(Point::new(30.0, 30.0))), // outside the bbox
                Some(Geometry::Point(Point::new(2.0, 3.0))),   // on the edge
            ],
            false,
            None,
        );
        let mask = write_mask(
            &dir,
            r#"{"type":"Polygon","coordinates":[[[0,0],[4,0],[4,2],[2,2],[2,4],[0,4],[0,0]]]}"#,
        );
        let report = convert_to_overviews(
            &input,
            dir.path().join("out.parquet"),
            &ConvertOptions {
                mask: Some(mask),
                levels: LevelPlan::ZoomRange {
                    min_zoom: 6,
                    max_zoom: 6,
                },
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(report.input_features, 2);
        let lost: Vec<_> = report
            .source_losses
            .iter()
            .map(|l| {
                let l = l.unwrap();
                (l.id, l.cause)
            })
            .collect();
        assert_eq!(
            lost,
            [
                (1, crate::diagnostics::SourceLossCause::OutsideMask),
                (2, crate::diagnostics::SourceLossCause::OutsideMask),
            ]
        );
        // Masked rows are not reported as unusable geometry.
        assert!(
            !report.diagnostics.iter().any(|d| matches!(
                d,
                crate::diagnostics::Diagnostic::UnusableGeometry { count, .. } if *count > 0
            )),
            "{:?}",
            report.diagnostics
        );
    }

    /// #826: the mask's bbox prunes row groups as `--bbox` does.
    #[test]
    fn mask_prunes_row_groups_by_its_bbox() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("in.parquet");
        write_multi_rg_input(&input, &[(0.0, 0.0), (10.0, 10.0), (20.0, 20.0)], true);
        let mask = write_mask(
            &dir,
            r#"{"type":"Polygon","coordinates":[[[9,9],[11,9],[11,11],[9,9]]]}"#,
        );
        let report = convert_to_overviews(
            &input,
            dir.path().join("out.parquet"),
            &ConvertOptions {
                mask: Some(mask),
                levels: LevelPlan::ZoomRange {
                    min_zoom: 6,
                    max_zoom: 6,
                },
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(report.row_groups_read, 1);
        assert_eq!(report.input_features, 1);
    }

    /// #826: `--bbox` and `--mask` each keep their ±360° copies (#643): a
    /// 0..360 mask and a -180..180 bbox both reach a feature at lng 200.
    #[test]
    fn mask_and_bbox_each_match_wrapped_copies() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("in.parquet");
        write_multi_rg_input(&input, &[(200.0, 10.0)], true);
        let mask = write_mask(
            &dir,
            r#"{"type":"Polygon","coordinates":[[[199,9],[201,9],[201,11],[199,11],[199,9]]]}"#,
        );
        let report = convert_to_overviews(
            &input,
            dir.path().join("out.parquet"),
            &ConvertOptions {
                mask: Some(mask),
                bbox: Some([-161.0, 9.0, -159.0, 11.0]),
                levels: LevelPlan::ZoomRange {
                    min_zoom: 6,
                    max_zoom: 6,
                },
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(report.input_features, 1);
    }

    /// #670: a lon/lat mask on an EPSG:3857 input is converted to metres.
    #[test]
    fn mask_in_another_crs_is_converted() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("in.parquet");
        let md = geoarrow::datatypes::Metadata::new(
            geoarrow::datatypes::Crs::from_projjson(serde_json::json!({
                "type": "ProjectedCRS",
                "name": "WGS 84 / Pseudo-Mercator",
                "id": { "authority": "EPSG", "code": 3857 }
            })),
            None,
        );
        crate::overview::testutil::write_multi_rg_input_with_crs(
            &input,
            &[(1000.0, 1000.0)],
            true,
            Some(md),
        );
        let mask = write_mask(
            &dir,
            r#"{"type":"Polygon","coordinates":[[[0,0],[1,0],[1,1],[0,1],[0,0]]]}"#,
        );
        let report = convert_to_overviews(
            &input,
            dir.path().join("out.parquet"),
            &ConvertOptions {
                mask: Some(mask),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(report.input_features, 1);
    }

    /// #826: an unusable mask is refused by validation, before any input I/O.
    #[test]
    fn unusable_mask_is_refused_by_validation() {
        let dir = tempfile::tempdir().unwrap();
        let mask = write_mask(&dir, r#"{"type":"Point","coordinates":[0,0]}"#);
        let opts = ConvertOptions {
            mask: Some(mask),
            ..Default::default()
        };
        let err = opts.validate().expect_err("a point mask is refused");
        assert_eq!(crate::Classify::kind(&err), crate::ErrorKind::Usage);
    }

    #[test]
    fn bbox_filter_stats_free_degradation() {
        // Same layout but WITHOUT covering column (stats-free input).
        let coords = vec![(0.0, 0.0), (10.0, 10.0), (20.0, 20.0), (30.0, 30.0)];
        let tin = tempfile::NamedTempFile::new().unwrap();
        write_multi_rg_input(tin.path(), &coords, false);

        let tout = tempfile::NamedTempFile::new().unwrap();
        let opts = ConvertOptions {
            mode: Mode::Duplicating,
            levels: LevelPlan::ZoomRange {
                min_zoom: 6,
                max_zoom: 6,
            },
            bbox: Some([9.0, 9.0, 11.0, 11.0]),
            ..Default::default()
        };
        let report = convert_to_overviews(tin.path(), tout.path(), &opts).unwrap();
        // Without stats, all row groups are read (graceful degradation).
        assert_eq!(report.row_groups_total, 4);
        assert_eq!(
            report.row_groups_read, 4,
            "stats-free should read all row groups"
        );
        assert_eq!(report.input_rows, 4);
        assert_eq!(
            report
                .source_losses
                .iter()
                .map(|l| l.unwrap().id)
                .collect::<Vec<_>>(),
            vec![0, 2, 3]
        );
        // Exact per-feature filter still applies: only id=1 survives.
        let reader = Levels::open(tout.path()).unwrap();
        let ids = read_all_ids(&reader);
        assert_eq!(ids, vec![1], "exact filter did not apply");
    }

    #[test]
    fn bbox_filter_nothing_intersects() {
        let coords = vec![(0.0, 0.0), (10.0, 10.0)];
        let tin = tempfile::NamedTempFile::new().unwrap();
        write_multi_rg_input(tin.path(), &coords, true);

        let tout = tempfile::NamedTempFile::new().unwrap();
        let opts = ConvertOptions {
            mode: Mode::Duplicating,
            levels: LevelPlan::ZoomRange {
                min_zoom: 6,
                max_zoom: 6,
            },
            bbox: Some([100.0, 100.0, 110.0, 110.0]), // far away
            ..Default::default()
        };
        let err = convert_to_overviews(tin.path(), tout.path(), &opts).unwrap_err();
        // No features survive → NoData error.
        assert!(
            matches!(err, ConvertError::NoData),
            "expected NoData, got {err:?}"
        );
    }

    #[test]
    fn bbox_filter_everything_intersects() {
        let coords = vec![(0.0, 0.0), (10.0, 10.0)];
        let tin = tempfile::NamedTempFile::new().unwrap();
        write_multi_rg_input(tin.path(), &coords, true);

        // Full conversion (no bbox).
        let tout_full = tempfile::NamedTempFile::new().unwrap();
        let opts_full = ConvertOptions {
            mode: Mode::Duplicating,
            levels: LevelPlan::ZoomRange {
                min_zoom: 6,
                max_zoom: 6,
            },
            ..Default::default()
        };
        let _report_full = convert_to_overviews(tin.path(), tout_full.path(), &opts_full).unwrap();
        let reader_full = Levels::open(tout_full.path()).unwrap();
        let ids_full = read_all_ids(&reader_full);

        // Bbox containing everything.
        let tout_bbox = tempfile::NamedTempFile::new().unwrap();
        let opts_bbox = ConvertOptions {
            bbox: Some([-1.0, -1.0, 11.0, 11.0]),
            ..opts_full.clone()
        };
        let report_bbox = convert_to_overviews(tin.path(), tout_bbox.path(), &opts_bbox).unwrap();
        // All row groups intersect, so row_groups_read == row_groups_total.
        assert_eq!(report_bbox.row_groups_read, report_bbox.row_groups_total);
        let reader_bbox = Levels::open(tout_bbox.path()).unwrap();
        let ids_bbox = read_all_ids(&reader_bbox);
        assert_eq!(ids_bbox, ids_full);
    }

    // ========================================================================
    // Attribute filter tests (#315)
    // ========================================================================

    /// Fixture writer shared with `overview::stream`'s tests (#422).
    use super::super::testutil::{write_multi_rg_attr_input, AttrRow};

    /// Rows: (0,0)/0.1/soy, (10,10)/0.9/corn, (20,20)/0.85/soy, (30,30)/null/rice.
    fn attr_rows() -> Vec<AttrRow> {
        vec![
            ((0.0, 0.0), Some(0.1), Some("soy")),
            ((10.0, 10.0), Some(0.9), Some("corn")),
            ((20.0, 20.0), Some(0.85), Some("soy")),
            ((30.0, 30.0), None, Some("rice")),
        ]
    }

    fn attr_opts() -> ConvertOptions {
        ConvertOptions {
            mode: Mode::Duplicating,
            levels: LevelPlan::ZoomRange {
                min_zoom: 6,
                max_zoom: 6,
            },
            ..Default::default()
        }
    }

    /// `--filter "confidence > 0.8"` keeps only the matching features
    /// (null confidence drops per SQL three-valued logic) AND prunes the
    /// non-matching row groups via column statistics — in both the streaming
    /// and in-memory engines.
    #[test]
    fn attribute_filter_matches_posthoc_and_prunes_row_groups() {
        let tin = tempfile::NamedTempFile::new().unwrap();
        write_multi_rg_attr_input(tin.path(), &attr_rows());

        for streaming in [true, false] {
            super::super::source::with_eager_input(!streaming, || {
                let tout = tempfile::NamedTempFile::new().unwrap();
                let opts = ConvertOptions {
                    filter: Some("confidence > 0.8".to_string()),
                    ..attr_opts()
                };
                let report = convert_to_overviews(tin.path(), tout.path(), &opts).unwrap();
                assert_eq!(report.row_groups_total, 4, "streaming={streaming}");
                // RG0 (0.1) and RG3 (all-null) are provably non-matching by stats.
                assert_eq!(
                    report.row_groups_read, 2,
                    "stats pushdown did not fire (streaming={streaming})"
                );
                let ids = read_all_ids(&Levels::open(tout.path()).unwrap());
                assert_eq!(ids, vec![1, 2], "streaming={streaming}");
            });
        }
    }

    /// `--filter` composes with `--bbox`: row-group selections intersect and
    /// the per-feature filters both apply.
    #[test]
    fn attribute_filter_composes_with_bbox() {
        let tin = tempfile::NamedTempFile::new().unwrap();
        write_multi_rg_attr_input(tin.path(), &attr_rows());

        for streaming in [true, false] {
            super::super::source::with_eager_input(!streaming, || {
                let tout = tempfile::NamedTempFile::new().unwrap();
                let opts = ConvertOptions {
                    // bbox keeps (10,10) and (20,20); filter keeps 0.9 and 0.85;
                    // combined with bbox tightened to exclude (20,20): only id=1.
                    bbox: Some([9.0, 9.0, 11.0, 11.0]),
                    filter: Some("confidence > 0.8".to_string()),
                    ..attr_opts()
                };
                let report = convert_to_overviews(tin.path(), tout.path(), &opts).unwrap();
                assert_eq!(
                    report.row_groups_read, 1,
                    "bbox+filter selection must intersect (streaming={streaming})"
                );
                let ids = read_all_ids(&Levels::open(tout.path()).unwrap());
                assert_eq!(ids, vec![1], "streaming={streaming}");
            });
        }
    }

    /// #643: export draws a feature stored at lng 200 at lng -160 (#342), so
    /// a western-hemisphere `--bbox` must select it from a 0..360 dataset, in
    /// the row-group prune and the per-feature filter of both engines.
    #[test]
    fn bbox_selects_0_360_features_from_the_western_hemisphere() {
        let coords = vec![(190.0, 10.0), (200.0, 20.0), (350.0, 30.0)];
        let tin = tempfile::NamedTempFile::new().unwrap();
        write_multi_rg_input(tin.path(), &coords, true);
        let bbox = [-165.0, 15.0, -155.0, 25.0];

        for streaming in [true, false] {
            super::super::source::with_eager_input(!streaming, || {
                let tout = tempfile::NamedTempFile::new().unwrap();
                let opts = ConvertOptions {
                    mode: Mode::Duplicating,
                    levels: LevelPlan::ZoomRange {
                        min_zoom: 6,
                        max_zoom: 6,
                    },
                    bbox: Some(bbox),
                    ..Default::default()
                };
                let report = convert_to_overviews(tin.path(), tout.path(), &opts)
                    .unwrap_or_else(|e| panic!("streaming={streaming}: {e}"));
                assert_eq!(
                    report.row_groups_read, 1,
                    "streaming={streaming}: the prune must keep exactly the wrapped group"
                );
                let ids = read_all_ids(&Levels::open(tout.path()).unwrap());
                // Post-hoc: the feature shifted -360° lies in the bbox.
                let posthoc: Vec<i64> = (0..coords.len() as i64)
                    .filter(|&id| {
                        let (x, y) = coords[id as usize];
                        (bbox[0]..=bbox[2]).contains(&(x - 360.0))
                            && (bbox[1]..=bbox[3]).contains(&y)
                    })
                    .collect();
                assert_eq!(posthoc, vec![1]);
                assert_eq!(ids, posthoc, "streaming={streaming}");
            });
        }
    }

    /// #643, the other direction: a bbox written past +180° selects a feature
    /// stored just west of the antimeridian.
    #[test]
    fn bbox_past_180_selects_features_stored_at_negative_longitudes() {
        let coords = vec![(-175.0, 0.0), (10.0, 0.0)];
        let tin = tempfile::NamedTempFile::new().unwrap();
        write_multi_rg_input(tin.path(), &coords, true);
        for streaming in [true, false] {
            super::super::source::with_eager_input(!streaming, || {
                let tout = tempfile::NamedTempFile::new().unwrap();
                let opts = ConvertOptions {
                    mode: Mode::Duplicating,
                    levels: LevelPlan::ZoomRange {
                        min_zoom: 6,
                        max_zoom: 6,
                    },
                    bbox: Some([170.0, -1.0, 190.0, 1.0]),
                    ..Default::default()
                };
                let report = convert_to_overviews(tin.path(), tout.path(), &opts)
                    .unwrap_or_else(|e| panic!("streaming={streaming}: {e}"));
                assert_eq!(report.row_groups_read, 1, "streaming={streaming}");
                let ids = read_all_ids(&Levels::open(tout.path()).unwrap());
                assert_eq!(ids, vec![0], "streaming={streaming}");
            });
        }
    }

    /// #643 in EPSG:3857: the same wrap, one world width (2 × 20037508.34 m)
    /// at a time. The bbox is in degrees and meets metre statistics.
    #[test]
    fn bbox_wrap_applies_to_pseudo_mercator() {
        let metres: Vec<(f64, f64)> = [(200.0, 10.0), (300.0, 10.0)]
            .iter()
            .map(|&(lon, lat)| crate::world::lnglat_to_metres(lon, lat))
            .collect();
        let projjson = serde_json::json!({
            "type": "ProjectedCRS",
            "name": "WGS 84 / Pseudo-Mercator",
            "id": { "authority": "EPSG", "code": 3857 }
        });
        let md = geoarrow::datatypes::Metadata::new(
            geoarrow::datatypes::Crs::from_projjson(projjson),
            None,
        );
        let tin = tempfile::NamedTempFile::new().unwrap();
        write_multi_rg_input_with_crs(tin.path(), &metres, true, Some(md));
        for streaming in [true, false] {
            super::super::source::with_eager_input(!streaming, || {
                let tout = tempfile::NamedTempFile::new().unwrap();
                let opts = ConvertOptions {
                    mode: Mode::Duplicating,
                    levels: LevelPlan::ZoomRange {
                        min_zoom: 6,
                        max_zoom: 6,
                    },
                    // Around lng -160 = 200 - 360.
                    bbox: Some([-161.0, 9.0, -159.0, 11.0]),
                    ..Default::default()
                };
                let report = convert_to_overviews(tin.path(), tout.path(), &opts)
                    .unwrap_or_else(|e| panic!("streaming={streaming}: {e}"));
                assert_eq!(report.row_groups_read, 1, "streaming={streaming}");
                let ids = read_all_ids(&Levels::open(tout.path()).unwrap());
                assert_eq!(ids, vec![0], "streaming={streaming}");
            });
        }
    }

    #[test]
    fn bbox_query_tests_the_box_and_its_world_width_copies() {
        let q = BboxQuery::in_mercator([-165.0, 15.0, -155.0, 25.0]);
        assert_eq!(
            q.boxes(),
            &[
                [-165.0, 15.0, -155.0, 25.0],
                [-165.0 - WORLD_WIDTH_M, 15.0, -155.0 - WORLD_WIDTH_M, 25.0],
                [-165.0 + WORLD_WIDTH_M, 15.0, -155.0 + WORLD_WIDTH_M, 25.0],
            ]
        );
        let at = |x: f64| q.intersects(&[x, 20.0, x, 20.0]);
        assert!(at(-160.0), "as stored");
        assert!(at(-160.0 + WORLD_WIDTH_M), "one wrap east");
        assert!(at(-160.0 - WORLD_WIDTH_M), "one wrap west");
        assert!(!q.intersects(&[-160.0, 30.0, -160.0, 30.0]), "latitude");
        assert!(!q.intersects(&[0.0, 20.0, 0.0, 20.0]), "elsewhere");

        let q = BboxQuery::new(&[-161.0, 9.0, -159.0, 11.0]);
        let [base, west, east] = *q.boxes();
        let world = 2.0 * WEBMERC_HALF_M;
        assert_eq!(
            base,
            Crs::Epsg4326.bbox_to_mercator([-161.0, 9.0, -159.0, 11.0])
        );
        assert_eq!(west, [base[0] - world, base[1], base[2] - world, base[3]]);
        assert_eq!(east, [base[0] + world, base[1], base[2] + world, base[3]]);
        let (x, y) = crate::world::lnglat_to_metres(200.0, 10.0);
        assert!(q.intersects(&[x, y, x, y]));
    }

    /// #553 review: an out-of-range exemplar's `row` is the row in the
    /// SOURCE FILE, not the feature's position in the pruned read stream.
    /// `--filter` statistics pushdown drops row group 0 here, so the
    /// offending feature (file row 2) is only the second row the scan sees;
    /// reporting "row 1" would send the investigator to the wrong feature.
    #[test]
    fn out_of_range_exemplar_row_is_the_file_row_under_row_group_pruning() {
        let tin = tempfile::NamedTempFile::new().unwrap();
        let rows: Vec<AttrRow> = vec![
            ((0.0, 0.0), Some(0.1), Some("soy")),
            ((10.0, 10.0), Some(0.9), Some("corn")),
            ((590.0, 20.0), Some(0.85), Some("soy")),
            ((30.0, 30.0), None, Some("rice")),
        ];
        write_multi_rg_attr_input(tin.path(), &rows);

        for streaming in [true, false] {
            super::super::source::with_eager_input(!streaming, || {
                let tout = tempfile::NamedTempFile::new().unwrap();
                let opts = ConvertOptions {
                    filter: Some("confidence > 0.8".to_string()),
                    ..attr_opts()
                };
                let report = convert_to_overviews(tin.path(), tout.path(), &opts).unwrap();
                assert_eq!(
                    report.row_groups_read, 2,
                    "pushdown must prune (streaming={streaming})"
                );
                assert_eq!(report.out_of_range_features, 1, "streaming={streaming}");
                assert_eq!(
                    report.out_of_range_exemplars,
                    vec![OutOfRangeExemplar {
                        part: None,

                        row: 2,
                        axis: "lon",
                        value: 590.0,
                    }],
                    "streaming={streaming}"
                );
            });
        }
    }

    /// #553 review: on a multi-part input the exemplar names the part and
    /// the row within that part's file, not the position in the
    /// concatenated stream.
    #[test]
    fn out_of_range_exemplar_names_the_part_of_a_multi_part_input() {
        let dir = tempfile::tempdir().unwrap();
        let parts = dir.path().join("parts");
        std::fs::create_dir(&parts).unwrap();
        let clean: Vec<AttrRow> = vec![
            ((0.0, 0.0), Some(0.9), Some("soy")),
            ((10.0, 10.0), Some(0.9), Some("corn")),
        ];
        let dirty: Vec<AttrRow> = vec![
            ((20.0, 20.0), Some(0.9), Some("soy")),
            ((591.5, 20.0), Some(0.9), Some("soy")),
            ((30.0, 30.0), Some(0.9), Some("rice")),
        ];
        write_multi_rg_attr_input(&parts.join("part-000.parquet"), &clean);
        write_multi_rg_attr_input(&parts.join("part-001.parquet"), &dirty);

        let tout = tempfile::NamedTempFile::new().unwrap();
        let report = convert_to_overviews(&parts, tout.path(), &attr_opts()).unwrap();
        assert_eq!(report.out_of_range_features, 1);
        assert_eq!(
            report.out_of_range_exemplars,
            vec![OutOfRangeExemplar {
                part: Some(1),
                row: 1,
                axis: "lon",
                value: 591.5,
            }]
        );
        assert!(report.diagnostics.iter().any(|d| matches!(d, crate::diagnostics::Diagnostic::OutOfRange {exemplars,..} if exemplars[0].part == Some(1))));
    }

    /// String equality / IN, IS NULL, and OR-composition semantics.
    #[test]
    fn attribute_filter_string_in_and_null_semantics() {
        let tin = tempfile::NamedTempFile::new().unwrap();
        write_multi_rg_attr_input(tin.path(), &attr_rows());

        for streaming in [true, false] {
            super::super::source::with_eager_input(!streaming, || {
                // IN over strings.
                let tout = tempfile::NamedTempFile::new().unwrap();
                let opts = ConvertOptions {
                    filter: Some("crop IN ('corn', 'rice')".to_string()),
                    ..attr_opts()
                };
                convert_to_overviews(tin.path(), tout.path(), &opts).unwrap();
                let ids = read_all_ids(&Levels::open(tout.path()).unwrap());
                assert_eq!(ids, vec![1, 3], "IN (streaming={streaming})");

                // IS NULL keeps exactly the null-confidence row.
                let tout = tempfile::NamedTempFile::new().unwrap();
                let opts = ConvertOptions {
                    filter: Some("confidence IS NULL".to_string()),
                    ..attr_opts()
                };
                convert_to_overviews(tin.path(), tout.path(), &opts).unwrap();
                let ids = read_all_ids(&Levels::open(tout.path()).unwrap());
                assert_eq!(ids, vec![3], "IS NULL (streaming={streaming})");

                // Three-valued OR: null confidence is rescued by the crop arm.
                let tout = tempfile::NamedTempFile::new().unwrap();
                let opts = ConvertOptions {
                    filter: Some("confidence > 0.8 OR crop = 'rice'".to_string()),
                    ..attr_opts()
                };
                convert_to_overviews(tin.path(), tout.path(), &opts).unwrap();
                let ids = read_all_ids(&Levels::open(tout.path()).unwrap());
                assert_eq!(ids, vec![1, 2, 3], "OR (streaming={streaming})");

                // LIKE / NOT ILIKE (#826), through the same option.
                for (filter, want) in [
                    ("crop LIKE 's%'", vec![0, 2]),
                    ("crop NOT ILIKE 'SOY'", vec![1, 3]),
                ] {
                    let tout = tempfile::NamedTempFile::new().unwrap();
                    let opts = ConvertOptions {
                        filter: Some(filter.to_string()),
                        ..attr_opts()
                    };
                    convert_to_overviews(tin.path(), tout.path(), &opts).unwrap();
                    let ids = read_all_ids(&Levels::open(tout.path()).unwrap());
                    assert_eq!(ids, want, "{filter} (streaming={streaming})");
                }
            });
        }
    }

    /// Filter errors: bad syntax fails in validation, an unknown column and
    /// a type mismatch fail at bind — all before any output is written.
    #[test]
    fn attribute_filter_error_paths() {
        let tin = tempfile::NamedTempFile::new().unwrap();
        write_multi_rg_attr_input(tin.path(), &attr_rows());

        let tout = tempfile::NamedTempFile::new().unwrap();
        let bad_syntax = ConvertOptions {
            filter: Some("confidence >".to_string()),
            ..attr_opts()
        };
        let err = convert_to_overviews(tin.path(), tout.path(), &bad_syntax).unwrap_err();
        assert!(matches!(err, ConvertError::Filter(_)), "got {err:?}");

        let unknown = ConvertOptions {
            filter: Some("nope = 1".to_string()),
            ..attr_opts()
        };
        let err = convert_to_overviews(tin.path(), tout.path(), &unknown).unwrap_err();
        assert!(
            matches!(err, ConvertError::Filter(_)) && err.to_string().contains("unknown column"),
            "got {err:?}"
        );

        let mismatch = ConvertOptions {
            filter: Some("crop > 3".to_string()),
            ..attr_opts()
        };
        let err = convert_to_overviews(tin.path(), tout.path(), &mismatch).unwrap_err();
        assert!(matches!(err, ConvertError::Filter(_)), "got {err:?}");

        // A filter matching nothing surfaces as NoData, like an empty bbox.
        let none = ConvertOptions {
            filter: Some("confidence > 99".to_string()),
            ..attr_opts()
        };
        let err = convert_to_overviews(tin.path(), tout.path(), &none).unwrap_err();
        assert!(matches!(err, ConvertError::NoData), "got {err:?}");
    }

    // ========================================================================
    // Remote input tests (#210)
    // ========================================================================

    #[cfg(feature = "remote")]
    mod remote_input {
        use super::*;
        use crate::input::{test_memory_source, InputSource};

        /// Byte span `[start, end)` of each row group's data pages.
        fn row_group_spans(bytes: &[u8]) -> Vec<std::ops::Range<u64>> {
            let builder = tylertoo_io::open_parquet(bytes::Bytes::from(bytes.to_vec())).unwrap();
            builder
                .metadata()
                .row_groups()
                .iter()
                .map(|rg| {
                    let mut start = u64::MAX;
                    let mut end = 0u64;
                    for col in rg.columns() {
                        let (s, len) = col.byte_range();
                        start = start.min(s);
                        end = end.max(s + len);
                    }
                    start..end
                })
                .collect()
        }

        /// THE #210 headline property: a `--bbox` extract from a remote file
        /// must fetch byte ranges ONLY from the bbox-selected row groups (plus
        /// the footer) — pruned row groups are never downloaded at all.
        fn assert_bbox_extract_fetches_only_selected(streaming: bool) {
            crate::overview::source::with_eager_input(!streaming, || {
                // 4 single-point row groups at (0,0), (10,10), (20,20), (30,30)
                // with covering stats; a bbox around (10,10) selects only rg 1.
                let coords = vec![(0.0, 0.0), (10.0, 10.0), (20.0, 20.0), (30.0, 30.0)];
                let tin = tempfile::NamedTempFile::new().unwrap();
                write_multi_rg_input(tin.path(), &coords, true);
                let bytes = std::fs::read(tin.path()).unwrap();
                let spans = row_group_spans(&bytes);
                assert_eq!(spans.len(), 4);

                let source = test_memory_source(bytes, "multi.parquet");
                let tout = tempfile::NamedTempFile::new().unwrap();
                let opts = ConvertOptions {
                    mode: Mode::Duplicating,
                    levels: LevelPlan::ZoomRange {
                        min_zoom: 6,
                        max_zoom: 6,
                    },
                    bbox: Some([9.0, 9.0, 11.0, 11.0]),
                    ..Default::default()
                };
                let report = convert_to_overviews_source(&source, tout.path(), &opts).unwrap();

                assert_eq!(report.row_groups_total, 4);
                assert_eq!(report.row_groups_read, 1, "bbox pruning must fire");
                let ids = read_all_ids(&Levels::open(tout.path()).unwrap());
                assert_eq!(ids, vec![1], "only the (10,10) feature survives");

                // No fetched range may touch a pruned row group's data pages.
                let fetched = source.fetched_ranges().unwrap();
                assert!(!fetched.is_empty());
                for (i, span) in spans.iter().enumerate() {
                    if i == 1 {
                        continue;
                    }
                    for r in &fetched {
                        assert!(
                            r.end <= span.start || r.start >= span.end,
                            "fetched range {r:?} overlaps PRUNED row group {i} ({span:?})"
                        );
                    }
                }
                // ... while the selected row group's data pages WERE fetched.
                assert!(
                    fetched
                        .iter()
                        .any(|r| r.start >= spans[1].start && r.end <= spans[1].end),
                    "selected row group 1 ({:?}) never fetched: {fetched:?}",
                    spans[1]
                );

                // And the report carries the savings.
                let stats = report.remote_fetch.expect("remote stats in report");
                assert!(stats.requests as usize >= fetched.len());
                assert!(
                    stats.bytes_fetched < stats.object_size,
                    "bbox extract must move fewer bytes than the object: {stats:?}"
                );
            });
        }

        #[test]
        fn bbox_extract_streaming_fetches_only_selected_row_groups() {
            assert_bbox_extract_fetches_only_selected(true);
        }

        #[test]
        fn bbox_extract_in_memory_fetches_only_selected_row_groups() {
            assert_bbox_extract_fetches_only_selected(false);
        }

        /// The #315 headline property: a `--filter` convert over a remote
        /// file must fetch data pages ONLY from the row groups whose column
        /// statistics permit a match — pruned groups' byte ranges are never
        /// downloaded at all (fetched-bytes reduction).
        #[test]
        fn attribute_filter_remote_fetches_only_matching_row_groups() {
            // 4 single-row row groups; `confidence > 0.8` stats-selects only
            // rg 1 (0.9) and rg 2 (0.85); rg 0 (0.1) and rg 3 (null) prune.
            let tin = tempfile::NamedTempFile::new().unwrap();
            write_multi_rg_attr_input(tin.path(), &attr_rows());
            let bytes = std::fs::read(tin.path()).unwrap();
            let spans = row_group_spans(&bytes);
            assert_eq!(spans.len(), 4);

            let source = test_memory_source(bytes, "attrs.parquet");
            let tout = tempfile::NamedTempFile::new().unwrap();
            let opts = ConvertOptions {
                filter: Some("confidence > 0.8".to_string()),
                ..attr_opts()
            };
            let report = convert_to_overviews_source(&source, tout.path(), &opts).unwrap();

            assert_eq!(report.row_groups_total, 4);
            assert_eq!(report.row_groups_read, 2, "filter pushdown must fire");
            let ids = read_all_ids(&Levels::open(tout.path()).unwrap());
            assert_eq!(ids, vec![1, 2]);

            // No fetched range may touch a pruned row group's data pages.
            let fetched = source.fetched_ranges().unwrap();
            assert!(!fetched.is_empty());
            for (i, span) in spans.iter().enumerate() {
                if i == 1 || i == 2 {
                    continue;
                }
                for r in &fetched {
                    assert!(
                        r.end <= span.start || r.start >= span.end,
                        "fetched range {r:?} overlaps PRUNED row group {i} ({span:?})"
                    );
                }
            }
            let stats = report.remote_fetch.expect("remote stats in report");
            assert!(
                stats.bytes_fetched < stats.object_size,
                "filter extract must move fewer bytes than the object: {stats:?}"
            );
        }

        /// A full (no-bbox) remote conversion must produce the same result as
        /// the same conversion over the local file.
        #[test]
        fn remote_convert_matches_local_convert() {
            let geoms = synthetic_geometries();
            let tin = tempfile::NamedTempFile::new().unwrap();
            write_input(tin.path(), &geoms, false, None);
            let opts = ConvertOptions::default();

            let tout_local = tempfile::NamedTempFile::new().unwrap();
            let report_local = convert_to_overviews(tin.path(), tout_local.path(), &opts).unwrap();
            assert!(report_local.remote_fetch.is_none(), "local input: no stats");

            let source = test_memory_source(std::fs::read(tin.path()).unwrap(), "in.parquet");
            let tout_remote = tempfile::NamedTempFile::new().unwrap();
            let report_remote =
                convert_to_overviews_source(&source, tout_remote.path(), &opts).unwrap();

            assert_eq!(report_remote.input_features, report_local.input_features);
            assert_eq!(report_remote.total_rows, report_local.total_rows);
            assert_eq!(
                read_all_ids(&Levels::open(tout_remote.path()).unwrap()),
                read_all_ids(&Levels::open(tout_local.path()).unwrap()),
            );
            assert!(report_remote.remote_fetch.is_some());
        }

        /// #286 + #287: a full remote convert must COALESCE its data-page
        /// fetches to ~one range request per selected row group. A row
        /// group's column chunks are a contiguous byte span, so staging that
        /// span up front (in parallel) turns the whole conversion's reads
        /// into one request per row group — instead of a separate serial
        /// request per column chunk per pass (#287), and in particular
        /// instead of pass 2 re-fetching, cold, the property columns that
        /// pass 1's geometry-only projection skipped (#286).
        #[test]
        fn remote_convert_coalesces_fetches_to_one_request_per_row_group() {
            let geoms = synthetic_geometries();
            let n = geoms.len();
            // Several row groups, each carrying property columns (id, name,
            // rank) that pass 1's geometry+ranking projection does not fully
            // read — the #286 pass-2 re-fetch shape.
            let tin = tempfile::NamedTempFile::new().unwrap();
            write_input_partition(tin.path(), &geoms, 0..n, Some(2));
            let bytes = std::fs::read(tin.path()).unwrap();
            let rg = row_group_spans(&bytes).len();
            assert!(rg >= 3, "test needs several row groups, got {rg}");

            let opts = ConvertOptions::default();

            // Reference: the local convert of the identical bytes.
            let tout_local = tempfile::NamedTempFile::new().unwrap();
            convert_to_overviews(tin.path(), tout_local.path(), &opts).unwrap();
            let local_ids = read_all_ids(&Levels::open(tout_local.path()).unwrap());

            let source = test_memory_source(bytes, "staged.parquet");
            let tout = tempfile::NamedTempFile::new().unwrap();
            let report = convert_to_overviews_source(&source, tout.path(), &opts).unwrap();

            // Staging must not change the output.
            assert_eq!(
                read_all_ids(&Levels::open(tout.path()).unwrap()),
                local_ids,
                "staged remote convert must match the local convert row-for-row"
            );

            let stats = report.remote_fetch.expect("remote stats in report");
            // THE property: one coalesced request per selected row group, plus
            // a small fixed footer/metadata overhead — NOT ~one request per
            // column chunk per pass.
            const FOOTER_SLACK: u64 = 4;
            assert!(
                stats.requests <= rg as u64 + FOOTER_SLACK,
                "expected ~1 request per row group (<= {} for {rg} row groups); \
                 got {} — fetches not coalesced (#287) or properties re-fetched (#286)",
                rg as u64 + FOOTER_SLACK,
                stats.requests,
            );
            // Coalescing must not over-fetch: still ≈1× the object (#219).
            assert!(
                stats.bytes_fetched <= stats.object_size + stats.object_size / 2,
                "staging must stay ≈1× the object: {} of {} bytes",
                stats.bytes_fetched,
                stats.object_size,
            );
        }

        // --- multi-partition remote input (v0.7 PR-B) ------------------------

        /// Partition bytes for `geoms[range]`, via the shared local writer.
        fn partition_bytes(
            geoms: &[Geometry<f64>],
            range: std::ops::Range<usize>,
            row_group_rows: Option<usize>,
        ) -> Vec<u8> {
            let tmp = tempfile::NamedTempFile::new().unwrap();
            write_input_partition(tmp.path(), geoms, range, row_group_rows);
            std::fs::read(tmp.path()).unwrap()
        }

        /// #219's ≈1× guarantee must hold PER PART across the streaming
        /// pipeline's three passes (assign, coarse levels, finest last):
        /// each part's fetched ranges sum to at most ~1.5× its object size
        /// (footer overhead), and no byte range crosses the network twice.
        #[test]
        fn multi_part_three_pass_moves_each_part_once() {
            let geoms = synthetic_geometries();
            let n = geoms.len();
            let (source, parts) = crate::input::test_memory_multi_source(vec![
                ("p0.parquet", partition_bytes(&geoms, 0..5, None)),
                ("p1.parquet", partition_bytes(&geoms, 5..9, None)),
                ("p2.parquet", partition_bytes(&geoms, 9..n, None)),
            ]);
            assert_eq!(parts.len(), 3);

            let tout = tempfile::NamedTempFile::new().unwrap();
            let report =
                convert_to_overviews_sources(&source, tout.path(), &multi_test_options()).unwrap();
            assert_eq!(report.input_features, n);

            let summed = report.remote_fetch.expect("multi remote reports stats");
            let mut object_total = 0;
            for part in &parts {
                let stats = part.fetch_stats().expect("remote part has stats");
                object_total += stats.object_size;
                assert!(
                    stats.bytes_fetched <= stats.object_size + stats.object_size / 2,
                    "part {} moved {} bytes for a {}-byte object (>1.5x, #219 \
                     must hold per part)",
                    part.display_name(),
                    stats.bytes_fetched,
                    stats.object_size,
                );
                // No byte range crosses the network twice for any part.
                let mut seen = std::collections::HashSet::new();
                for r in part.fetched_ranges().expect("remote part logs ranges") {
                    assert!(
                        seen.insert((r.start, r.end)),
                        "part {}: range {r:?} fetched more than once (#219)",
                        part.display_name(),
                    );
                }
            }
            assert_eq!(
                summed.object_size, object_total,
                "ConvertReport.remote_fetch.object_size sums the parts"
            );
        }

        /// #286 + #287 across the multi-partition path (the demo scenario):
        /// each remote part must coalesce ITS OWN selected row groups to ~one
        /// range request per row group, so a prefix of N partitions pays one
        /// TTFB per row group — not ~one per column chunk per pass.
        #[test]
        fn multi_part_remote_coalesces_per_part_row_groups() {
            let geoms = synthetic_geometries();
            let n = geoms.len();
            // Each partition carries several row groups (2 rows each) with
            // property columns (id, name, rank) that pass 1 skips — the #286
            // shape, per part.
            let p0 = partition_bytes(&geoms, 0..5, Some(2));
            let p1 = partition_bytes(&geoms, 5..9, Some(2));
            let p2 = partition_bytes(&geoms, 9..n, Some(2));
            let rg = [&p0, &p1, &p2].map(|b| row_group_spans(b).len());
            assert!(
                rg.iter().all(|&r| r >= 2),
                "each part needs several row groups: {rg:?}"
            );

            let (source, parts) = crate::input::test_memory_multi_source(vec![
                ("p0.parquet", p0),
                ("p1.parquet", p1),
                ("p2.parquet", p2),
            ]);
            let tout = tempfile::NamedTempFile::new().unwrap();
            convert_to_overviews_sources(&source, tout.path(), &multi_test_options()).unwrap();

            const FOOTER_SLACK: u64 = 4;
            for (i, part) in parts.iter().enumerate() {
                let stats = part.fetch_stats().expect("remote part has stats");
                assert!(
                    stats.requests <= rg[i] as u64 + FOOTER_SLACK,
                    "part {i}: expected ~1 request per row group (<= {} for {} \
                     row groups); got {} — not coalesced (#287) or properties \
                     re-fetched (#286)",
                    rg[i] as u64 + FOOTER_SLACK,
                    rg[i],
                    stats.requests,
                );
            }
        }

        /// bbox pruning an ENTIRE part: its row groups are pruned at the
        /// footer level, so the network never touches that part's data
        /// pages — only its footer (fetched once at set construction).
        #[test]
        fn multi_part_bbox_prunes_part_to_footer_only() {
            let geoms = synthetic_geometries();
            let n = geoms.len();
            // p1 holds ONLY the lines (x 40..96); the bbox below excludes them.
            let p1_bytes = partition_bytes(&geoms, 6..10, None);
            let p1_spans = row_group_spans(&p1_bytes);
            let (source, parts) = crate::input::test_memory_multi_source(vec![
                ("p0.parquet", partition_bytes(&geoms, 0..6, None)),
                ("p1.parquet", p1_bytes),
                ("p2.parquet", partition_bytes(&geoms, 10..n, None)),
            ]);

            let opts = ConvertOptions {
                bbox: Some([-100.0, -70.0, 30.0, 20.0]),
                ..multi_test_options()
            };
            let tout = tempfile::NamedTempFile::new().unwrap();
            let report = convert_to_overviews_sources(&source, tout.path(), &opts).unwrap();
            assert!(
                report.row_groups_read < report.row_groups_total,
                "bbox must prune the lines part: {}/{}",
                report.row_groups_read,
                report.row_groups_total
            );

            let pruned = &parts[1];
            let fetched = pruned.fetched_ranges().expect("remote part logs ranges");
            assert!(
                !fetched.is_empty(),
                "the footer itself is fetched at set construction"
            );
            for r in &fetched {
                for span in &p1_spans {
                    assert!(
                        r.end <= span.start || r.start >= span.end,
                        "pruned part fetched data-page range {r:?} \
                         (row-group span {span:?}) — must be footer-only"
                    );
                }
            }
        }

        /// The PR-A anchor, over the wire: the same rows as one remote
        /// object and as three remote partitions under one prefix must
        /// produce byte-identical PMTiles.
        #[test]
        fn multi_part_remote_output_matches_single_remote() {
            let geoms = synthetic_geometries();
            let n = geoms.len();
            let dir = tempfile::tempdir().unwrap();
            let opts = multi_test_options();

            let (single, _) = crate::input::test_memory_multi_source(vec![(
                "single.parquet",
                partition_bytes(&geoms, 0..n, None),
            )]);
            let (multi, parts) = crate::input::test_memory_multi_source(vec![
                ("part-000.parquet", partition_bytes(&geoms, 0..5, None)),
                ("part-001.parquet", partition_bytes(&geoms, 5..9, None)),
                ("part-002.parquet", partition_bytes(&geoms, 9..n, None)),
            ]);
            assert_eq!(parts.len(), 3);

            let pm_single = convert_sources_and_export(&single, dir.path(), "single", &opts);
            let pm_multi = convert_sources_and_export(&multi, dir.path(), "multi", &opts);
            assert!(
                pm_single == pm_multi,
                "remote multi-partition output must be byte-identical to the \
                 single remote object ({} vs {} bytes)",
                pm_single.len(),
                pm_multi.len()
            );
        }

        /// Rolling remote staging (`--remote-staging rolling`) must produce
        /// the same PMTiles as full staging and as a local read, while the
        /// spill holds only a couple of parts at a time: each read stages a
        /// window ahead, reads it, and frees it.
        #[test]
        fn rolling_remote_staging_matches_full_staging() {
            use crate::overview::read::{ROLLING_PEAK_SPILL, ROLLING_TEST, ROLLING_WINDOWS_READ};
            use std::sync::atomic::Ordering::Relaxed;
            let _serial = ROLLING_TEST
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let geoms = synthetic_geometries();
            let n = geoms.len();
            let dir = tempfile::tempdir().unwrap();
            let ranges = [0..3, 3..5, 5..7, 7..9, 9..n];
            let objects = |tag: &str| -> Vec<(String, Vec<u8>)> {
                ranges
                    .iter()
                    .enumerate()
                    .map(|(i, r)| {
                        (
                            format!("{tag}-{i:03}.parquet"),
                            partition_bytes(&geoms, r.clone(), Some(2)),
                        )
                    })
                    .collect()
            };
            let source = |tag: &str| {
                let objs = objects(tag);
                crate::input::test_memory_multi_source(
                    objs.iter().map(|(k, v)| (k.as_str(), v.clone())).collect(),
                )
                .0
            };
            let opts = |staging| ConvertOptions {
                remote_staging: staging,
                ..multi_test_options()
            };

            let full_src = source("full");
            let full_bytes = full_src.bytes_to_stage(None).unwrap();
            let full = convert_sources_and_export(
                &full_src,
                dir.path(),
                "full",
                &opts(RemoteStaging::Full),
            );

            ROLLING_PEAK_SPILL.store(0, Relaxed);
            ROLLING_WINDOWS_READ.store(0, Relaxed);
            let rolling_src = source("rolling");
            // About one part per window.
            let window = full_bytes / ranges.len() as u64;
            crate::overview::convert::TEST_ROLLING_WINDOW.set(Some(window));
            let rolling = convert_sources_and_export(
                &rolling_src,
                dir.path(),
                "rolling",
                &opts(RemoteStaging::Rolling),
            );
            crate::overview::convert::TEST_ROLLING_WINDOW.set(None);

            assert!(
                full == rolling,
                "rolling staging must not change the output"
            );
            let windows = ROLLING_WINDOWS_READ.load(Relaxed);
            assert!(
                windows >= 2 * (ranges.len() - 1),
                "both passes read in windows: {windows}"
            );
            let peak = ROLLING_PEAK_SPILL.load(Relaxed);
            assert!(
                peak > 0 && peak < full_bytes,
                "the spill holds a window or two ({peak} B), not the whole input ({full_bytes} B)"
            );
            assert!(
                rolling_src.parts().iter().all(|p| p.spill_bytes() == 0),
                "every window's spill is released"
            );
        }

        /// `auto` weighs the columns and row groups the passes read: an input
        /// too large for the spill volume as a whole still stages in full
        /// when the part of it a run reads fits.
        #[test]
        fn auto_staging_weighs_what_the_run_reads() {
            use crate::overview::convert::{place_staging, prepare_staging, TEST_FREE_SPACE};
            let geoms = synthetic_geometries();
            let n = geoms.len();
            let dir = tempfile::tempdir().unwrap();
            let source = |tag: &str| {
                let names: Vec<String> = (0..2).map(|i| format!("{tag}-{i}.parquet")).collect();
                let parts = [0..3, 3..n].map(|r| partition_bytes(&geoms, r, Some(2)));
                let objects = names.iter().map(String::as_str).zip(parts);
                crate::input::test_memory_multi_source(objects.collect()).0
            };
            let opts = multi_test_options();
            let src = source("rows");
            let whole = src.bytes_to_stage(None).unwrap();
            TEST_FREE_SPACE.set(Some(whole));
            prepare_staging(&src, None, &opts);
            assert!(src.rolling_stage_window().is_some());
            // Before the row groups are known nothing is weighed, so no
            // part's released footer is read again (#815).
            let fresh = source("fresh");
            assert_eq!(fresh.resident_footers().unwrap(), 1);
            place_staging(&fresh, &opts);
            assert_eq!(fresh.resident_footers().unwrap(), 1);
            let first = crate::input_set::RowGroupSelection::from_parts(vec![vec![0], vec![]]);
            prepare_staging(&src, Some(&first), &opts);
            assert!(src.rolling_stage_window().is_none());

            // Chunks already on disk need no more room; once the rest does
            // not fit, they are freed for the windows.
            let held = src.staging_plan(Some(&first)).unwrap();
            src.stage_within(&held, u64::MAX).unwrap();
            prepare_staging(&src, None, &opts);
            assert!(src.rolling_stage_window().is_none());
            assert!(src.parts()[0].spill_bytes() > 0);
            TEST_FREE_SPACE.set(Some(1));
            prepare_staging(&src, None, &opts);
            assert!(src.rolling_stage_window().is_some());
            assert_eq!(src.parts()[0].spill_bytes(), 0);
            TEST_FREE_SPACE.set(Some(whole));

            // The conversion decides again behind its property projection.
            for (properties, rolls) in [
                (PropertySelection::default(), true),
                (
                    PropertySelection {
                        exclude_all: true,
                        ..PropertySelection::default()
                    },
                    false,
                ),
            ] {
                let src = source(if rolls { "all" } else { "geometry" });
                let opts = ConvertOptions {
                    properties,
                    ..multi_test_options()
                };
                convert_sources_and_export(&src, dir.path(), "auto", &opts);
                assert_eq!(src.rolling_stage_window().is_some(), rolls);
            }
            TEST_FREE_SPACE.set(None);
        }

        /// The `--max-zoom auto` sample runs before the conversion decides
        /// anything else: under rolling staging it too reads in windows and
        /// frees each one, through the convert and the tiles entry points.
        #[test]
        fn auto_zoom_sample_rolls_too() {
            use crate::overview::read::{ROLLING_PEAK_SPILL, ROLLING_TEST, ROLLING_WINDOWS_READ};
            use std::sync::atomic::Ordering::Relaxed;
            let _serial = ROLLING_TEST
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let geoms = synthetic_geometries();
            let n = geoms.len();
            let parts: Vec<Vec<u8>> = [0..3, 3..6, 6..n]
                .map(|r| partition_bytes(&geoms, r, Some(2)))
                .to_vec();
            let source = |tag: &str| {
                let names: Vec<String> = (0..3).map(|i| format!("{tag}-{i}.parquet")).collect();
                let objects = names.iter().map(String::as_str).zip(parts.clone());
                crate::input::test_memory_multi_source(objects.collect()).0
            };
            let opts = ConvertOptions {
                auto_max_zoom: true,
                remote_staging: RemoteStaging::Rolling,
                ..multi_test_options()
            };
            type Sample = fn(&crate::input_set::ConvertSource, &ConvertOptions);
            let entries: [(&str, Sample); 2] = [
                ("convert", |s, o| {
                    let diagnostics = crate::diagnostics::Diagnostics::silent();
                    super::super::normalize_convert_options(s, o, &diagnostics).unwrap();
                }),
                ("tiles", |s, o| {
                    let options = std::borrow::Cow::Borrowed(o);
                    crate::overview::tiles::resolve_on_source(s, None, options).unwrap();
                }),
            ];
            crate::overview::convert::TEST_ROLLING_WINDOW.set(Some(1));
            for (tag, sample) in entries {
                ROLLING_PEAK_SPILL.store(0, Relaxed);
                ROLLING_WINDOWS_READ.store(0, Relaxed);
                let src = source(tag);
                sample(&src, &opts);
                assert!(ROLLING_WINDOWS_READ.load(Relaxed) >= 3, "{tag}");
                assert!(ROLLING_PEAK_SPILL.load(Relaxed) > 0, "{tag}");
                assert!(src.parts().iter().all(|p| p.spill_bytes() == 0), "{tag}");
            }
            crate::overview::convert::TEST_ROLLING_WINDOW.set(None);
        }

        /// #262 end-to-end guard: a full conversion from an `http://` input must
        /// succeed and match the local conversion. Without `allow_http` on the
        /// store the `http://` input builder-errors immediately, so this test
        /// fails the moment that regresses — no network, no credentials.
        #[test]
        fn remote_http_convert_matches_local() {
            let geoms = synthetic_geometries();
            let tin = tempfile::NamedTempFile::new().unwrap();
            write_input(tin.path(), &geoms, false, None);
            let opts = ConvertOptions::default();

            let tout_local = tempfile::NamedTempFile::new().unwrap();
            let report_local = convert_to_overviews(tin.path(), tout_local.path(), &opts).unwrap();

            let base = tylertoo_io::test_support::serve_bytes_over_http(
                std::fs::read(tin.path()).unwrap(),
                None,
            );
            let url = format!("{base}/in.parquet");
            let source = InputSource::from_str_input(&url).unwrap();
            assert!(source.is_remote(), "http:// input must be remote");

            let tout_remote = tempfile::NamedTempFile::new().unwrap();
            let report_remote =
                convert_to_overviews_source(&source, tout_remote.path(), &opts).unwrap();

            assert_eq!(report_remote.input_features, report_local.input_features);
            assert_eq!(
                read_all_ids(&Levels::open(tout_remote.path()).unwrap()),
                read_all_ids(&Levels::open(tout_local.path()).unwrap()),
            );
            let stats = report_remote
                .remote_fetch
                .expect("http input reports fetch stats");
            assert!(
                stats.bytes_fetched > 0 && stats.requests > 0,
                "http conversion moved bytes: {stats:?}"
            );
        }

        /// #820: a presigned-style `http(s)` input keeps its query string on
        /// every request (the HEAD, the footer probe, the ranged GETs — the
        /// server 403s any request without it), and the query never shows in
        /// the input's display name or in an error.
        #[test]
        fn remote_http_input_keeps_its_query_and_hides_it() {
            let geoms = synthetic_geometries();
            let tin = tempfile::NamedTempFile::new().unwrap();
            write_input(tin.path(), &geoms, false, None);
            let query = "X-Amz-Signature=SECRET820&X-Amz-Expires=60";
            let base = tylertoo_io::test_support::serve_bytes_over_http(
                std::fs::read(tin.path()).unwrap(),
                Some(query),
            );

            // Unsigned first: it caches the host's plain store, which the
            // signed URL must not reuse.
            assert!(InputSource::from_str_input(&format!("{base}/in.parquet")).is_err());
            let source = InputSource::from_str_input(&format!("{base}/in.parquet?{query}"))
                .expect("the HEAD must carry the query");
            assert!(!source.display_name().contains("SECRET820"));
            let tout = tempfile::NamedTempFile::new().unwrap();
            let report =
                convert_to_overviews_source(&source, tout.path(), &ConvertOptions::default())
                    .expect("every ranged GET must carry the query");
            assert_eq!(report.input_features, geoms.len());

            // A wrong signature is refused, and the error does not echo it.
            let err = InputSource::from_str_input(&format!("{base}/in.parquet?sig=WRONG820"))
                .unwrap_err()
                .to_string();
            assert!(
                err.contains("403") && err.contains("SignatureDoesNotMatch"),
                "{err}"
            );
            assert!(!err.contains("WRONG820"), "{err}");
        }

        /// A URL with an unsupported scheme surfaces a helpful error through
        /// the public `convert_to_overviews` path.
        #[test]
        fn unsupported_scheme_errors_through_convert() {
            let tout = tempfile::NamedTempFile::new().unwrap();
            let err = convert_to_overviews(
                Path::new("ftp://example.com/x.parquet"),
                tout.path(),
                &ConvertOptions::default(),
            )
            .unwrap_err();
            assert!(matches!(err, ConvertError::Input(_)), "got: {err}");
            assert!(err.to_string().contains("s3://"), "helpful message: {err}");
        }

        /// Network integration test against the bench bucket (issue #210):
        /// a full remote city extract must move only a fraction of the
        /// object's bytes. Skips (passing trivially, loudly) when
        /// credentials or network are unavailable — CI has neither.
        ///
        /// Locally: `AWS_PROFILE=<profile> AWS_REGION=us-east-2 cargo test
        /// --features remote remote_s3_city_extract -- --nocapture`
        #[test]
        fn remote_s3_city_extract_integration() {
            // gpio-optimized (Hilbert-sorted, bbox covering, 20k-row row
            // groups) copy of the NYC corpus input; row-group granularity
            // bounds the minimum fetch, so finer groups mean bigger savings.
            const URL: &str = "s3://tylertoo-bench/corpus/points-nyc-medium.rg20k.parquet";
            let source = match InputSource::from_str_input(URL) {
                Ok(s) => s,
                Err(e) => {
                    eprintln!(
                        "SKIP remote_s3_city_extract_integration (no credentials/network): {e}"
                    );
                    return;
                }
            };
            let tout = tempfile::NamedTempFile::new().unwrap();
            // A ~1 km neighborhood window inside the NYC dataset (the input
            // is Hilbert-sorted, so a small window prunes most row groups).
            // Default (streaming) pipeline: its per-pass/per-level re-reads
            // must be absorbed by the column-chunk cache, so the byte
            // assertion below also guards the multi-pass refetch behavior.
            let opts = ConvertOptions {
                bbox: Some([-73.99, 40.72, -73.98, 40.73]),
                ..Default::default()
            };
            let report = match convert_to_overviews_source(&source, tout.path(), &opts) {
                Ok(r) => r,
                Err(e) => {
                    eprintln!("SKIP remote_s3_city_extract_integration (network flake?): {e}");
                    return;
                }
            };
            assert!(report.input_features > 0, "bbox should select features");
            assert!(
                report.row_groups_read < report.row_groups_total,
                "row-group pruning should fire on the Hilbert-sorted input \
                 ({}/{} read)",
                report.row_groups_read,
                report.row_groups_total
            );
            let stats = report.remote_fetch.expect("remote stats");
            assert!(
                stats.bytes_fetched * 4 < stats.object_size,
                "city extract should move <25% of the remote object even \
                 across streaming passes: {stats:?}"
            );
            eprintln!(
                "remote_s3_city_extract_integration: {} requests, {} of {} bytes ({:.2}%)",
                stats.requests,
                stats.bytes_fetched,
                stats.object_size,
                100.0 * stats.bytes_fetched as f64 / stats.object_size as f64
            );
        }
    }

    // --- empty coarse levels: auto-clamp (#211) ------------------------------

    /// Tiny (~10 m) squares spread far apart: they fail the polygon
    /// visibility gate (2 × GSD) at every coarse zoom, so only the canonical
    /// level keeps them.
    fn tiny_polygons(n: usize) -> Vec<Geometry<f64>> {
        (0..n)
            .map(|i| {
                let cx = -150.0 + (i % 10) as f64 * 3.0;
                let cy = -60.0 + (i / 10) as f64 * 1.5;
                let h = 5e-5;
                centered_square(cx, cy, h)
            })
            .collect()
    }

    /// Convert `tiny_polygons` over z0..z4 and assert the pyramid is clamped
    /// to the canonical level, with the skipped planned levels recorded.
    fn assert_clamped_pyramid(mode: Mode, streaming: bool) {
        super::super::source::with_eager_input(!streaming, || {
            let geoms = tiny_polygons(20);
            let tin = tempfile::NamedTempFile::new().unwrap();
            let tout = tempfile::NamedTempFile::new().unwrap();
            write_input(tin.path(), &geoms, false, None);

            let opts = ConvertOptions {
                mode,
                levels: LevelPlan::ZoomRange {
                    min_zoom: 0,
                    max_zoom: 4,
                },
                ..Default::default()
            };
            let report = convert_to_overviews(tin.path(), tout.path(), &opts).unwrap();

            // Only the canonical level survives; the pyramid clamps to it.
            assert_eq!(report.levels.len(), 1, "expected a single written level");
            assert_eq!(report.levels[0].level, 0);
            assert_eq!(report.levels[0].zoom, Some(4));
            assert_eq!(report.levels[0].feature_count, geoms.len());
            assert_eq!(report.total_rows, geoms.len());

            // The skipped planned levels are recorded coarse→fine with their
            // planned zoom and a positive GSD.
            let skipped: Vec<(usize, Option<u8>)> = report
                .skipped_empty_levels
                .iter()
                .map(|s| (s.planned_level, s.zoom))
                .collect();
            assert_eq!(
                skipped,
                vec![(0, Some(0)), (1, Some(1)), (2, Some(2)), (3, Some(3))]
            );
            assert!(report.skipped_empty_levels.iter().all(|s| s.gsd > 0.0));

            // The clamped file is valid, readable, and exportable: the PMTiles
            // header starts at the clamped (canonical) zoom.
            let vr = validate_file(tout.path()).unwrap();
            assert!(
                vr.is_valid(),
                "failures: {:?}",
                vr.failures().collect::<Vec<_>>()
            );
            let reader = open_levels(tout.path());
            assert_eq!(reader.num_levels(), 1);
            let tpm = tempfile::NamedTempFile::new().unwrap();
            let export = crate::overview::export::export_pmtiles(
                tout.path(),
                tpm.path(),
                &crate::overview::export::ExportOptions::default(),
            )
            .unwrap();
            assert_eq!(export.min_zoom, 4);
            assert_eq!(export.max_zoom, 4);
        });
    }

    #[test]
    fn empty_coarse_levels_clamped_duplicating_memory() {
        assert_clamped_pyramid(Mode::Duplicating, false);
    }

    #[test]
    fn empty_coarse_levels_clamped_duplicating_streaming() {
        assert_clamped_pyramid(Mode::Duplicating, true);
    }

    #[test]
    fn empty_coarse_levels_clamped_partitioning_memory() {
        assert_clamped_pyramid(Mode::Partitioning, false);
    }

    #[test]
    fn empty_coarse_levels_clamped_partitioning_streaming() {
        assert_clamped_pyramid(Mode::Partitioning, true);
    }

    /// The degenerate extreme — NO level has any rows (empty input) — must
    /// remain a hard, actionable error in both pipelines.
    #[test]
    fn all_levels_empty_is_hard_error() {
        for streaming in [false, true] {
            super::super::source::with_eager_input(!streaming, || {
                let tin = tempfile::NamedTempFile::new().unwrap();
                let tout = tempfile::NamedTempFile::new().unwrap();
                write_input(tin.path(), &[], false, None);
                let opts = ConvertOptions {
                    mode: Mode::Duplicating,
                    levels: LevelPlan::ZoomRange {
                        min_zoom: 0,
                        max_zoom: 3,
                    },
                    ..Default::default()
                };
                let err = convert_to_overviews(tin.path(), tout.path(), &opts).unwrap_err();
                assert!(
                    matches!(err, ConvertError::NoData),
                    "streaming={streaming}: expected NoData, got {err:?}"
                );
            });
        }
    }

    /// #211 regression: a feature can pass the assign visibility gate (huge
    /// bbox) yet be dropped by simplification at write time (degenerate
    /// sliver). The streaming pass 2 must skip the now-empty level instead of
    /// failing the whole conversion with `EmptyLevel`.
    #[test]
    fn write_time_empty_level_skipped_streaming() {
        let mut geoms = tiny_polygons(8);
        // Pathological feature: a MultiPolygon of two ~10 m squares 160°
        // apart. Its whole-feature bbox diagonal passes the assign visibility
        // gate at every zoom, but each PART is far below the per-level
        // simplify tolerance, so `simplify_for_level` drops the feature at
        // every non-canonical level.
        let square = |cx: f64, cy: f64| {
            let h = 5e-5;
            Polygon::new(
                LineString::from(vec![
                    (cx - h, cy - h),
                    (cx + h, cy - h),
                    (cx + h, cy + h),
                    (cx - h, cy + h),
                    (cx - h, cy - h),
                ]),
                vec![],
            )
        };
        geoms.push(Geometry::MultiPolygon(geo::MultiPolygon::new(vec![
            square(-80.0, 10.0),
            square(80.0, 30.0),
        ])));

        let tin = tempfile::NamedTempFile::new().unwrap();
        let tout = tempfile::NamedTempFile::new().unwrap();
        write_input(tin.path(), &geoms, false, None);

        let opts = ConvertOptions {
            mode: Mode::Duplicating,
            levels: LevelPlan::ZoomRange {
                min_zoom: 0,
                max_zoom: 3,
            },
            ..Default::default()
        };
        let report = convert_to_overviews(tin.path(), tout.path(), &opts).unwrap();

        // Levels z0..z2 each contained only the sliver, which simplification
        // dropped: they are skipped at write time and the pyramid clamps to
        // the canonical level.
        assert_eq!(report.levels.len(), 1);
        assert_eq!(report.levels[0].level, 0);
        assert_eq!(report.levels[0].zoom, Some(3));
        assert_eq!(report.levels[0].feature_count, geoms.len());
        assert_eq!(
            report
                .skipped_empty_levels
                .iter()
                .map(|s| s.planned_level)
                .collect::<Vec<_>>(),
            vec![0, 1, 2]
        );

        let vr = validate_file(tout.path()).unwrap();
        assert!(
            vr.is_valid(),
            "failures: {:?}",
            vr.failures().collect::<Vec<_>>()
        );
        let reader = Levels::open(tout.path()).unwrap();
        assert_eq!(reader.num_levels(), 1);
    }

    /// #870: a lon/lat file and its EPSG:3857 twin are one input to convert.
    mod mercator_twin_props {
        use super::*;
        use proptest::prelude::*;

        /// Kind, centre in degrees, and half width and height in meters.
        type Shape = (u8, f64, f64, f64, f64);
        type Row = (i64, String, f64, Geometry<f64>);

        fn geometry(&(kind, lng, lat, w, h): &Shape) -> Geometry<f64> {
            let deg = |m: f64| m / 111_320.0;
            let (w, h) = (deg(w), deg(h));
            let r = geo::Rect::new((lng - w, lat - h), (lng + w, lat + h));
            match kind {
                0 => Geometry::Point(geo::Point::new(lng, lat)),
                1 => Geometry::LineString(vec![r.min(), r.center(), r.max()].into()),
                _ => Geometry::Polygon(r.to_polygon()),
            }
        }

        /// Every level's rows, from a lon/lat file or its twin. The coarsest
        /// level alone would hide a wrong one: a polygon that is hidden at its
        /// level still appears above it, as a placeholder square.
        fn levels(
            geoms: &[Geometry<f64>],
            crs: Option<geoarrow::datatypes::Metadata>,
        ) -> Vec<Vec<Row>> {
            let (tin, tout) = (
                tempfile::NamedTempFile::new().unwrap(),
                tempfile::NamedTempFile::new().unwrap(),
            );
            write_input(tin.path(), geoms, false, crs);
            let options = ConvertOptions {
                levels: LevelPlan::ZoomRange {
                    min_zoom: 0,
                    max_zoom: 5,
                },
                ..Default::default()
            };
            convert_to_overviews(tin.path(), tout.path(), &options).unwrap();
            let reader = Levels::open(tout.path()).unwrap();
            (0..reader.num_levels())
                .map(|level| read_level_rows(&reader, level))
                .collect()
        }

        fn check(shapes: &[Shape]) {
            let degrees: Vec<_> = shapes.iter().map(geometry).collect();
            let metres: Vec<_> = degrees
                .iter()
                .map(|g| Crs::Epsg4326.geometry_to_mercator(g.clone()))
                .collect();
            let md = geoarrow::datatypes::Metadata::new(
                geoarrow::datatypes::Crs::from_projjson(serde_json::json!({
                    "type": "ProjectedCRS",
                    "name": "WGS 84 / Pseudo-Mercator",
                    "id": { "authority": "EPSG", "code": 3857 }
                })),
                None,
            );
            assert_eq!(
                levels(&degrees, None),
                levels(&metres, Some(md)),
                "{shapes:?}"
            );
        }

        /// A strip that is 23 km tall on the ground at 62 N and 51 km in
        /// Mercator, so its level shows which one was measured.
        #[test]
        fn a_high_latitude_strip_gets_its_twins_level() {
            check(&[(2, 25.0, 62.8, 700.0, 11_600.0), (0, 0.0, 0.0, 0.0, 0.0)]);
        }

        proptest! {
            // Two converts a case, so few cases of many shapes.
            #![proptest_config(ProptestConfig::with_cases(4))]
            #[test]
            fn twins_get_the_same_levels(
                shapes in proptest::collection::vec(
                    (
                        0u8..3,
                        -170.0f64..170.0,
                        -84.0f64..84.0,
                        (1.0f64..5.5).prop_map(|e| 10f64.powf(e)),
                        (1.0f64..5.5).prop_map(|e| 10f64.powf(e)),
                    ),
                    1..100,
                ),
            ) {
                check(&shapes);
            }
        }
    }
}
