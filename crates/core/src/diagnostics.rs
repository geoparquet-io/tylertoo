//! Per-run diagnostics shared by decoding, simplification and encoding.
//!
//! A sink belongs to one operation. Workers borrow it; reports take a sorted,
//! aggregated snapshot. No warning or count survives into another operation.
mod accounting;
mod losses;
pub use losses::SourceLosses;

pub(crate) const MAX_PYTHON_LOSS_BYTES: usize = 64 << 20;

/// Advice shared by empty-level diagnostics and frontend flag checks.
#[doc(hidden)]
pub const EMPTY_LEVEL_ADVICE: &str = "To draw small polygons there as points, pass --collapse --polygon-visibility 0 and add a point layer to the map style. To keep short lines, lower --line-visibility. See https://geoparquet-io.github.io/tylertoo/reference/tuning/#geometry-detail";
use std::collections::BTreeSet;
use std::fmt;
use std::sync::{Arc, Mutex};

use crate::overview::convert::{crs_coordinate_range, reprojection_advice, OutOfRangeExemplar};
use crate::overview::export::SizeValve;
use crate::overview::level::Crs;
use crate::tile::WEBMERC_HALF_M;
use serde::{Deserialize, Serialize};

/// The integer polygon rule a repair corrected.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum PolygonRepairKind {
    CollapsedRing,
    RingSelfTouch,
    RingsCross,
    HoleOutsideShell,
    NestedHoles,
    DisconnectedInterior,
    PartsOverlap,
    NestedShells,
}

/// Coordinate-system facts needed to explain a scan diagnostic.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct RangeContext {
    /// Usable source rows scanned.
    pub total: usize,
    /// CRS declared by the input.
    pub crs: Crs,
    /// Largest coordinate magnitude among out-of-range rows.
    pub max_abs: f64,
}

/// A counted event or warning. The serialized tag is stable across frontends.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[non_exhaustive]
pub enum Diagnostic {
    /// Facts from the whole saved plan, not counts from this shard's scan.
    #[non_exhaustive]
    SavedPlan {
        count: usize,
        diagnostics: Vec<Diagnostic>,
    },
    /// Advice or an I/O warning from the shared pipeline. Kept per run and
    /// deduplicated by its complete message; never persisted in a plan.
    #[non_exhaustive]
    Advisory { count: usize, message: String },
    /// A predicted disk shortage in this run. Deduplicated by its complete
    /// message and never persisted in a plan; Python convert also raises a
    /// `UserWarning` after success.
    #[non_exhaustive]
    DiskShortage { count: usize, message: String },
    #[non_exhaustive]
    OutOfRange {
        context: Option<RangeContext>,
        count: usize,
        exemplars: Vec<crate::overview::convert::OutOfRangeExemplar>,
    },
    #[non_exhaustive]
    Unprojectable {
        context: Option<RangeContext>,
        count: usize,
    },
    #[non_exhaustive]
    Wrapped {
        exemplars: Vec<OutOfRangeExemplar>,
        context: Option<RangeContext>,
        count: usize,
    },
    #[non_exhaustive]
    AntimeridianSuspect { count: usize },
    #[non_exhaustive]
    EncodeDropped { count: usize },
    #[non_exhaustive]
    EncodeQuantized { count: usize },
    #[non_exhaustive]
    ClipGuardDropped { count: usize },
    #[non_exhaustive]
    NonFiniteGeometry { count: usize },
    #[non_exhaustive]
    PolygonRepaired {
        count: usize,
        #[serde(rename = "repair_kind")]
        kind: PolygonRepairKind,
    },
    #[non_exhaustive]
    InvalidAfterEncode { count: usize },
    #[non_exhaustive]
    RowGroupAutoscaled { count: usize, cap: usize },
    #[non_exhaustive]
    InvalidAfterSimplify { count: usize },
    #[non_exhaustive]
    FullResolutionFallback { count: usize },
    #[non_exhaustive]
    ValidationSkipped { count: usize },
    /// Features that `valve` joined to others (`merged`) or left out to hold
    /// the tile size limit, counted once in each tile (#939).
    #[non_exhaustive]
    FeaturesReduced {
        count: usize,
        valve: SizeValve,
        merged: usize,
    },
    #[non_exhaustive]
    Merged { count: usize },
    #[non_exhaustive]
    ValveDropped { count: usize },
    /// Whole merged features removed at the extent floor, and the sources
    /// they carried. Sources also count in `ValveDropped`.
    #[non_exhaustive]
    MergedDropped { count: usize, sources: usize },
    /// Tiles drawn on a coarser grid, grouped by zoom.
    #[non_exhaustive]
    ExtentReduced {
        count: usize,
        zoom: u8,
        min_extent: u32,
    },
    #[non_exhaustive]
    TilesOverLimit {
        count: usize,
        /// The largest of those tiles by stored (compressed) size, at most
        /// [`crate::stats::DEFAULT_LARGEST`], ranked as `tylertoo stats` ranks
        /// them (#873).
        #[serde(default)]
        largest: Vec<crate::stats::LargestTile>,
        /// Those tiles whose remaining feature is merged; 0 under drop.
        #[serde(default)]
        merged_tiles: usize,
    },
    #[non_exhaustive]
    PropertySkipped {
        count: usize,
        name: String,
        data_type: String,
    },
    /// An integer property written as an int (64-bit, or a decimal with
    /// scale <= 0) holds a value past 2^53, or below -2^52 in MVT (a negative
    /// int is zigzag-encoded) and -2^53 in MLT, which JavaScript decoders read
    /// as a double and round (#942). `name` is the published name `--string-property` takes.
    #[non_exhaustive]
    WideIntegerProperty { count: usize, name: String },
    /// A `--property-min-zoom` rule's zoom is past the archive's finest zoom,
    /// `top`, which carries the property on every feature (#794).
    #[non_exhaustive]
    PropertyMinZoomPastTop {
        count: usize,
        name: String,
        zoom: u8,
        top: u8,
    },
    /// The coverage fill of a sharded build stops below `pivot` (#548).
    #[non_exhaustive]
    CoverageFillBelowPivot { count: usize, pivot: u8 },
    /// `band`, the last to have the property of a `--property-min-zoom`
    /// rule, ends at zoom `end`, before both the rule's zoom and the
    /// archive's finest, so only features large enough have the property (#794).
    #[non_exhaustive]
    PropertyMinZoomPastBand {
        count: usize,
        name: String,
        zoom: u8,
        end: u8,
        band: String,
    },
    /// A `--property-min-zoom` rule does not reach the pre-tiled `band`,
    /// which has the property and starts below the rule's zoom (#794).
    #[non_exhaustive]
    PropertyMinZoomNotApplied {
        count: usize,
        name: String,
        band: String,
    },
    /// A `--feature-id` value is past 2^53, which JavaScript clients read as
    /// a double and round (#953). `name` is the column.
    #[non_exhaustive]
    WideFeatureId { count: usize, name: String },
    /// A `pyramid` band that `--string-property` does not apply to (#953): a
    /// GeoParquet or cell band without the property, or a pre-tiled one that keeps
    /// it as `kept`, its `vector_layers` type.
    #[non_exhaustive]
    StringPropertyNotApplied {
        count: usize,
        name: String,
        band: String,
        kept: Option<String>,
    },
    /// `--feature-order` names a property `layer` does not carry, so its
    /// features keep the input order (#361, #949).
    #[non_exhaustive]
    FeatureOrderColumnAbsent {
        count: usize,
        name: String,
        layer: String,
        /// The properties the layer does carry.
        available: Vec<String>,
    },
    #[non_exhaustive]
    CrsMetadata { count: usize, reason: CrsWarning },
    #[non_exhaustive]
    CoveringRejected {
        count: usize,
        reason: CoveringWarning,
    },
    #[non_exhaustive]
    UnusableGeometry { count: usize, total: usize },
    /// Rows of a table of cells with no `--cell-column` id (#945).
    #[non_exhaustive]
    CellIdMissing { count: usize, total: usize },
    #[non_exhaustive]
    CrsAssumed {
        count: usize,
        input: String,
        /// The input's root path (a multi-part input's `input` is a label).
        /// Empty in plans saved before v0.9, which fall back to `input`.
        #[serde(default)]
        root: String,
    },
    #[non_exhaustive]
    EmptyLevels {
        count: usize,
        levels: Vec<usize>,
        gsd_min: f64,
        gsd_max: f64,
        input_features: usize,
        first_written_gsd: f64,
        first_written_zoom: Option<u8>,
    },
    /// Polygons written as points, counted once per exported zoom (#947):
    /// small ones under `--collapse`, all of them in a `point` band.
    #[non_exhaustive]
    PolygonsAsPoints {
        count: usize,
        zooms: std::collections::BTreeSet<u8>,
    },
    #[non_exhaustive]
    MemoryBudget {
        count: usize,
        machine: Option<u64>,
        limit: u64,
    },
    /// The shared-border pins outgrew the scan's memory budget (#802).
    #[non_exhaustive]
    SharedBordersUnpinned { count: usize },
    /// Pass 1 found the input rows in no spatial order (#768). `ratio` is
    /// the mean distance between consecutive rows over the spacing of
    /// evenly spread rows; `input` is the input's root path.
    #[non_exhaustive]
    UnsortedInput {
        count: usize,
        input: String,
        parts: usize,
        ratio: f64,
    },
    /// The streamed level assignment's working maps outgrew the preflight's
    /// prediction from the row-group bounds by 4x or more (#928): rows
    /// crowd where later row groups' bounds overlap. Both sizes are bytes;
    /// `input` is the input's root path.
    #[non_exhaustive]
    AssignMemoryUnderestimated {
        count: usize,
        input: String,
        parts: usize,
        predicted_bytes: u64,
        observed_bytes: u64,
    },
    /// The `--valve-scope smooth|zoom` predictor (`predictor`), or the
    /// floors it set, outgrew the export's memory budget, and the export
    /// fell back to `tile` (#768). `scope` is the `--valve-scope` asked for.
    #[non_exhaustive]
    ValveFloorsShed {
        count: usize,
        scope: String,
        predictor: bool,
    },
    #[non_exhaustive]
    PyramidSharedTiles { count: usize },
    #[non_exhaustive]
    PyramidSkippedTiles { count: usize },
    #[non_exhaustive]
    PyramidMissingBounds { count: usize },
    #[non_exhaustive]
    PyramidMetadataConflict { count: usize },
    #[non_exhaustive]
    PyramidMissingMetadata { count: usize },
}

