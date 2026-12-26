//! Shared metadata model for GeoParquet overviews.
//!
//! This module implements the footer metadata schema of the GeoParquet
//! Overviews specification (`context/OVERVIEWS_SPEC.md`, §3) and the GSD/zoom
//! mapping (§5.2).
//!
//! [`Generalization`] records how a file's levels were made. The footer
//! object it is part of is `super::levels`'s.

use std::collections::BTreeMap;

use geo::{Geometry, MapCoordsInPlace};
use serde::{Deserialize, Serialize};

/// Footer metadata key under which the overviews JSON object is stored.
///
/// Per spec §3.1: the incubation key is `geo:overviews`,
/// designed for verbatim merger into the `geo` metadata via the official
/// GeoParquet spec process. Implementations MUST keep it a single named
/// constant so the eventual rename is a one-line change.
pub const OVERVIEWS_KEY: &str = "geo:overviews";

/// Web Mercator equatorial circumference in meters (§5.2).
pub const WEBMERC_CIRCUMFERENCE_M: f64 = 40_075_016.69;

/// Assumed tile-band reference for the GSD derivation (§5.2, ~4x a 256px tile).
pub const GSD_TILE_BASE: f64 = 1024.0;

/// The coordinates a file's geometry is stored in (spec §7.1).
///
/// Convert computes in Web Mercator meters whatever the input stores (#870): each
/// geometry goes through `Crs::geometry_to_mercator` as it is decoded.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub enum Crs {
    /// Geographic lon/lat degrees.
    Epsg4326,
    /// Web Mercator meters.
    Epsg3857,
}

impl Crs {
    /// `(x, y)` in Web Mercator meters.
    #[inline]
    pub(crate) fn to_mercator(self, x: f64, y: f64) -> (f64, f64) {
        match self {
            Crs::Epsg3857 => (x, y),
            Crs::Epsg4326 => crate::world::lnglat_to_metres(x, y),
        }
    }

    /// `[xmin, ymin, xmax, ymax]` in Web Mercator meters: exact, as each axis
    /// is projected on its own and in order. `xmin > xmax` stays inverted.
    pub(crate) fn bbox_to_mercator(self, [x0, y0, x1, y1]: [f64; 4]) -> [f64; 4] {
        let ((x0, y0), (x1, y1)) = (self.to_mercator(x0, y0), self.to_mercator(x1, y1));
        [x0, y0, x1, y1]
    }

    /// `g`, projected in place.
    pub(crate) fn geometry_to_mercator(self, mut g: Geometry<f64>) -> Geometry<f64> {
        if self != Crs::Epsg3857 {
            g.map_coords_in_place(|c| self.to_mercator(c.x, c.y).into());
        }
        g
    }
}

/// Ground sample distance (meters) for a Web Mercator zoom level (§5.2), using
/// an explicit tile-band `base` instead of the [`GSD_TILE_BASE`] default.
///
/// `gsd(z, base) = 40_075_016.69 / base / 2^z`. The `base` is the cogp-rs
/// CLI-configurable knob (spec §5.2): a larger base yields smaller GSDs at every
/// zoom (finer detail retained / less thinning), a smaller base yields larger
/// GSDs (coarser / more thinning). See `docs/reference/tuning.md`.
pub fn gsd_with_base(z: u8, base: f64) -> f64 {
    WEBMERC_CIRCUMFERENCE_M / base / 2f64.powi(z as i32)
}

/// Ground sample distance (meters) for a Web Mercator zoom level (§5.2).
///
/// `gsd(z) = 40_075_016.69 / 1024 / 2^z` — matches the cogp-rs convention.
/// Thin wrapper over [`gsd_with_base`] with the default [`GSD_TILE_BASE`].
pub fn gsd(z: u8) -> f64 {
    gsd_with_base(z, GSD_TILE_BASE)
}

/// Inverse of [`gsd`]: the (fractional) Web Mercator zoom for a target GSD.
///
/// `z = log2(40_075_016.69 / 1024 / gsd)`. Returns a float; callers that need
/// an integer band should round/floor per their selection policy.
pub fn zoom_for_gsd(target_gsd: f64) -> f64 {
    libm::log2(WEBMERC_CIRCUMFERENCE_M / GSD_TILE_BASE / target_gsd)
}