/// Why CRS metadata could only be read best-effort.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
#[serde(tag = "reason", content = "value", rename_all = "snake_case")]
#[non_exhaustive]
pub enum CrsWarning {
    #[error("GeoParquet file has no key-value metadata; assuming WGS84")]
    NoKeyValueMetadata,
    #[error("GeoParquet file has no 'geo' metadata; assuming WGS84")]
    NoGeoMetadata,
    #[error("GeoParquet 'geo' metadata has no 'columns'; assuming WGS84")]
    NoColumns,
    #[error("GeoParquet 'geo' metadata missing column '{0}'; assuming WGS84")]
    MissingColumn(String),
    #[error(
        "GeoParquet 'crs' is explicitly null (no CRS assigned); assuming OGC:CRS84 (lon/lat WGS84)"
    )]
    NullCrsDegrees,
    #[error("GeoParquet 'crs' is explicitly null and the declared bbox is outside lon/lat degree ranges; treating CRS as unknown")]
    NullCrsUnknown,
    #[error("Unexpected CRS format in GeoParquet metadata: {0}")]
    UnexpectedFormat(String),
    #[error("GeoParquet 'geo' metadata has no 'version' field (the spec requires one); reading it as GeoParquet 1.x")]
    MissingVersion,
    #[error("GeoParquet 'geo' metadata declares version {0:?}, which this version of tylertoo does not know (GeoParquet 1.x and 2.x are supported); reading it best-effort as 1.x — metadata fields may be misread")]
    UnknownVersion(String),
}

/// Why a bbox covering cannot replace geometry decoding.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "reason", content = "value", rename_all = "snake_case")]
#[non_exhaustive]
pub enum CoveringWarning {
    NoCovering,
    UnsupportedPath,
    MissingColumn,
    DuplicateColumns,
    NotFloat64,
    NoFooterStatistics,
    MissingStatistics(usize),
    OutOfCrsRange(usize),
    UnknownCrs,
    InconsistentPartitions,
    NoUsableSample,
    ReadFailed(String),
    /// The covering is in a CRS the reader reprojects (#670).
    Reprojected,
}

impl fmt::Display for CoveringWarning {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoCovering => f.write_str("no bbox covering declared"),
            Self::UnsupportedPath => f.write_str(
                "unsupported covering path shape (expected four children of one struct)",
            ),
            Self::MissingColumn => f.write_str("declared covering column or child is missing"),
            Self::DuplicateColumns => f.write_str("covering paths reuse the same column"),
            Self::NotFloat64 => f.write_str(
                "covering children are not Float64; retaining exact geometry-derived bounds",
            ),
            Self::NoFooterStatistics => f.write_str("no Parquet footer statistics available"),
            Self::MissingStatistics(rg) => {
                write!(f, "row group {rg} lacks finite covering min/max statistics")
            }
            Self::OutOfCrsRange(rg) => write!(
                f,
                "row group {rg} covering statistics exceed the declared CRS coordinate range"
            ),
            Self::UnknownCrs => f.write_str("the declared CRS coordinate range is unknown"),
            Self::Reprojected => {
                f.write_str("the covering is in the projected CRS the input is reprojected from")
            }
            Self::InconsistentPartitions => {
                f.write_str("partitions declare different covering columns")
            }
            Self::NoUsableSample => {
                f.write_str("covering yielded no usable bounds for any sampled row")
            }
            Self::ReadFailed(error) => write!(f, "could not read the covering: {error}"),
        }
    }
}

macro_rules! event_count {
    ($event:expr) => {{
        match $event {
            Self::OutOfRange { count, .. }
            | Self::Unprojectable { count, .. }
            | Self::Wrapped { count, .. }
            | Self::AntimeridianSuspect { count }
            | Self::EncodeDropped { count }
            | Self::EncodeQuantized { count }
            | Self::ClipGuardDropped { count }
            | Self::NonFiniteGeometry { count }
            | Self::PolygonRepaired { count, .. }
            | Self::InvalidAfterEncode { count }
            | Self::RowGroupAutoscaled { count, .. }
            | Self::InvalidAfterSimplify { count }
            | Self::FullResolutionFallback { count }
            | Self::ValidationSkipped { count }
            | Self::FeaturesReduced { count, .. }
            | Self::Merged { count }
            | Self::ValveDropped { count }
            | Self::MergedDropped { count, .. }
            | Self::ExtentReduced { count, .. }
            | Self::TilesOverLimit { count, .. }
            | Self::PropertySkipped { count, .. }
            | Self::WideIntegerProperty { count, .. }
            | Self::WideFeatureId { count, .. }
            | Self::PropertyMinZoomPastTop { count, .. }
            | Self::CoverageFillBelowPivot { count, .. }
            | Self::PropertyMinZoomPastBand { count, .. }
            | Self::PropertyMinZoomNotApplied { count, .. }
            | Self::StringPropertyNotApplied { count, .. }
            | Self::FeatureOrderColumnAbsent { count, .. }
            | Self::CrsMetadata { count, .. }
            | Self::CoveringRejected { count, .. }
            | Self::UnusableGeometry { count, .. }
            | Self::CellIdMissing { count, .. }
            | Self::CrsAssumed { count, .. }
            | Self::EmptyLevels { count, .. }
            | Self::PolygonsAsPoints { count, .. }
            | Self::MemoryBudget { count, .. }
            | Self::Advisory { count, .. }
            | Self::DiskShortage { count, .. }
            | Self::SavedPlan { count, .. }
            | Self::SharedBordersUnpinned { count }
            | Self::ValveFloorsShed { count, .. }
            | Self::UnsortedInput { count, .. }
            | Self::AssignMemoryUnderestimated { count, .. }
            | Self::PyramidSharedTiles { count }
            | Self::PyramidSkippedTiles { count }
            | Self::PyramidMissingBounds { count }
            | Self::PyramidMetadataConflict { count }
            | Self::PyramidMissingMetadata { count } => count,
        }
    }};
}

/// The log target of a [`Diagnostic::is_user_warning`] event, so a frontend
/// can raise each as a warning when it is recorded (Python's `UserWarning`)
/// instead of printing it as a log line.
pub const USER_WARNING_LOG_TARGET: &str = "tylertoo_core::user_warning";

impl Diagnostic {
    /// Number of events represented by this aggregate.
    pub fn count(&self) -> usize {
        *event_count!(self)
    }
    /// Whether a frontend need not print it: [`Self::FeaturesReduced`], which
    /// a run logs as a warning, and what that says in short.
    pub fn is_detail(&self) -> bool {
        matches!(
            self,
            Self::FeaturesReduced { .. }
                | Self::Merged { .. }
                | Self::ValveDropped { .. }
                | Self::MergedDropped { .. }
                | Self::ExtentReduced { .. }
        )
    }
    /// Whether a frontend that hands its caller a report, not a log
    /// (Python), raises this as a warning instead: advice a run owes its
    /// caller, whether it then succeeds or fails (#768). Logged under
    /// [`USER_WARNING_LOG_TARGET`], which such a frontend turns into its
    /// warnings.
    pub fn is_user_warning(&self) -> bool {
        matches!(
            self,
            Self::DiskShortage { .. }
                | Self::UnsortedInput { .. }
                | Self::ValveFloorsShed { .. }
                | Self::WideIntegerProperty { .. }
                | Self::WideFeatureId { .. }
                | Self::PropertyMinZoomPastTop { .. }
                | Self::CoverageFillBelowPivot { .. }
                | Self::PropertyMinZoomPastBand { .. }
                | Self::PropertyMinZoomNotApplied { .. }
                | Self::StringPropertyNotApplied { .. }
                | Self::FeatureOrderColumnAbsent { .. }
                | Self::AssignMemoryUnderestimated { .. }
        )
    }
    /// Whether this is about the run or its input as a whole, so that the
    /// jobs of one build repeat it and do not add to it.
    pub(crate) fn is_fact(&self) -> bool {
        self.is_user_warning()
            || matches!(
                self,
                Self::Advisory { .. }
                    | Self::MemoryBudget { .. }
                    | Self::RowGroupAutoscaled { .. }
                    | Self::PropertySkipped { .. }
                    | Self::CrsAssumed { .. }
                    | Self::CrsMetadata { .. }
                    | Self::CoveringRejected { .. }
                    | Self::EmptyLevels { .. }
            )
    }
    fn count_mut(&mut self) -> &mut usize {
        event_count!(self)
    }
    fn accumulate(&mut self, event: &Self) {
        // Both callers select by same_kind first, which owns context
        // identity (including CRS). Only the counts and totals merge here.
        let count = self.count().saturating_add(event.count());
        match (&mut *self, event) {
            (Self::FeaturesReduced { merged: a, .. }, Self::FeaturesReduced { merged: b, .. })
            | (Self::MergedDropped { sources: a, .. }, Self::MergedDropped { sources: b, .. }) => {
                *a = a.saturating_add(*b);
            }
            (
                Self::ExtentReduced { min_extent: a, .. },
                Self::ExtentReduced { min_extent: b, .. },
            ) => {
                *a = (*a).min(*b);
            }
            (Self::OutOfRange { context: a, .. }, Self::OutOfRange { context: b, .. })
            | (Self::Unprojectable { context: a, .. }, Self::Unprojectable { context: b, .. })
            | (Self::Wrapped { context: a, .. }, Self::Wrapped { context: b, .. }) => {
                *a = match (*a, *b) {
                    (Some(a), Some(b)) => Some(RangeContext {
                        total: a.total.saturating_add(b.total),
                        crs: a.crs,
                        max_abs: a.max_abs.max(b.max_abs),
                    }),
                    _ => None,
                };
            }
            (Self::UnusableGeometry { total: a, .. }, Self::UnusableGeometry { total: b, .. })
            | (Self::CellIdMissing { total: a, .. }, Self::CellIdMissing { total: b, .. }) => {
                *a = a.saturating_add(*b)
            }
            (
                Self::TilesOverLimit {
                    largest: a,
                    merged_tiles: m,
                    ..
                },
                Self::TilesOverLimit {
                    largest: b,
                    merged_tiles: n,
                    ..
                },
            ) => {
                crate::stats::keep_largest(a, b.iter().copied());
                *m = m.saturating_add(*n);
            }
            (Self::PolygonsAsPoints { zooms: a, .. }, Self::PolygonsAsPoints { zooms: b, .. }) => {
                a.extend(b);
            }
            _ => {}
        }
        *self.count_mut() = count;
    }