/// How much memory every phase may hold.
///
/// It sets how wide the read-ahead, the compute window and the writer's
/// encodes run (`MemoryBudget::fit`, #788), and whether the export spills. It changes only speed and peak memory, except
/// for large line inputs with default coalescing limits. Output bytes are
/// identical across thread counts.
///
/// `bounded` keeps main's footprint *for the same allocator*. The CLI and
/// Python extension also disable mimalloc's purge delay under `bounded`
/// (#851), and shorten it to 100 ms under `auto` or a memory limit (#870, #922).
/// Eagerly committed arenas and transparent huge pages can still add
/// overhead. A `--no-default-features` build uses the system allocator except
/// on musl (#739, #788).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
#[non_exhaustive]
pub enum MemoryProfile {
    /// Size every phase to the machine (#788): the read-ahead, the compute
    /// window and the writer's encodes each take a share of one allowance
    /// (60% of available memory, the env override or the cgroup limit),
    /// priced from the Parquet footers. The resolved choices are logged.
    /// This is the default.
    #[default]
    Auto,
    /// No limit: every phase runs at its maximum. Fastest.
    Speed,
    /// The smallest footprint. Every phase is capped at or below main's: at
    /// most 4 readers 4 batches deep, at most 4 batches in flight through
    /// pass 2 whatever `in_flight_batches` asks for, and 4 encodes. The memory allowance can only shrink the caps.
    Bounded,
}

impl MemoryProfile {
    /// The CLI / Python spelling, the inverse of [`FromStr`](std::str::FromStr).
    pub fn as_str(self) -> &'static str {
        match self {
            MemoryProfile::Auto => "auto",
            MemoryProfile::Speed => "speed",
            MemoryProfile::Bounded => "bounded",
        }
    }
}

/// The spelling [`MemoryProfile::as_str`] gives.
impl std::fmt::Display for MemoryProfile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for MemoryProfile {
    type Err = String;

    /// Parse the CLI / Python spelling (auto|speed|bounded), case-sensitively.
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "auto" => Ok(MemoryProfile::Auto),
            "speed" => Ok(MemoryProfile::Speed),
            "bounded" => Ok(MemoryProfile::Bounded),
            other => Err(format!("invalid profile '{other}' (auto|speed|bounded)")),
        }
    }
}

/// The line-thinning factor a footer leaves out (§3.5): the default when
/// [`Generalization::line_thinning`] was added, not today's.
pub(crate) const UNRECORDED_LINE_THINNING: f64 = 1.0;