    fn same_counter_kind(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Advisory { message: a, .. }, Self::Advisory { message: b, .. })
            | (Self::DiskShortage { message: a, .. }, Self::DiskShortage { message: b, .. }) => {
                a == b
            }
            (Self::PolygonRepaired { kind: a, .. }, Self::PolygonRepaired { kind: b, .. }) => {
                a == b
            }
            (Self::CrsMetadata { reason: a, .. }, Self::CrsMetadata { reason: b, .. }) => a == b,
            (
                Self::CoveringRejected { reason: a, .. },
                Self::CoveringRejected { reason: b, .. },
            ) => a == b,
            _ => {
                std::mem::discriminant(self) == std::mem::discriminant(other)
                    && self.property_name() == other.property_name()
            }
        }
    }

    /// The property a per-property event is about, which keys its count
    /// (#434, #942); `None` for every other kind.
    fn property_name(&self) -> Option<&str> {
        match self {
            Self::PropertySkipped { name, .. }
            | Self::WideIntegerProperty { name, .. }
            | Self::WideFeatureId { name, .. } => Some(name),
            _ => None,
        }
    }

    fn same_kind(&self, other: &Self) -> bool {
        // Counts and denominators aggregate; every other payload belongs to
        // its own context. Comparing normalized events also covers future
        // variants, rather than silently keeping their first payload.
        fn context_key(event: &Diagnostic) -> Diagnostic {
            let mut event = event.clone();
            *event.count_mut() = 0;
            match &mut event {
                Diagnostic::OutOfRange {
                    context: Some(c), ..
                }
                | Diagnostic::Wrapped {
                    context: Some(c), ..
                }
                | Diagnostic::Unprojectable {
                    context: Some(c), ..
                } => {
                    c.total = 0;
                    c.max_abs = 0.0;
                }
                Diagnostic::UnusableGeometry { total, .. }
                | Diagnostic::CellIdMissing { total, .. } => *total = 0,
                Diagnostic::FeaturesReduced { merged, .. } => *merged = 0,
                Diagnostic::MergedDropped { sources, .. } => *sources = 0,
                Diagnostic::ExtentReduced { min_extent, .. } => *min_extent = 0,
                Diagnostic::PolygonsAsPoints { zooms, .. } => zooms.clear(),
                Diagnostic::TilesOverLimit {
                    largest,
                    merged_tiles,
                    ..
                } => {
                    largest.clear();
                    *merged_tiles = 0;
                }
                _ => {}
            }
            event
        }
        context_key(self) == context_key(other)
    }
}

impl fmt::Display for Diagnostic {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let n = self.count();
        match self {
            Self::OutOfRange {exemplars, context, ..} => {
                if let Some(context) = context {
                    f.write_str(&range_message(n, context.total, context.crs, context.max_abs, exemplars).unwrap_or_default())
                } else {
                    write!(f, "{n} feature(s) outside their declared CRS coordinate range; check the input CRS.{}", range_exemplars(exemplars))
                }
            }
            Self::Unprojectable {context,..} => f.write_str(&unprojectable_message(n, context.map_or(n, |c| c.total)).unwrap_or_default()),
            Self::Wrapped {context,exemplars,..} => {
                let context = context.unwrap_or(RangeContext {total: n, crs: Crs::Epsg4326, max_abs: 0.0});
                f.write_str(&wrapped_message(n, context.total, context.crs, exemplars).unwrap_or_default())
            }
            Self::AntimeridianSuspect {..} => write!(f, "{n} feature(s) span more than 180° longitude; possible antimeridian crossings"),
            Self::EncodeDropped {..} => write!(f, "{n} tile feature(s) had nothing to encode and were dropped at MVT encode"),
            Self::EncodeQuantized {..} => write!(f, "{n} tile feature(s) collapsed at the tile extent (clip slivers)"),
            Self::ClipGuardDropped {..} => write!(f, "{n} geometry/operation(s) with non-finite or absurdly large coordinates were left out by the clip guard (#707)"),
            Self::NonFiniteGeometry {..} => write!(f, "{n} geometry/row(s) with a NaN or infinite coordinate were read and left out (#707)"),
            Self::PolygonRepaired {kind,..} => write!(f, "{n} polygon(s) repaired in tile coordinates ({kind:?})"),
            Self::InvalidAfterEncode {..} => write!(f, "{n} polygon(s) still invalid in tile coordinates after repair; written as-is (#748)"),
            Self::RowGroupAutoscaled {cap,..} => write!(f, "--row-group-size raised to {cap} so the output stays under parquet's row-group ceiling; pass --row-group-size {cap} to make it explicit"),
            Self::InvalidAfterSimplify {..} => write!(f, "{n} invalid RDP candidate(s) required repair or epsilon retries"),
            Self::FullResolutionFallback {..} => write!(f, "{n} polygon(s) kept at full resolution after invalid RDP candidates"),
            Self::ValidationSkipped {..} => write!(f, "{n} oversized RDP candidate(s) skipped exact validity checking and were assumed valid (#242)"),
            Self::FeaturesReduced {valve,merged,..} => {
                f.write_str("To hold the tile size limit, ")?;
                let left_out = n - merged;
                if *merged > 0 {
                    write!(f, "{merged} feature(s) were joined to like ones and lost their own values")?;
                }
                if left_out > 0 {
                    let and = if *merged > 0 { ", and " } else { "" };
                    write!(f, "{and}{left_out} feature(s) were left out")?;
                }
                write!(f, " (each counted once in every tile that has it). To keep more, raise --max-compressed-tile-size or --max-tile-size, drop columns, or leave columns out of low zooms with --property-min-zoom.")?;
                match valve {
                    SizeValve::Merge if *merged > 0 => write!(f, " --size-valve drop leaves features out instead of joining them."),
                    SizeValve::Merge => Ok(()),
                    SizeValve::Drop => write!(f, " --size-valve merge joins lines and polygons instead of leaving them out."),
                }
            }
            Self::Merged {..} => write!(f, "{n} tile feature(s) merged by the size valve"),
            Self::ValveDropped {..} => write!(f, "{n} tile feature(s) dropped by the size valve"),
            Self::MergedDropped {sources,..} => write!(f, "{n} merged feature(s) carrying {sources} source feature(s) dropped by the size valve"),
            Self::ExtentReduced {zoom,min_extent,..} => write!(f, "{n} tile(s) at z{zoom} drawn on a coarser grid; coarsest {min_extent} units a side"),
            Self::TilesOverLimit {largest,merged_tiles,..} => {
                write!(f, "{n} tile(s) still over the size limit, written as is")?;
                if !largest.is_empty() {
                    let tiles: Vec<String> = largest.iter().map(|t| format!("z{}/{}/{} ({} B compressed)", t.z, t.x, t.y, t.bytes)).collect();
                    write!(f, "; largest: {}", tiles.join(", "))?;
                }
                if *merged_tiles > 0 {
                    write!(f, "; {merged_tiles} of them hold a single merged feature over the cap at the extent floor")?;
                }
                Ok(())
            }
            Self::PropertySkipped {name,data_type,..} => write!(f, "property {name:?} ({data_type}) skipped: no MVT encoding"),
            Self::WideIntegerProperty {name,..} => write!(f, "property {name:?} holds integers past 2^53 or below -2^52; JavaScript clients such as MapLibre GL JS read tile numbers as doubles and round them, so an id becomes a different id. Pass --string-property {name} to write it as exact text (#942)"),
            Self::WideFeatureId {name,..} => write!(f, "--feature-id {name:?} holds ids past 2^53; JavaScript clients such as MapLibre GL JS read feature ids as doubles and round them, so setFeatureState can target a different feature. Instead of --feature-id, pass --string-property {name} and set promoteId to {name:?} on the MapLibre source (#953)"),
            Self::PropertyMinZoomPastBand {name,zoom,end,band,..} => write!(f, "--property-min-zoom delays {name:?} to z{zoom}, but band {band} ends at z{end}: only features as large as the rule's SIZE, if it has one, carry {name:?}"),
            Self::PropertyMinZoomNotApplied {name,band,..} => write!(f, "--property-min-zoom does not reach the pre-tiled band {band}, which keeps {name:?}: tile that band again from its GeoParquet to apply it"),
            Self::PropertyMinZoomPastTop {name,zoom,top,..} => write!(f, "--property-min-zoom delays {name:?} to z{zoom}, but the tiles end at z{top}, which maps also draw at deeper zooms: z{top} carries it on every feature"),
            Self::CoverageFillBelowPivot {pivot,..} => write!(f, "--coverage-fill fills only the zooms below --pivot {pivot} in a sharded build"),
            Self::StringPropertyNotApplied {name,band,kept:None,..} => write!(f, "band {band} has no property {name:?}, so --string-property {name} does not apply to it"),
            Self::StringPropertyNotApplied {name,band,kept:Some(ty),..} => write!(f, "--string-property {name} does not reach the pre-tiled band {band}, which keeps {name:?} as {ty}: tile that band again from its GeoParquet to write it as text"),
            Self::FeatureOrderColumnAbsent {name,layer,available,..} => write!(f, "--feature-order names {name:?}, which layer {layer:?} does not publish, so the order is unchanged (input row order). Available: {}", available.join(", ")),
            Self::CrsMetadata {reason,..} => reason.fmt(f),
            Self::CoveringRejected {reason,..} => write!(f, "bbox covering fast path declined: {reason}; reading the geometry column"),
            Self::UnusableGeometry {total,..} => write!(f, "skipping {n} of {total} input rows with a null, empty, or non-finite geometry"),
            Self::CellIdMissing {total,..} => write!(f, "skipping {n} of {total} input rows with a null cell id"),
            Self::CrsAssumed {input,root,..} => write!(f, "input {input}: no CRS declared in the GeoParquet metadata; assuming WGS84 lon/lat (EPSG:4326). If the coordinates are not lon/lat degrees the output will be misplaced — check the input with `gpio inspect {}`", gpio_inspect_arg(if root.is_empty() { input } else { root })),
            Self::EmptyLevels {levels,gsd_min,gsd_max,input_features,first_written_gsd,first_written_zoom,..} => {
                let ids = levels.iter().map(usize::to_string).collect::<Vec<_>>().join(", ");
                let zoom = first_written_zoom.map_or_else(String::new, |z| format!(" (zoom {z})"));
                write!(f, "omitting {n} empty level(s) [{ids}] spanning GSD {gsd_max:.2}–{gsd_min:.2} m: none of the {input_features} input feature(s) are visible at those scales (visibility gates / density budget); the output pyramid starts at GSD {first_written_gsd:.2} m{zoom}. {EMPTY_LEVEL_ADVICE}")
            }
            Self::PolygonsAsPoints {zooms,..} => {
                let zooms = zooms.iter().map(|z| format!("z{z}")).collect::<Vec<_>>().join(", ");
                write!(f, "some polygons are written as points at {zooms}; a fill layer does not draw them, so add a circle layer to the map style")
            }
            Self::SavedPlan {diagnostics,..} => {
                write!(f, "saved plan (whole input): {}", diagnostics.iter().map(ToString::to_string).collect::<Vec<_>>().join("; "))
            }
            Self::Advisory {message,..} | Self::DiskShortage {message,..} => f.write_str(message),
            Self::MemoryBudget {machine,limit,..} => write!(f, "memory budget from cgroup limit: {limit} bytes (machine available: {machine:?} bytes)"),
            Self::SharedBordersUnpinned {..} => f.write_str("the shared-border pins outgrew the memory budget and were dropped: each polygon simplifies on its own, so neighbours may show slivers along their shared borders. Run on a machine with more memory, or pass --simplify-factor 0.25 to narrow the slivers (#802)"),
            Self::ValveFloorsShed {scope,predictor,..} => {
                let what = if *predictor { "its predictor's scan state" } else { "the floors it predicted" };
                write!(f, "--valve-scope {scope}: {what} outgrew the export's memory budget, so this export ran as --valve-scope tile: each tile over the size cap was thinned only as much as it needed on its own, and the density can jump at the edge of every such tile. To keep the {scope} thresholds, give the export more memory (more RAM, or `--profile speed`)")?;
                // Only the smooth floors' reach shrinks with the step.
                if !predictor && scope == "smooth" {
                    f.write_str(" or raise --valve-max-step, which shortens the floors' reach")?;
                }
                f.write_str("; pass --valve-scope tile to skip the prediction (#768)")
            }
            Self::UnsortedInput {input,parts,ratio,..} => {
                write!(f, "the input is not sorted by location: consecutive rows lie {ratio:.1}x farther apart on average than in spatially sorted data. tylertoo keeps the input's row order, so tiles over the size cap will merge or drop features unevenly and may show stripes. Sort the input first: ")?;
                f.write_str(&sort_advice(input, *parts))
            }
            Self::AssignMemoryUnderestimated {input,parts,predicted_bytes,observed_bytes,..} => {
                let mib = |b: u64| b as f64 / f64::from(1u32 << 20);
                write!(f, "the level assignment's working maps reached {:.0} MiB, over 4x the {:.0} MiB the preflight predicted from the input's row-group bounds: the memory estimate was low for this input's row-group layout, which crowds rows where later row groups overlap, so the run may need more memory than the preflight priced. Sort the input by location: ", mib(*observed_bytes), mib(*predicted_bytes))?;
                f.write_str(&sort_advice(input, *parts))
            }
            Self::PyramidSharedTiles {..} => write!(f, "{n} tile(s) shared across bands; counted once in the merged archive"),
            Self::PyramidSkippedTiles {..} => write!(f, "{n} tile(s) outside their band's declared zoom range skipped"),
            Self::PyramidMissingBounds {..} => write!(f, "{n} band archive(s) carried no usable bounds"),
            Self::PyramidMetadataConflict {..} => write!(f, "{n} publication metadata field(s) conflict across bands"),
            Self::PyramidMissingMetadata {..} => write!(f, "{n} band archive(s) carried no usable publication metadata"),
        }
    }
}

/// A disjoint source-feature loss, rather than a (feature, tile) counter.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct SourceLoss {
    /// Row index in the convert's input. At export, the row in the overview
    /// file when the file does not record its input rows.
    pub id: u64,
    /// Caller-provided MVT ID at export. It may repeat; `id` remains unique.
    #[serde(default)]
    pub feature_id: Option<u64>,
    /// Export zoom; absent for losses before level assignment.
    pub zoom: Option<u8>,
    /// Stage that removed the source feature.
    pub cause: SourceLossCause,
}

/// The stage responsible for an absent source feature. Of the causes its tiles
/// give, the first here is reported: one merged in any tile is drawn there.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum SourceLossCause {
    NonFiniteGeometry,
    MissingGeometry,
    Filtered,
    OutsideBbox,
    OutsideMask,
    Merged,
    EncodeDropped,
    Quantized,
    ValveDropped,
    ClipDropped,
}

/// Accounting must fail explicitly rather than truncate the loss partition.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum AccountingError {
    #[error("source accounting spill: {0}")]
    Io(#[from] std::io::Error),
}