/// OPTIONAL, informative per-level generalization provenance (§3.5).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Generalization {
    /// Engine identifier, e.g. `"tylertoo 0.6.0"`.
    pub engine: String,
    /// OPTIONAL GSD tile-band base used to derive per-level GSDs from zooms
    /// (spec §5.2; the cogp-rs `base` knob). Absent when the default
    /// [`GSD_TILE_BASE`] (1024) was used — the footer `levels[].gsd` already
    /// imply it — and present (a single named provenance value) only when a
    /// non-default `--gsd-base` was chosen. Readers MUST tolerate its absence.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gsd_base: Option<f64>,
    /// Parallel to the top-level `levels` array.
    pub levels: Vec<GeneralizationLevel>,
    /// OPTIONAL cascading-simplification provenance (§3.5, additive;
    /// informative). `Some(true)` when each coarser level's geometry
    /// was simplified from the next-finer level's already-simplified output
    /// (tippecanoe-style, #218) rather than from the source geometry — the
    /// generalization is not reproducible from
    /// `levels[].simplify_tolerance_m` alone without knowing this. Absent
    /// when cascading was off (`--no-cascade`); readers MUST tolerate its
    /// absence.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cascade: Option<bool>,
    /// OPTIONAL below-tolerance collapse disposition (§3.5, additive;
    /// informative; #279). `"point"` when sub-visibility polygons were
    /// collapsed to representative points (`--collapse`, spec §7.5) or
    /// `"square"` when they emitted area-dithered ~1×GSD placeholder squares
    /// (`--collapse-square`, tippecanoe tiny-polygon reduction). Absent when
    /// they were dropped (the default) or on files written before this field
    /// existed; readers MUST tolerate its absence.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub collapse: Option<String>,
    /// OPTIONAL zoom-band representation provenance (§3.5, additive;
    /// informative; #317 / #279). One entry per requested band: the
    /// inclusive `[lo, hi]` zoom range and the representation keyword
    /// (`"point"`, `"square"`, or `"geom"`). Absent when no bands were
    /// requested (`--representation` not passed) or on files written before
    /// this field existed; readers MUST tolerate its absence. The per-level
    /// `geometry_types` union remains the normative signal that a level's
    /// geometry type differs from the primary declared type.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub representation: Option<Vec<RepresentationBandProvenance>>,
    /// OPTIONAL cell-winner ranking provenance (§3.5, additive; informative).
    ///
    /// Records how the assignment engine broke ties for which feature wins a
    /// grid cell (class-aware priority, Q1). Absent on files written before
    /// this field existed; readers MUST tolerate its absence.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ranking: Option<RankingProvenance>,
    /// OPTIONAL entry-zoom ladder provenance (§3.5, additive; informative;
    /// #446).
    ///
    /// Records the magnitude ladder (#364) as the run resolved it: the rungs
    /// that matched the column's data, not the rungs requested. A ladder
    /// exempts the features it places from the visibility gate and cell-winner
    /// thinning, so [`ranking`](Self::ranking) alone misdescribes a laddered
    /// file: it still names the tier that ranks the *unladdered* features
    /// (often `size-fallback`). Absent when no ladder was requested, when the
    /// ladder placed no feature (a `--gsd` plan with no zooms to anchor it, a
    /// column with no matching value), or on files written before this field
    /// existed; readers MUST tolerate its absence.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entry_zoom: Option<EntryZoomProvenance>,
    /// OPTIONAL density-budget provenance (§3.5, additive; informative).
    ///
    /// Records the per-level density budget applied after cell-winner thinning
    /// (Q2): the geometric drop-rate and the spatial-fairness gamma. Absent when
    /// the budget was disabled (`--no-density-drop`) or on files written before
    /// this field existed; readers MUST tolerate its absence.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub density_drop: Option<DensityProvenance>,
    /// OPTIONAL line-thinning provenance (§3.5, additive; informative;
    /// #803): the `--line-thinning` grid cell, as a multiple of the level
    /// GSD, when it was not 1. Absent on files
    /// written before this field; readers MUST tolerate its absence.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line_thinning: Option<f64>,
    /// OPTIONAL point-clustering provenance (§3.5, additive; spec §12 draft).
    ///
    /// Records that clustering was enabled (Q4): the name of the cluster-size
    /// column (`point_count`) and any accumulated attribute columns. Absent
    /// when clustering was off (`--cluster` not passed) or on files written
    /// before this field existed; readers MUST tolerate its absence.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clustering: Option<ClusteringProvenance>,
    /// OPTIONAL line-coalescing provenance (§3.5, additive; spec §13 draft).
    ///
    /// Records that line network coalescing was enabled (Q3): the endpoint
    /// snap tolerance (in GSD multiples) and the name of the
    /// merged-segment-count column (`coalesced_count`). Absent when
    /// coalescing was off (`--coalesce-lines` not passed) or on files
    /// written before this field existed; readers MUST tolerate its absence.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub coalescing: Option<CoalescingProvenance>,
    /// OPTIONAL reserved-column rename provenance (§3.5, additive;
    /// informative; #288 / #359).
    ///
    /// Maps each **renamed output column** to the **source column name** it
    /// was moved aside from, when an input column collided with a reserved
    /// overview column (`level`, and `point_count` / `coalesced_count` in the
    /// modes that append them). The rename is a necessary property of *this
    /// file* — the reserved column is authoritative here — but it is not a
    /// property of the data, so a reader that does not carry the reserved
    /// column forward (the PMTiles export drops `level` from MVT properties)
    /// can restore the name the caller's data actually had.
    ///
    /// Direction is output → source, so restoration is a direct lookup on a
    /// schema field name. Absent when nothing was renamed, which keeps the
    /// footer of every such run byte-identical to before this field existed;
    /// readers MUST tolerate its absence.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub renamed_columns: Option<BTreeMap<String, String>>,
    /// OPTIONAL partial-overview marker (§3.5, additive; #541).
    ///
    /// `Some(z)` when the file was written under a convert-side zoom ceiling
    /// (the coarse job of a sharded build): the level plan reached finer than
    /// `z`, but only the levels at or coarser than `z` were materialized. The
    /// file is then a **partial** overview — its finest level is an ordinary
    /// simplified level, *not* the verbatim finest level of a complete file,
    /// and every level finer than `z` is missing. A consumer MUST
    /// NOT treat such a file as a complete pyramid: tylertoo's export refuses
    /// to emit zooms past `z`, and the validator reports the file as not
    /// conforming (§2.3 cannot hold). Absent on every complete file, which
    /// keeps their footers byte-identical to before this field existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub zoom_ceiling: Option<u8>,
    /// Whether the file holds one data shard's rows. A cluster's members can
    /// then lie in another shard, so the levels' point totals differ.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub source_subset: bool,
}