/// A thread-safe sink borrowed by all stages of one operation.
#[derive(Debug)]
pub struct Diagnostics {
    emit_logs: bool,
    /// The zooms the run exports.
    pub(crate) zooms: std::ops::RangeInclusive<u8>,
    events: Mutex<Vec<Diagnostic>>,
    accounting: Mutex<accounting::Accounting>,
    input_rows: Mutex<Option<crate::input_set::StreamRowLocator>>,
    /// The user warnings logged so far, shared by the sinks of one run.
    warned: Arc<Mutex<BTreeSet<String>>>,
}

impl Default for Diagnostics {
    fn default() -> Self {
        Self {
            emit_logs: true,
            zooms: 0..=u8::MAX,
            events: Mutex::default(),
            accounting: Mutex::default(),
            input_rows: Mutex::default(),
            warned: Arc::default(),
        }
    }
}

impl Diagnostics {
    pub(crate) fn warn(&self, message: String) {
        self.once(Diagnostic::Advisory { count: 1, message });
    }

    pub(crate) fn disk_shortage(&self, message: String) {
        self.once(Diagnostic::DiskShortage { count: 1, message });
    }

    /// The sink of a run that exports only `zooms`.
    pub(crate) fn for_zooms(zooms: std::ops::RangeInclusive<u8>) -> Self {
        Self {
            zooms,
            ..Self::default()
        }
    }

    /// A sink of the same run as `run`: a user warning either has logged is
    /// not logged again by the other (#953).
    pub(crate) fn logging_with(mut self, run: &Self) -> Self {
        self.warned = Arc::clone(&run.warned);
        self
    }

    /// Whether no sink of this run has logged the user warning `event`.
    fn first_to_warn(&self, event: &Diagnostic) -> bool {
        self.warned
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(event.to_string())
    }

    /// Defer metadata warnings until the input is used by an operation.
    pub(crate) fn silent() -> Self {
        Self {
            emit_logs: false,
            ..Self::default()
        }
    }

    /// Track a loss by source row; a source drawn in any tile is never lost.
    ///
    /// # Errors
    /// Returns a spill I/O error if the row cannot be recorded.
    pub fn source_loss(
        &self,
        row: u64,
        zoom: Option<u8>,
        cause: SourceLossCause,
    ) -> Result<(), AccountingError> {
        self.accounting
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .record(row, None, zoom, Some(cause))
    }
    /// Track an exported row separately from its possibly duplicated MVT ID.
    pub(crate) fn source_member_loss(
        &self,
        row: u64,
        id: u64,
        zoom: u8,
        cause: SourceLossCause,
    ) -> Result<(), AccountingError> {
        self.accounting
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .record(row, Some(id), Some(zoom), Some(cause))
    }
    /// A source survives if any tile member survives the final valve.
    ///
    /// # Errors
    /// Returns a spill I/O error if the row cannot be recorded.
    pub fn source_emitted(&self, row: u64, zoom: u8) -> Result<(), AccountingError> {
        self.accounting
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .record(row, None, Some(zoom), None)
    }
    /// Disjoint losses, with convert rows restored to original input ordinals.
    ///
    /// # Errors
    /// Returns a spill I/O error if the snapshot cannot be prepared.
    pub fn source_losses(&self) -> Result<SourceLosses, AccountingError> {
        let mut losses = self.source_losses_for_plan()?;
        losses.input_rows = self
            .input_rows
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        Ok(losses)
    }
    /// Plans retain selected-stream addresses; shard replay rebases once.
    pub(crate) fn source_losses_for_plan(&self) -> Result<SourceLosses, AccountingError> {
        self.accounting
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .losses()
    }
    pub(crate) fn set_input_rows(&self, locator: crate::input_set::StreamRowLocator) {
        *self.input_rows.lock().unwrap_or_else(|e| e.into_inner()) = Some(locator);
    }
    pub(crate) fn source_row_ranges(&self) -> Vec<(u64, u64)> {
        self.input_rows
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map_or_else(Vec::new, |r| r.ranges())
    }
    pub(crate) fn input_row_count(&self) -> u64 {
        self.input_rows
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map_or(0, |r| r.len())
    }
    pub(crate) fn set_accounting_spill_dir(&self, path: Option<&std::path::Path>) {
        self.accounting
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .set_spill_dir(path);
    }
    pub(crate) fn set_python_loss_budget(&self, bytes: usize) {
        self.accounting
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .set_budget(bytes);
    }
    #[cfg(test)]
    fn resident_accounting_bytes(&self) -> usize {
        self.accounting.lock().unwrap().resident_bytes()
    }

    /// Aggregate completed child runs without logging their warnings again.
    pub fn extend(&self, events: impl IntoIterator<Item = Diagnostic>) {
        let mut existing = self.events.lock().unwrap_or_else(|e| e.into_inner());
        for event in events {
            if let Some(old) = existing.iter_mut().find(|old| old.same_kind(&event)) {
                old.accumulate(&event);
            } else {
                existing.push(event);
            }
        }
    }

    /// Aggregate an event. The first occurrence logs once in this run.
    pub fn record(&self, event: Diagnostic) {
        self.insert(event, false);
    }
    /// Aggregate an event that [`Self::record`] keeps quiet, and log it by
    /// itself: each is about an input of its own.
    pub(crate) fn record_each(&self, event: Diagnostic) {
        if self.emit_logs {
            log::warn!("{event}");
        }
        self.record(event);
    }
    /// Record a warning once in this run, even for multipart input.
    pub fn once(&self, event: Diagnostic) {
        self.insert(event, true);
    }
    /// Log an event that [`Self::record`] keeps quiet until all of the run is
    /// counted.
    pub(crate) fn log_total(&self, is: fn(&Diagnostic) -> bool) {
        if self.emit_logs {
            for event in self.snapshot() {
                if is(&event) {
                    log::warn!("{event}");
                }
            }
        }
    }
    /// Warn once how many features a finished run lost to the size limit, over
    /// all its layers and bands.
    pub(crate) fn log_reduced<'a>(events: impl IntoIterator<Item = &'a Diagnostic>) {
        let run = Self::default();
        let reduced = |event: &&Diagnostic| matches!(event, Diagnostic::FeaturesReduced { .. });
        run.extend(events.into_iter().filter(reduced).cloned());
        run.log_total(|_| true);
    }
    fn insert(&self, event: Diagnostic, once: bool) {
        if event.count() == 0 {
            return;
        }
        let mut events = self.events.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(existing) = events.iter_mut().find(|e| e.same_kind(&event)) {
            if !once {
                existing.accumulate(&event);
            }
        } else {
            if self.emit_logs {
                match &event {
                    Diagnostic::Wrapped { .. }
                    | Diagnostic::EncodeQuantized { .. }
                    | Diagnostic::PolygonRepaired { .. }
                    | Diagnostic::InvalidAfterSimplify { .. }
                    | Diagnostic::FullResolutionFallback { .. }
                    | Diagnostic::MemoryBudget { .. }
                    | Diagnostic::ValidationSkipped { .. } => log::info!("{event}"),
                    Diagnostic::CoveringRejected {
                        reason:
                            CoveringWarning::NoCovering
                            | CoveringWarning::UnsupportedPath
                            | CoveringWarning::NotFloat64
                            | CoveringWarning::NoFooterStatistics
                            | CoveringWarning::Reprojected,
                        ..
                    } => log::debug!("{event}"),
                    // The first says too little: `log_total` or `record_each`
                    // logs these.
                    Diagnostic::PolygonsAsPoints { .. }
                    | Diagnostic::FeaturesReduced { .. }
                    | Diagnostic::CellIdMissing { .. } => {}
                    _ if event.is_detail() => log::info!("{event}"),
                    _ if event.is_user_warning() => {
                        if self.first_to_warn(&event) {
                            log::warn!(target: USER_WARNING_LOG_TARGET, "{event}");
                        }
                    }
                    _ => log::warn!("{event}"),
                }
            }
            events.push(event);
        }
    }
    /// Deterministic aggregate order, independent of worker scheduling.
    pub fn snapshot(&self) -> Vec<Diagnostic> {
        let mut events = self
            .events
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        events.sort_by_cached_key(|event| serde_json::to_string(event).unwrap_or_default());
        events
    }
    /// Plans store source facts; memory advice belongs to the current process.
    pub(crate) fn snapshot_for_plan(&self) -> Vec<Diagnostic> {
        self.snapshot()
            .into_iter()
            .filter(|event| {
                !matches!(
                    event,
                    Diagnostic::MemoryBudget { .. }
                        | Diagnostic::Advisory { .. }
                        | Diagnostic::DiskShortage { .. }
                        | Diagnostic::AssignMemoryUnderestimated { .. }
                )
            })
            .collect()
    }

    /// Sum one kind of event without maintaining a parallel counter.
    pub fn count(&self, kind: &Diagnostic) -> usize {
        self.events
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .filter(|e| e.same_counter_kind(kind))
            .map(Diagnostic::count)
            .sum()
    }
}