/// How line coalescing was applied for a conversion (Q3, spec §13 draft).
///
/// Additive, OPTIONAL provenance embedded in [`Generalization`] (§3.5).
/// When present with `enabled: true`, the file carries the named
/// `coalesced_count` column (INT32, all 1 at the finest level);
/// the validator checks those structural facts.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CoalescingProvenance {
    /// Whether coalescing was applied. Always `true` when the block is
    /// emitted; present for forward compatibility.
    pub enabled: bool,
    /// Endpoint snap tolerance in GSD multiples (per level, the snap
    /// distance is `snap_tolerance_gsd_factor × gsd`).
    pub snap_tolerance_gsd_factor: f64,
    /// Junction continuation threshold, degrees (`0` = strict degree-2
    /// chaining; §13.4). REQUIRED of writers; readers MUST treat absence
    /// as *unknown*, never as an implied default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub junction_angle: Option<f64>,
    /// Per-level candidate-line ceiling (§13.4): levels whose candidate
    /// line count exceeded it were written uncoalesced (memory guard).
    /// REQUIRED of writers; readers MUST treat absence as *unknown*, never
    /// as an implied default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_level_rows: Option<u64>,
    /// Name of the merged-segment-count column (this implementation:
    /// `coalesced_count`).
    pub coalesced_count_column: String,
    /// OPTIONAL: whether coalescing merged anything (§13.4, additive,
    /// informative; #541 review). `Some(true)` when at least one chain joined
    /// two or more segments at **any planned** coarser level —
    /// including levels a zoom ceiling ([`Generalization::zoom_ceiling`]) did
    /// not materialize — and `Some(false)` when every chain was a single
    /// segment. It is a property of the conversion, not of which levels this
    /// file happens to hold, so a capped (partial) file and the full run it
    /// is a prefix of agree on it. The PMTiles export uses it to decide
    /// whether `coalesced_count` is worth publishing (#379), and falls back to
    /// the column's row-group statistics when a writer left it out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub merged: Option<bool>,
}

/// How point clustering was applied for a conversion (Q4, spec §12 draft).
///
/// Additive, OPTIONAL provenance embedded in [`Generalization`] (§3.5).
/// When present with `enabled: true`, the file carries the named
/// `point_count` column (INT64 NOT NULL) and the listed accumulated columns;
/// the validator checks those structural facts.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ClusteringProvenance {
    /// Whether clustering was applied. Always `true` when the block is
    /// emitted; present for forward compatibility.
    pub enabled: bool,
    /// Name of the cluster-size column (this implementation: `point_count`).
    pub point_count_column: String,
    /// Columns whose values were aggregated across clustered points.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub accumulated: Vec<AccumulatedColumn>,
    /// Category count columns whose per-row sum equals `point_count`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub categories: Option<ClusterCategories>,
}

/// Source column and value slots for per-cluster category counts.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ClusterCategories {
    /// Source string column name, used as the `COLUMN:value` prefix.
    pub column: String,
    /// Value labels in count-column order, including `other` when needed.
    pub values: Vec<String>,
}

impl ClusterCategories {
    /// The output column that counts `value`: `COLUMN:value`.
    pub fn count_column(&self, value: &str) -> String {
        format!("{}:{value}", self.column)
    }
}

/// One accumulated attribute column in [`ClusteringProvenance`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AccumulatedColumn {
    /// Source column name.
    pub column: String,
    /// Aggregation operator: `sum`, `max`, `min`, or `mean`.
    pub op: String,
}

/// How the per-level density budget was applied for a conversion (Q2).
///
/// Additive, OPTIONAL, informative provenance embedded in [`Generalization`]
/// (§3.5). Records the tippecanoe-style drop-rate budget and the spatial
/// fairness (gamma) used to decide which cell-winner survivors were dropped to
/// meet each level's budget.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DensityProvenance {
    /// Per-level geometric drop rate: each coarser level keeps `1/drop_rate` of
    /// the next finer level's feature budget.
    pub drop_rate: f64,
    /// Spatial-fairness strength: `1.0` = proportional cut; larger = sublinear
    /// (dense neighborhoods kept to the `1/gamma` power of their population).
    pub gamma: f64,
    /// Points the busiest tile of a level kept before the budget thinned it
    /// further (#947). The setting, whether or not a level reached it; absent
    /// when it is 0 or the budget also thins lines or polygons.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tile_target: Option<usize>,
    /// Super-cell edge length used for fairness, as a multiple of the level GSD.
    pub supercell_gsd_factor: f64,
    /// Whether the budget also dropped lines (`--drop-lines`, #803).
    /// Written only when true; absent on files written before it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub drop_lines: bool,
    /// Whether the budget also dropped polygons (`--drop-polygons`, #803).
    /// Written only when true; absent on files written before it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub drop_polygons: bool,
}

/// How the cell-winner priority (sort) key was chosen for a conversion (Q1).
///
/// Additive, OPTIONAL, informative provenance embedded in [`Generalization`]
/// (§3.5). Records the ranking *tier* that produced the per-feature sort key,
/// so a reviewer can see whether a coarse render was ranked by class, by a
/// numeric column, or fell back to size.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct RankingProvenance {
    /// One of: `explicit-sort-key`, `class-ranking`, `auto-overture-roads`,
    /// `auto-confidence`, `size-fallback`.
    pub mode: String,
    /// Source column the ranking read, when one applies (`size-fallback` has
    /// none).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub column: Option<String>,
    /// The categorical value→priority map, when small enough to be useful
    /// (class-ranking tiers only). Higher priority wins the cell.
    ///
    /// Serialized as a JSON object map (spec §3.5), e.g.
    /// `{"motorway": 5, "primary": 4}`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ranks: Option<BTreeMap<String, f64>>,
    /// Priority assigned to a present-but-unrecognized categorical value
    /// (class-ranking tiers only). Loses to every named rank, beats a null.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unknown_rank: Option<f64>,
}

/// How an entry-zoom ladder placed features for a conversion (#364, #446).
///
/// Additive, OPTIONAL, informative provenance embedded in [`Generalization`]
/// (§3.5). Records the ladder as resolved against the column's data, so
/// `rungs` gives every feature's entry zoom directly; when the map is omitted
/// for size, a `dense-rank` ladder is still rebuilt from the column's values,
/// `step`, `base_zoom`, and `max_zoom`.
///
/// `mode` stays a string, like [`RankingProvenance::mode`], so a reader
/// keeps parsing a footer whose writer added a mode it does not know.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EntryZoomProvenance {
    /// `dense-rank` (`--magnitude-ladder`: the column's distinct values ranked
    /// descending, one rung per `step` zooms from `base_zoom`) or `explicit`
    /// (`--entry-zoom`: hand-placed rungs).
    pub mode: String,
    /// Column the ladder read, as named in this file (after any
    /// reserved-column rename, see [`Generalization::renamed_columns`]).
    pub column: String,
    /// Zooms between consecutive rungs (`dense-rank` only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step: Option<u8>,
    /// Zoom of rung 0, the coarsest PLANNED level's zoom (`dense-rank` only).
    /// Recorded because the footer's `levels` omit empty levels.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_zoom: Option<u8>,
    /// Finest PLANNED level's zoom (`dense-rank` only). A value whose rank
    /// lands past it gets no rung. Recorded because a zoom ceiling cuts the
    /// footer's finest levels.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_zoom: Option<u8>,
    /// Number of rungs in the resolved ladder, whether or not `rungs` lists
    /// them.
    pub rung_count: usize,
    /// The resolved `value → entry zoom` rungs, present when there are at
    /// most 64. Keys are the matched column values as shortest round-trip
    /// decimals (an `f32` `0.3` appears as `"0.30000001192092896"`), in a JSON
    /// object map like `ranking.ranks`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rungs: Option<BTreeMap<String, u8>>,
}