fn wrapped_message(
    count: usize,
    total: usize,
    crs: Crs,
    exemplars: &[OutOfRangeExemplar],
) -> Option<String> {
    if count == 0 || total == 0 {
        return None;
    }
    let edge = match crs {
        Crs::Epsg4326 => "±180° longitude",
        Crs::Epsg3857 => "the ±20037508.34 m world edge in x",
    };
    let pct = count as f64 / total as f64 * 100.0;
    let exemplar = exemplar_text(exemplars, ExemplarEdge::Wrap);
    let stop = if exemplar.is_empty() { "" } else { "." };
    Some(format!(
        "{count} of {total} feature(s) ({pct:.1}%) reach past {edge} and are drawn \
         wrapped across the antimeridian.{exemplar}{stop} That is expected for 0..360 data \
         and dateline cells; otherwise check that the coordinates really are the \
         declared CRS."
    ))
}

fn range_exemplars(exemplars: &[OutOfRangeExemplar]) -> String {
    exemplar_text(exemplars, ExemplarEdge::OutOfRange)
}

fn exemplar_text(exemplars: &[OutOfRangeExemplar], edge: ExemplarEdge) -> String {
    if exemplars.is_empty() {
        return String::new();
    }
    let parts: Vec<String> = exemplars
        .iter()
        .map(|e| {
            let value = exemplar_value_text(e.value, edge.limit(e.axis));
            match e.part {
                None => format!("{} {value} (row {})", e.axis, e.row),
                Some(p) => format!("{} {value} (part {p}, row {})", e.axis, e.row),
            }
        })
        .collect();
    format!(" e.g. {}", parts.join(", "))
}

fn exemplar_value_text(value: f64, limit: f64) -> String {
    let short = format!("{value:.3}");
    match short.parse::<f64>() {
        Ok(rounded) if rounded.abs() > limit => short,
        _ => format!("{value}"),
    }
}

fn range_message(
    count: usize,
    total: usize,
    crs: Crs,
    max_abs: f64,
    exemplars: &[OutOfRangeExemplar],
) -> Option<String> {
    if count == 0 || total == 0 {
        return None;
    }
    let range = crs_coordinate_range(crs);
    let (label, text) = (range.label, range.text);
    let pct = count as f64 / total as f64 * 100.0;
    let advice = reprojection_advice(crs, max_abs);
    let exemplar = range_exemplars(exemplars);
    Some(format!(
        "{count} of {total} feature(s) ({pct:.1}%) reach beyond the {label} coordinate \
         range ({text}) and were dropped or clipped.{exemplar}{advice}"
    ))
}

fn unprojectable_message(count: usize, total: usize) -> Option<String> {
    if count == 0 || total == 0 {
        return None;
    }
    let pct = count as f64 / total as f64 * 100.0;
    Some(format!(
        "{count} of {total} feature(s) ({pct:.1}%) have valid coordinates but lie outside the \
         Web Mercator tiling domain (|lat| > 85.05°); these features cannot be tiled. \
         Web Mercator does not reach the poles — clip the input to |lat| ≤ 85.05° or use \
         a polar tiling scheme instead."
    ))
}

#[derive(Debug, Clone, Copy)]
enum ExemplarEdge {
    /// [`bbox_out_of_crs_range`]'s edges: x and longitude carry the export's
    /// one-world wrap (#342).
    OutOfRange,
    /// [`bbox_wraps`]'s edge: the world's own ±180° (#644).
    Wrap,
}

impl ExemplarEdge {
    /// The `|value|` an exemplar on `axis` lies beyond.
    fn limit(self, axis: &str) -> f64 {
        let wrap = match self {
            Self::OutOfRange => 3.0,
            Self::Wrap => 1.0,
        };
        match axis {
            "lon" => wrap * 180.0,
            "lat" => 90.0,
            "x" => wrap * WEBMERC_HALF_M,
            _ => crate::overview::convert::MERCATOR_MAX_Y_M,
        }
    }
}

/// Stream a report to an atomic output using bounded writer storage.
///
/// # Errors
/// Returns serialization or output I/O errors, leaving the previous file intact.
pub fn write_report(path: &std::path::Path, report: &impl Serialize) -> Result<(), std::io::Error> {
    use std::io::Write;
    let (file, pending) = crate::atomic_output::create(path)?;
    let mut writer = std::io::BufWriter::new(file);
    serde_json::to_writer_pretty(&mut writer, report).map_err(std::io::Error::other)?;
    writer.flush()?;
    drop(writer);
    pending.publish()
}

/// The `gpio sort hilbert` command for `input` (#768), per file when it has
/// several `parts`.
fn sort_advice(input: &str, parts: usize) -> String {
    if parts > 1 {
        format!(
            "run `gpio sort hilbert <part> <sorted part>` on each of the {parts} files under {}",
            gpio_inspect_arg(input)
        )
    } else {
        format!(
            "`gpio sort hilbert {} {}`",
            gpio_inspect_arg(input),
            gpio_inspect_arg(&hilbert_output(input))
        )
    }
}

/// Where the `gpio sort hilbert` hint writes: `<stem>-hilbert.parquet`
/// beside the input (#768).
fn hilbert_output(input: &str) -> String {
    format!(
        "{}-hilbert.parquet",
        input.strip_suffix(".parquet").unwrap_or(input)
    )
}

/// The shell-quoted path for a `gpio` hint (#708).
fn gpio_inspect_arg(path: &str) -> String {
    format!("'{}'", path.replace('\'', "'\\''"))
}

#[cfg(test)]
#[path = "diagnostics_tests.rs"]
mod api_tests;

#[cfg(test)]
mod tests {
    #[test]
    fn empty_levels_advice_names_the_flags_that_fill_the_level() {
        let text = super::Diagnostic::EmptyLevels {
            count: 1,
            levels: vec![0],
            gsd_min: 20.0,
            gsd_max: 20.0,
            input_features: 100,
            first_written_gsd: 10.0,
            first_written_zoom: Some(4),
        }
        .to_string();
        assert!(
            text.contains("pass --collapse --polygon-visibility 0"),
            "neither flag alone fills a level too coarse for one square (#947): {text}"
        );
        assert!(text.contains("reference/tuning/#geometry-detail"));
        let numbers: Vec<f64> = text
            .split(|c: char| !c.is_ascii_digit() && c != '.')
            .map(|s| s.trim_matches('.'))
            .filter(|s| !s.is_empty())
            .map(|s| s.parse().unwrap())
            .collect();
        assert_eq!(numbers, [1.0, 0.0, 20.0, 20.0, 100.0, 10.0, 4.0, 0.0]);
    }
    #[test]
    fn crs_assumed_hint_is_a_copy_pasteable_command() {
        let hint = |input: &str, root: &str| {
            Diagnostic::CrsAssumed {
                count: 1,
                input: input.to_owned(),
                root: root.to_owned(),
            }
            .to_string()
        };
        assert!(hint("/data/parts (800 partitions)", "/data/parts")
            .ends_with("`gpio inspect '/data/parts'`"));
        assert!(hint("/my data/a.parquet", "/my data/a.parquet")
            .ends_with("`gpio inspect '/my data/a.parquet'`"));
        assert!(hint("it's.parquet", "it's.parquet").ends_with(r"`gpio inspect 'it'\''s.parquet'`"));
    }

    use super::*;

    /// #821: reports returned together share the allowance, so a list one
    /// report would keep inline is spilled when it is one of several.
    #[test]
    fn python_losses_shared_by_reports_spill_sooner() {
        let sink = Diagnostics::default();
        sink.set_python_loss_budget(2048);
        for row in 0..2 {
            sink.source_loss(row, None, SourceLossCause::Filtered)
                .unwrap();
        }
        let losses = sink.source_losses().unwrap();
        assert!(losses.for_python().unwrap().python_path().is_none());
        assert!(losses.for_python_shared(2).unwrap().python_path().is_some());
    }

    #[test]
    fn prepared_python_losses_are_cleaned_up_until_published() {
        let dir = tempfile::tempdir().unwrap();
        let sink = Diagnostics::default();
        sink.set_accounting_spill_dir(Some(dir.path()));
        sink.set_python_loss_budget(1);
        sink.source_loss(0, None, SourceLossCause::Filtered)
            .unwrap();
        let prepared = sink.source_losses().unwrap().for_python().unwrap();
        let json = serde_json::to_value(&prepared).unwrap();
        let path = std::path::PathBuf::from(json["path"].as_str().unwrap());
        assert!(path.exists());
        drop(prepared);
        assert!(
            !path.exists(),
            "an undelivered report must clean up {path:?}"
        );
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn spilled_report_json_displays_non_utf8_paths_lossily() {
        use std::os::unix::ffi::OsStrExt;
        let dir = tempfile::tempdir().unwrap();
        let spill = dir.path().join(std::ffi::OsStr::from_bytes(b"spill-\xff"));
        std::fs::create_dir(&spill).unwrap();
        let sink = Diagnostics::default();
        sink.set_accounting_spill_dir(Some(&spill));
        sink.set_python_loss_budget(1);
        sink.source_loss(0, None, SourceLossCause::Filtered)
            .unwrap();
        let prepared = sink.source_losses().unwrap().for_python().unwrap();
        let report = dir.path().join("report.json");
        write_report(&report, &prepared).unwrap();
        let json: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&report).unwrap()).unwrap();
        assert_eq!(json["count"], 1);
        assert!(json["path"].as_str().unwrap().contains("spill-\u{fffd}"));
    }

    #[test]
    fn source_accounting_residency_is_bounded() {
        let sink = Diagnostics::default();
        for id in 0..100_000 {
            sink.source_loss(id, Some(4), SourceLossCause::ClipDropped)
                .unwrap();
            sink.source_emitted(id, 4).unwrap();
        }
        assert!(sink.resident_accounting_bytes() <= 1 << 20);
        assert!(sink.source_losses().unwrap().is_empty());
    }

    #[test]
    fn oversized_loss_reports_remain_exact_and_snapshots_are_immutable() {
        let sink = Diagnostics::default();
        sink.set_python_loss_budget(1);
        sink.source_loss(0, Some(4), SourceLossCause::Filtered)
            .unwrap();
        sink.source_loss(1, Some(4), SourceLossCause::Filtered)
            .unwrap();
        let snapshot = sink.source_losses().unwrap();
        sink.source_emitted(0, 4).unwrap();
        assert_eq!(snapshot.len(), 2);
        assert_eq!(sink.source_losses().unwrap().len(), 1);
        let json = serde_json::to_value(&snapshot).unwrap();
        assert_eq!(json.as_array().unwrap().len(), 2);
        let python = snapshot.for_python().unwrap();
        let json = serde_json::to_value(&python).unwrap();
        let path = std::path::PathBuf::from(json["path"].as_str().unwrap());
        python.publish_python();
        drop((sink, snapshot, python));
        assert_eq!(json["count"], 2);
        assert_eq!(std::fs::read_to_string(&path).unwrap().lines().count(), 2);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn accounting_spills_to_the_requested_volume_and_reports_io_errors() {
        let dir = tempfile::tempdir().unwrap();
        let sink = Diagnostics::default();
        sink.set_accounting_spill_dir(Some(dir.path()));
        std::fs::remove_dir(dir.path()).unwrap();
        assert!(matches!(
            sink.source_loss(10_000, None, SourceLossCause::Filtered),
            Err(AccountingError::Io(_))
        ));
    }

    #[test]
    fn child_run_aggregation_combines_context_totals() {
        let sink = Diagnostics::default();
        let event = Diagnostic::Unprojectable {
            count: 1,
            context: Some(RangeContext {
                total: 10,
                crs: Crs::Epsg4326,
                max_abs: 0.0,
            }),
        };
        sink.extend([event.clone(), event]);
        assert!(sink.snapshot()[0]
            .to_string()
            .contains("2 of 20 feature(s) (10.0%)"));
    }

    #[test]
    fn persisted_diagnostics_exclude_process_memory_advice() {
        let sink = Diagnostics::default();
        sink.record(Diagnostic::MemoryBudget {
            count: 1,
            machine: Some(99),
            limit: 10,
        });
        sink.record(Diagnostic::NonFiniteGeometry { count: 2 });
        // #928: a streamed run's memory warning, so a plan saved by it
        // matches the table path's byte for byte.
        sink.record(Diagnostic::AssignMemoryUnderestimated {
            count: 1,
            input: "in.parquet".into(),
            parts: 1,
            predicted_bytes: 1,
            observed_bytes: 2,
        });
        assert_eq!(
            sink.snapshot_for_plan(),
            vec![Diagnostic::NonFiniteGeometry { count: 2 }]
        );
        assert_eq!(
            sink.snapshot().len(),
            3,
            "reports retain the run's memory advice"
        );
    }
}