/// One zoom band of the representation-selector provenance (§3.5; #317 /
/// #279).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RepresentationBandProvenance {
    /// Inclusive `[lo, hi]` zoom range of the band.
    pub zooms: [u8; 2],
    /// Representation keyword: `"point"`, `"square"`, or `"geom"`.
    pub repr: String,
}

/// One entry of the [`Generalization`] provenance block (§3.5).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GeneralizationLevel {
    /// World-space simplification tolerance, meters.
    pub simplify_tolerance_m: f64,
    /// Cell-winner thinning factor.
    pub thinning_factor: f64,
    /// Minimum bbox-diagonal kept, meters.
    pub visibility_gate_m: f64,
    /// Union of geometry kinds present at this level.
    pub geometry_types: Vec<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The CLI's `--profile` / `--row-group-size-policy` values and
    /// Python's `sort_direction` parse through core, exactly and only as
    /// spelled (the CLI reference lists them as the possible values).
    #[test]
    fn option_enums_parse_their_cli_spellings() {
        use crate::overview::assign::SortDirection;
        use crate::overview::writer::RowGroupSizePolicy;

        assert_eq!("auto".parse(), Ok(MemoryProfile::Auto));
        assert_eq!("speed".parse(), Ok(MemoryProfile::Speed));
        assert_eq!("bounded".parse(), Ok(MemoryProfile::Bounded));
        assert_eq!("desc".parse(), Ok(SortDirection::Desc));
        assert_eq!("asc".parse(), Ok(SortDirection::Asc));
        assert_eq!("constant".parse(), Ok(RowGroupSizePolicy::Constant));
        assert_eq!("zoom-scaled".parse(), Ok(RowGroupSizePolicy::ZoomScaled));

        let err = "Auto".parse::<MemoryProfile>().unwrap_err();
        assert!(err.contains("'Auto'") && err.contains("auto|speed|bounded"));
        assert!("zoom_scaled".parse::<RowGroupSizePolicy>().is_err());
        assert!("".parse::<MemoryProfile>().is_err());
        assert!("ASC".parse::<SortDirection>().is_err());
    }

    #[test]
    fn gsd_reference_values() {
        // Spec §5.2 reference table.
        assert!((gsd(2) - 9783.94).abs() < 0.01);
        assert!((gsd(4) - 2445.98).abs() < 0.01);
        assert!((gsd(6) - 611.50).abs() < 0.01);
        assert!((gsd(9) - 76.44).abs() < 0.01);
    }

    #[test]
    fn gsd_with_base_default_matches_const_gsd() {
        // The parameterized variant with the default base is identical to the
        // constant-base `gsd` (byte-for-byte f64), for every zoom.
        for z in 0u8..=16 {
            assert_eq!(gsd_with_base(z, GSD_TILE_BASE), gsd(z), "z={z}");
        }
    }

    #[test]
    fn gsd_with_base_scales_inversely_with_base() {
        // Doubling the base halves the GSD at every zoom; halving doubles it.
        for z in 0u8..=12 {
            let d = gsd(z);
            assert!((gsd_with_base(z, GSD_TILE_BASE * 2.0) - d / 2.0).abs() < 1e-9);
            assert!((gsd_with_base(z, GSD_TILE_BASE / 2.0) - d * 2.0).abs() < 1e-9);
        }
    }

    #[test]
    fn zoom_for_gsd_inverts_gsd() {
        for z in 0u8..=16 {
            let back = zoom_for_gsd(gsd(z));
            assert!((back - z as f64).abs() < 1e-9, "z={z} back={back}");
        }
    }

    /// The provenance blocks (§3.5): each reads back as written, a map as a
    /// JSON object, and one that does not apply is left out.
    #[test]
    fn provenance_reads_back_and_leaves_out_what_does_not_apply() {
        let bare = r#"{"engine":"tylertoo test","levels":[]}"#;
        let mut g: Generalization = serde_json::from_str(bare).unwrap();
        assert_eq!(serde_json::to_string(&g).unwrap(), bare);

        g.ranking = Some(RankingProvenance {
            mode: "auto-overture-roads".into(),
            column: Some("road_class".into()),
            ranks: Some([("motorway".into(), 18.0), ("service".into(), 11.0)].into()),
            unknown_rank: Some(0.0),
        });
        g.entry_zoom = Some(EntryZoomProvenance {
            mode: "explicit".into(),
            column: "magnitude".into(),
            step: None,
            base_zoom: None,
            max_zoom: None,
            rung_count: 2,
            rungs: Some([("250".into(), 5), ("5000".into(), 2)].into()),
        });
        g.density_drop = Some(DensityProvenance {
            drop_rate: 1.8,
            gamma: 1.5,
            tile_target: Some(4000),
            supercell_gsd_factor: 128.0,
            drop_lines: false,
            drop_polygons: false,
        });
        g.clustering = Some(ClusteringProvenance {
            enabled: true,
            point_count_column: "point_count".into(),
            accumulated: vec![AccumulatedColumn {
                column: "confidence".into(),
                op: "mean".into(),
            }],
            categories: None,
        });
        g.coalescing = Some(CoalescingProvenance {
            enabled: true,
            snap_tolerance_gsd_factor: 1.0,
            junction_angle: Some(0.0),
            max_level_rows: Some(2_000_000),
            coalesced_count_column: "coalesced_count".into(),
            merged: None,
        });
        g.renamed_columns = Some([("level_".into(), "level".into())].into());
        let json = serde_json::to_string(&g).unwrap();
        for block in [
            r#""ranking":{"mode":"auto-overture-roads","column":"road_class","ranks":{"motorway":18.0,"service":11.0},"unknown_rank":0.0}"#,
            r#""entry_zoom":{"mode":"explicit","column":"magnitude","rung_count":2,"rungs":{"250":5,"5000":2}}"#,
            r#""density_drop":{"drop_rate":1.8,"gamma":1.5,"tile_target":4000,"supercell_gsd_factor":128.0}"#,
            r#""clustering":{"enabled":true,"point_count_column":"point_count","accumulated":[{"column":"confidence","op":"mean"}]}"#,
            r#""coalescing":{"enabled":true,"snap_tolerance_gsd_factor":1.0,"junction_angle":0.0,"max_level_rows":2000000,"coalesced_count_column":"coalesced_count"}"#,
            r#""renamed_columns":{"level_":"level"}"#,
        ] {
            assert!(json.contains(block), "missing {block} in {json}");
        }
        assert_eq!(serde_json::from_str::<Generalization>(&json).unwrap(), g);

        // Past 64 rungs only their count remains.
        g.entry_zoom = Some(EntryZoomProvenance {
            mode: "dense-rank".into(),
            column: "magnitude".into(),
            step: Some(1),
            base_zoom: Some(2),
            max_zoom: Some(6),
            rung_count: 65,
            rungs: None,
        });
        let json = serde_json::to_string(&g).unwrap();
        let block = r#""entry_zoom":{"mode":"dense-rank","column":"magnitude","step":1,"base_zoom":2,"max_zoom":6,"rung_count":65}"#;
        assert!(json.contains(block), "{json}");
        assert_eq!(serde_json::from_str::<Generalization>(&json).unwrap(), g);
    }
}
