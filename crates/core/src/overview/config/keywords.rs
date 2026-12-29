//! Syntax shared by CLI flags and Python keywords. Ordinary values are
//! deserialized into the engine options; there is no second option model.

use serde::de::DeserializeOwned;
use serde::Serialize;
use serde_json::{Map, Value};

use super::SizeCap;
use super::{class_ranking, collapse_mode, entry_zoom, representation, ConfigError};
use crate::overview::convert::{ConvertError, ConvertOptions, GeneralizationOverrides, LevelPlan};
use crate::overview::export::ExportOptions;

/// Transfer a keyword value without erasing non-finite numbers as null.
///
/// # Errors
/// Returns a diagnostic naming the keyword for unsupported or non-finite values.
pub fn deserialize_value<'de>(
    keyword: &str,
    deserializer: impl serde::Deserializer<'de>,
) -> Result<Value, ConfigError> {
    super::values::deserialize(deserializer)
        .map_err(|detail| error("keywords", format!("{keyword}: {detail}")))
}

/// Structured class-rank syntax, shared with the native Python deserializer.
#[derive(Debug, Default, serde::Serialize, serde::Deserialize)]
#[serde(default)]
struct ClassRankSyntax {
    class_rank: Option<String>,
    class_rank_column: Option<String>,
    class_ranks: Option<std::collections::BTreeMap<String, f64>>,
    class_rank_unknown: Option<f64>,
}

impl ClassRankSyntax {
    /// Check ranks before a JSON-backed surface can erase NaN or infinity.
    ///
    /// # Errors
    /// Returns the core rank diagnostic for a non-finite priority.
    fn validate(&self) -> Result<(), ConfigError> {
        let ranks = self
            .class_ranks
            .as_ref()
            .map(|ranks| {
                ranks
                    .iter()
                    .map(|(key, value)| (key.clone(), *value))
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        super::check_ranks_finite(&ranks, self.class_rank_unknown)
    }
}

/// Check structured ranks without losing non-finite numbers to JSON.
///
/// # Errors
/// Returns a diagnostic naming the keyword for invalid types, or the shared
/// rank diagnostic for a non-finite priority.
pub fn validate_rank_syntax<'de>(
    deserializer: impl serde::Deserializer<'de>,
) -> Result<(), ConfigError> {
    let syntax: ClassRankSyntax =
        serde_path_to_error::deserialize(deserializer).map_err(|e| error("rank syntax", e))?;
    syntax.validate()
}

fn error(option: &'static str, error: impl std::fmt::Display) -> ConfigError {
    ConfigError::InvalidSpec {
        option,
        message: format!("{option}: {error}"),
    }
}

fn take<T: DeserializeOwned + Default>(
    values: &mut Map<String, Value>,
    key: &'static str,
) -> Result<T, ConfigError> {
    values
        .remove(key)
        .map(serde_json::from_value)
        .transpose()
        .map_err(|e| error(key, e))
        .map(Option::unwrap_or_default)
}

/// Overlay keywords on a core default. A nested core group owns its leaves:
/// finding it uses its serde names, so a new ordinary field needs no wiring.
fn overlay(base: &mut Map<String, Value>, values: &mut Map<String, Value>) {
    for (name, value) in base.iter_mut() {
        if let Some(nested) = value.as_object_mut() {
            overlay(nested, values);
        } else if let Some(replacement) = values.remove(name) {
            *value = replacement;
        }
    }
}

pub(super) fn deserialize<T: Serialize + DeserializeOwned>(
    base: T,
    mut values: Map<String, Value>,
) -> Result<T, ConfigError> {
    let mut base = serde_json::to_value(base).map_err(|e| error("options", e))?;
    let original = values.clone();
    let defaults = base.clone();
    overlay(
        base.as_object_mut().expect("options serialize as objects"),
        &mut values,
    );
    // Let serde's deny_unknown_fields diagnose leftover keys.
    base.as_object_mut()
        .expect("options serialize as objects")
        .extend(values);
    serde_json::from_value(base).map_err(|error_value| {
        for (key, value) in original {
            let mut candidate = defaults.clone();
            let mut supplied = Map::from_iter([(key.clone(), value)]);
            overlay(
                candidate.as_object_mut().expect("options are objects"),
                &mut supplied,
            );
            candidate
                .as_object_mut()
                .expect("options are objects")
                .extend(supplied);
            if let Err(detail) = serde_json::from_value::<T>(candidate) {
                return error("options", format!("{key}: {detail}"));
            }
        }
        error("options", error_value)
    })
}

/// Refuse a keyword that an earlier release took, by name.
///
/// # Errors
/// `values` holds one.
pub fn refuse_removed(values: &Map<String, Value>) -> Result<(), ConfigError> {
    match [
        ("mode", super::ONE_LAYOUT),
        ("cogp_compat", super::ONE_LAYOUT),
        ("coverage_fill", super::NO_COVERAGE_FILL),
    ]
    .into_iter()
    .find(|(name, _)| values.contains_key(*name))
    {
        Some((option, reason)) => Err(ConfigError::OptionRemoved { option, reason }),
        None => Ok(()),
    }
}

/// Parse convert syntax, then deserialize ordinary keywords into core options.
///
/// # Panics
/// Panics if the core override struct stops serializing as an object.
///
/// # Errors
/// Returns the core diagnostic for unknown keywords, invalid syntax or conflicting options.
pub fn convert(
    mut values: Map<String, Value>,
    mut base: ConvertOptions,
) -> Result<ConvertOptions, ConvertError> {
    let verbatim = take::<bool>(&mut values, "verbatim")?;
    let preset: Option<super::Preset> = take(&mut values, "preset")?;
    base = super::Preset::convert(preset, base);
    if let Some(cluster) = values.get("cluster") {
        base.cluster = serde_json::from_value(cluster.clone()).map_err(|e| error("cluster", e))?;
    }
    let mut overrides = Map::new();
    // GeneralizationOverrides already defines the optional override syntax.
    for key in serde_json::to_value(GeneralizationOverrides::default())
        .map_err(|e| error("generalization", e))?
        .as_object()
        .expect("overrides are an object")
        .keys()
    {
        if let Some(value) = values.remove(key).filter(|v| !v.is_null()) {
            overrides.insert(key.clone(), value);
        }
    }
    let overrides: GeneralizationOverrides =
        serde_path_to_error::deserialize(Value::Object(overrides))
            .map_err(|e| error("generalization", e))?;
    base = base.with_generalization_preset(&overrides, verbatim, preset)?;

    let collapse = take(&mut values, "collapse")?;
    let square = take(&mut values, "collapse_square")?;
    let no_collapse = take(&mut values, "no_collapse")?;
    if collapse || square || no_collapse {
        base.simplify.collapse = collapse_mode(collapse, square, no_collapse)?;
    }
    let ladder: Option<String> = take(&mut values, "magnitude_ladder")?;
    let step: Option<u8> = (values.remove("ladder_step"))
        .map(serde_json::from_value)
        .transpose()
        .map_err(|e| error("ladder_step", e))?;
    let entry: Option<String> = take(&mut values, "entry_zoom")?;
    if ladder.is_some() || step.is_some() || entry.is_some() {
        base.entry_zoom = entry_zoom(ladder.as_deref(), step, entry.as_deref())?;
    }
    let spec: Option<String> = take(&mut values, "class_rank")?;
    let column: Option<String> = take(&mut values, "class_rank_column")?;
    let ranks: Option<std::collections::BTreeMap<String, f64>> = take(&mut values, "class_ranks")?;
    let unknown: Option<f64> = take(&mut values, "class_rank_unknown")?;
    if spec.is_some() || column.is_some() || ranks.is_some() || unknown.is_some() {
        base.class_ranking = class_ranking(spec.as_deref(), column, ranks, unknown)?;
    }
    if values.contains_key("representation") {
        let spec: Option<String> = take(&mut values, "representation")?;
        base.representation = representation(spec.as_deref())?;
    }
    let gsds: Option<Vec<f64>> = take(&mut values, "gsds")?;
    let (min, max) = match base.levels {
        LevelPlan::ZoomRange { min_zoom, max_zoom } => (min_zoom, max_zoom),
        LevelPlan::Gsds(_) => (0, 6),
    };
    let min_zoom = values
        .remove("min_zoom")
        .map(serde_json::from_value)
        .transpose()
        .map_err(|e| error("min_zoom", e))?
        .unwrap_or(min);
    // `"auto"` builds the plan with the placeholder zoom and leaves the
    // estimate to the conversion, over its own source (#444, #788).
    //
    // LOCKSTEP: `max_zoom` lands in two fields that must agree, the plan's
    // `ZoomRange { max_zoom }` (`MaxZoom::plan_zoom`, a placeholder for
    // `auto`) and `ConvertOptions::auto_max_zoom`. The flag is `serde(skip)`,
    // so every serde round trip drops it and four sites set it by hand: here
    // and in `tiles` below (keywords), and `overview_options`/`tiles_options`
    // in `config/cli.rs` (flags). `max_zoom_auto_survives_the_keyword_round_trips`
    // pins the keyword side, and the CLI's
    // `max_zoom_sets_the_plan_and_the_auto_flag_without_reading` the flags.
    let max_zoom = values
        .remove("max_zoom")
        .map(max_zoom_value)
        .transpose()?
        .unwrap_or(crate::overview::auto_zoom::MaxZoom::Fixed(max));
    let auto_max_zoom = max_zoom.is_auto();
    let max_zoom = max_zoom.plan_zoom();
    if let Some(gsds) = gsds {
        base.levels = LevelPlan::Gsds(gsds);
    } else if matches!(base.levels, LevelPlan::ZoomRange { .. }) {
        base.levels = LevelPlan::ZoomRange { min_zoom, max_zoom };
    }
    // The core-default value in a Python signature is informational; omitted
    // arguments stay absent, preserving cluster and verbatim precedence.
    let mut options: ConvertOptions = deserialize(base, values).map_err(ConvertError::from)?;
    // Set after the merge: the flag is not a keyword of its own, so the
    // serde round trip in `deserialize` drops it.
    options.auto_max_zoom = auto_max_zoom;
    Ok(options)
}

/// Resolve automatic size caps against this command's core defaults.
///
/// # Errors
/// Returns the core diagnostic for unknown keywords, invalid syntax or conflicting options.
pub fn export(
    mut values: Map<String, Value>,
    base: ExportOptions,
) -> Result<ExportOptions, ConfigError> {
    let base = super::Preset::export(take(&mut values, "preset")?, base);
    // `None` is the command's own default (lines only, none under verbatim),
    // as `auto` is for a cap.
    if values
        .get("max_zoom_simplify_factor")
        .is_some_and(Value::is_null)
    {
        values.remove("max_zoom_simplify_factor");
    }
    for (key, default) in [
        ("tile_size_limit", base.tile_size_limit),
        ("max_compressed_tile_size", base.compressed_tile_size_limit),
    ] {
        if let Some(value) = values.remove(key) {
            let cap: SizeCap = serde_json::from_value(value).map_err(|e| error(key, e))?;
            values.insert(
                key.into(),
                serde_json::to_value(cap.or(default)).map_err(|e| error(key, e))?,
            );
        }
    }
    deserialize(base, values)
}

/// Flatten serde groups for public keyword defaults and generated signatures.
///
/// # Panics
/// Panics if a core option struct fails serialization as an object.
pub fn defaults<T: Serialize>(options: T) -> Map<String, Value> {
    fn flatten(value: Value, out: &mut Map<String, Value>) {
        for (key, value) in value.as_object().expect("options are objects") {
            if value.is_object() && key != "accumulate_attributes" && key != "class_ranking" {
                flatten(value.clone(), out);
            } else {
                out.insert(key.clone(), value.clone());
            }
        }
    }
    let mut out = Map::new();
    flatten(
        serde_json::to_value(options).expect("options serialize"),
        &mut out,
    );
    out
}

fn group(values: &mut Map<String, Value>, names: Map<String, Value>) -> Map<String, Value> {
    names
        .keys()
        .filter_map(|key| values.remove(key).map(|value| (key.clone(), value)))
        .collect()
}

/// The legacy positional spellings accepted by Python's convert function.
pub const CONVERT_POSITIONAL: &[&str] = &[
    "min_zoom",
    "max_zoom",
    "layer_name",
    "tile_size_limit",
    "simple_clip_fastpath",
    "feature_order",
    "spill_dir",
];

fn facade_defaults<T: Serialize>(options: T) -> Map<String, Value> {
    let mut own = serde_json::to_value(options)
        .expect("core options serialize")
        .as_object()
        .expect("core options are objects")
        .clone();
    for stage in ["convert", "export", "metadata"] {
        own.remove(stage);
    }
    defaults(own)
}

/// Public defaults, generated from the option structs and syntax adapters.
///
/// # Panics
/// Panics if a core option struct fails serialization as an object.
pub fn command_defaults(command: &str) -> Map<String, Value> {
    use crate::overview::tiles::sharded::DEFAULT_PIVOT;
    use crate::overview::tiles::TilesOptions;
    use crate::pyramid::PyramidOptions;
    let mut out = match command {
        "overview" => {
            let mut out = defaults(ConvertOptions::default());
            out.extend(defaults(ConvertSyntax::default()));
            out.extend(defaults(GeneralizationOverrides::default()));
            out.remove("class_ranking");
            out.remove("class_rank");
            out.remove("explicit_coalesce_lines");
            out.remove("collapse_mode");
            out.remove("shard");
            out.remove("zoom_ceiling");
            out.insert("gsds".into(), Value::Null);
            out.insert("class_rank_column".into(), Value::Null);
            out.insert("class_ranks".into(), Value::Null);
            out.insert("class_rank_unknown".into(), Value::Null);
            out
        }
        "export_pmtiles" => {
            let mut out = defaults(ExportOptions::default());
            out.insert("tile_size_limit".into(), "auto".into());
            out.insert("max_compressed_tile_size".into(), "auto".into());
            out.insert("preset".into(), Value::Null);
            out
        }
        "convert" => {
            let mut out = command_defaults("overview");
            let mut export = command_defaults("export_pmtiles");
            export.remove("min_zoom");
            export.remove("zoom_ceiling");
            // Property selection and spill are owned by the convert stage.
            for key in defaults(ConvertOptions::default()).keys() {
                export.remove(key);
            }
            out.extend(export);
            out.insert("max_zoom".into(), "auto".into());
            out.extend(facade_defaults(TilesOptions::default()));
            // #332: `--band`, as a list of specs.
            out.insert("bands".into(), Value::Null);
            // #548: how the build runs, not what it builds ([`sharded`]).
            out.insert("shards".into(), Value::Null);
            out.insert("pivot".into(), DEFAULT_PIVOT.into());
            out.insert("shard_dir".into(), Value::Null);
            out.insert("shard_prepare".into(), false.into());
            out
        }
        "pyramid" => {
            let mut out = command_defaults("export_pmtiles");
            for key in [
                "layer_name",
                "min_zoom",
                "tile_range",
                "zoom_ceiling",
                "spill_dir",
                "variable_depth",
                // #802: an `export-pmtiles` flag, which bands do not take.
                "no_simplification_of_shared_nodes",
                // #822: bands tile verbatim, so a preset has no convert half.
                "preset",
            ] {
                out.remove(key);
            }
            out.extend(facade_defaults(PyramidOptions::default()));
            out.insert("generalize".into(), false.into());
            out
        }
        "stats" => Map::from_iter([
            ("largest".into(), crate::stats::DEFAULT_LARGEST.into()),
            ("layers".into(), false.into()),
        ]),
        // `serve` (#825): loopback only unless the caller names a host.
        "serve" => Map::from_iter([
            ("host".into(), "127.0.0.1".into()),
            ("port".into(), 8080.into()),
            ("cors".into(), Value::Array(Vec::new())),
        ]),
        "shard_job" => Map::from_iter([
            ("workers".into(), Value::Null),
            ("memory_limit".into(), Value::Null),
        ]),
        "decode" => Map::from_iter([
            ("min_zoom".into(), Value::Null),
            ("max_zoom".into(), Value::Null),
            ("layer".into(), Value::Null),
        ]),
        _ => Map::new(),
    };
    // The tagged engine enum is internal; public level syntax is above.
    out.remove("ZoomRange");
    out
}

/// Parse a `max_zoom` keyword (#444): an int zoom, or `"auto"` in any case.
fn max_zoom_value(value: Value) -> Result<crate::overview::auto_zoom::MaxZoom, ConvertError> {
    use crate::overview::auto_zoom::MaxZoom;
    if let Some(s) = value.as_str() {
        return s
            .parse::<MaxZoom>()
            .and_then(|z| {
                if z.is_auto() {
                    Ok(z)
                } else {
                    Err("must be an int or auto[:cap]".into())
                }
            })
            .map_err(|e| error("max_zoom", e).into());
    }
    value
        .as_u64()
        .and_then(|n| u8::try_from(n).ok())
        .map(MaxZoom::Fixed)
        .ok_or_else(|| error("max_zoom", "must be an int between 0 and 255 or \"auto\"").into())
}

/// Take the keywords of a sharded `convert` (#548) out of its call. The flag
/// is `shard_prepare`.
///
/// # Errors
/// Returns the core diagnostic for a bad value, or another of the keywords
/// without `shards`.
pub fn sharded(
    values: &mut Map<String, Value>,
) -> Result<Option<(crate::overview::tiles::sharded::ShardedOptions, bool)>, ConfigError> {
    use crate::overview::tiles::sharded::{ShardedOptions, DEFAULT_PIVOT};
    let shards: Option<usize> = take(values, "shards")?;
    let pivot: Option<u8> = take(values, "pivot")?;
    let dir: Option<std::path::PathBuf> = take(values, "shard_dir")?;
    let prepare: bool = take(values, "shard_prepare")?;
    let Some(shards) = shards else {
        let alone = [
            ("pivot", pivot.is_some()),
            ("shard_dir", dir.is_some()),
            ("shard_prepare", prepare),
        ];
        return match alone.into_iter().find(|(_, given)| *given) {
            Some((key, _)) => Err(error(key, "needs shards")),
            None => Ok(None),
        };
    };
    let options = ShardedOptions {
        shards,
        pivot_zoom: pivot.unwrap_or(DEFAULT_PIVOT),
        dir,
    };
    Ok(Some((options, prepare)))
}

/// Build the complete tiles configuration from a flat keyword call.
///
/// # Errors
/// Returns the core diagnostic for unknown keywords, invalid syntax or conflicting options.
pub fn tiles(
    mut values: Map<String, Value>,
) -> Result<crate::overview::tiles::TilesOptions, crate::overview::tiles::TilesError> {
    use crate::overview::tiles::TilesOptions;
    let base = TilesOptions::default();
    let bands: Vec<String> = take::<Option<Vec<String>>>(&mut values, "bands")?.unwrap_or_default();
    let zoom_options: Vec<&'static str> = ["min_zoom", "max_zoom", "gsds", "representation"]
        .into_iter()
        .filter(|key| values.get(*key).is_some_and(|v| !v.is_null()))
        .collect();
    let verbatim = values
        .get("verbatim")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    // The preset feeds both halves; `convert` below takes the keyword.
    let preset: Option<super::Preset> = values
        .get("preset")
        .cloned()
        .map(serde_json::from_value)
        .transpose()
        .map_err(|e| error("preset", e))?
        .flatten();
    let unset = !values.contains_key("max_zoom");
    if unset {
        values.insert("max_zoom".into(), "auto".into());
    }
    let fixed = preset.is_some() || zoom_options.contains(&"representation");
    let convert = convert(
        group(&mut values, command_defaults("overview")),
        base.convert,
    )
    .map_err(crate::overview::tiles::TilesError::Convert)?;
    let export = export(
        group(
            &mut values,
            command_defaults("export_pmtiles")
                .into_iter()
                .filter(|(key, _)| {
                    ![
                        "layer_name",
                        "min_zoom",
                        "spill_dir",
                        "include_properties",
                        "exclude_properties",
                        "exclude_all_properties",
                        // One keyword for both halves, set from convert's.
                        "no_simplification_of_shared_nodes",
                    ]
                    .contains(&key.as_str())
                })
                .collect(),
        ),
        super::Preset::export(preset, TilesOptions::export_defaults(verbatim)),
    )?;
    // The auto flag is not a keyword, so the serde round trip below drops
    // it; carried across by hand (see LOCKSTEP in `convert`).
    let auto_max_zoom = convert.auto_max_zoom;
    values.insert(
        "convert".into(),
        serde_json::to_value(convert).map_err(|e| error("convert", e))?,
    );
    values.insert(
        "export".into(),
        serde_json::to_value(export).map_err(|e| error("export", e))?,
    );
    let mut options: TilesOptions =
        serde_json::from_value(Value::Object(values)).map_err(|e| error("convert", e))?;
    options.convert.auto_max_zoom = auto_max_zoom;
    options.convert.max_zoom_unset = unset;
    options.settle_max_zoom(fixed);
    options.export.shared_nodes = options.convert.simplify.shared_nodes;
    super::apply_bands(&mut options, &bands, &zoom_options)?;
    Ok(options)
}

/// Build the pyramid options, including verbatim band defaults and metadata.
///
/// # Errors
/// Returns the core diagnostic for unknown keywords, invalid syntax or conflicting options.
pub fn pyramid(
    mut values: Map<String, Value>,
) -> Result<crate::pyramid::PyramidOptions, ConfigError> {
    use crate::pyramid::PyramidOptions;
    let generalize: bool = take(&mut values, "generalize")?;
    let base = PyramidOptions::new(generalize);
    let metadata: crate::TilesetMetadata = deserialize(
        crate::TilesetMetadata::default(),
        group(&mut values, defaults(crate::TilesetMetadata::default())),
    )?;
    let export = export(
        group(&mut values, command_defaults("export_pmtiles")),
        base.export,
    )?;
    values.insert(
        "convert".into(),
        serde_json::to_value(base.convert).map_err(|e| error("convert", e))?,
    );
    values.insert(
        "export".into(),
        serde_json::to_value(export).map_err(|e| error("export", e))?,
    );
    values.insert(
        "metadata".into(),
        serde_json::to_value(metadata).map_err(|e| error("metadata", e))?,
    );
    serde_json::from_value(Value::Object(values)).map_err(|e| error("pyramid", e))
}

#[derive(Debug, Clone, serde::Serialize)]
#[cfg_attr(feature = "cli", derive(clap::Args))]
pub struct ConvertSyntax {
    /// Start from another tool's defaults instead of tylertoo's; options you
    /// pass still override them. `tippecanoe` sets its drop rate, gamma, tile
    /// target and simplification, and with `tiles` its tile buffer, size caps, size
    /// valve, one valve threshold per zoom and max-zoom simplification:
    /// <https://geoparquet-io.github.io/tylertoo/guides/tippecanoe/#the-tippecanoe-preset>.
    #[cfg_attr(
        feature = "cli",
        arg(long, value_name = "tippecanoe", hide_possible_values = true)
    )]
    pub preset: Option<super::Preset>,
    /// Disable thinning, simplification, and density reduction for
    /// pre-aggregated or pre-levelled input. Explicit tuning flags override
    /// these defaults.
    #[cfg_attr(feature = "cli", arg(long, help_heading = "Thinning & visibility"))]
    pub verbatim: bool,
    /// Rank `COL` values from highest to lowest, assigning entry zooms
    /// from `--min-zoom` in `--ladder-step` increments. Features appear at
    /// their entry zoom and finer zooms, exempt from thinning. Not with `--gsd`.
    #[cfg_attr(
        feature = "cli",
        arg(long, value_name = "COL", help_heading = "Ranking")
    )]
    pub magnitude_ladder: Option<String>,
    /// Zooms between consecutive `--magnitude-ladder` rungs.
    #[cfg_attr(feature = "cli", arg(
        long,
        value_name = "N",
        default_value_t = super::DEFAULT_LADDER_STEP,
        help_heading = "Ranking",
        requires = "magnitude_ladder"
    ))]
    pub ladder_step: u8,
    /// Assign entry zooms: `COLUMN:VALUE=ZOOM,VALUE=ZOOM,...`, for example
    /// `density:5000=4,1000=6`. Unlisted values use the normal visibility gate.
    /// Not with `--gsd`.
    // Exclusive with --magnitude-ladder: core's rule
    // (`config::entry_zoom`), not clap's, so Python refuses it alike (#779).
    #[cfg_attr(
        feature = "cli",
        arg(long, value_name = "SPEC", help_heading = "Ranking")
    )]
    pub entry_zoom: Option<String>,
    /// Rank categorical classes for cell winners: `COLUMN:VALUE=RANK,...`,
    /// where higher wins. Unlisted values rank below listed ones and above
    /// nulls.
    #[cfg_attr(
        feature = "cli",
        arg(long, value_name = "SPEC", help_heading = "Ranking")
    )]
    pub class_rank: Option<String>,
    /// Replace polygons too small for a level with a point instead of the
    /// default placeholder square. Fill styles ignore points; add a circle
    /// layer.
    // The collapse trio's exclusivity is core's (`config::collapse_mode`).
    #[cfg_attr(feature = "cli", arg(long, help_heading = "Generalization"))]
    pub collapse: bool,
    /// Replace polygons too small for a level, and those thinned out at
    /// coarse levels, with small placeholder squares marking their area.
    /// This is the default; output remains Polygon.
    #[cfg_attr(feature = "cli", arg(long, help_heading = "Generalization"))]
    pub collapse_square: bool,
    /// Drop polygons too small for a level instead of replacing them with
    /// placeholder squares: smaller files, but a polygon coverage shows holes
    /// at coarse zooms.
    #[cfg_attr(feature = "cli", arg(long, help_heading = "Generalization"))]
    pub no_collapse: bool,
    /// Polygon representation by zoom band: comma-separated
    /// `LO-HI:KIND`, where `KIND` is `geom`, `point`, or `square`.
    /// Ranges are inclusive. Band rules:
    /// <https://geoparquet-io.github.io/tylertoo/reference/tuning/#collapse-and-representation>.
    #[cfg_attr(
        feature = "cli",
        arg(long, value_name = "SPEC", help_heading = "Generalization")
    )]
    pub representation: Option<String>,
    /// Deprecated no-op: coalescing is now the default. Kept so existing
    /// invocations keep working.
    #[cfg_attr(
        feature = "cli",
        arg(
            id = "explicit_coalesce_lines",
            long = "coalesce-lines",
            hide = true,
            conflicts_with = "coalesce_lines"
        )
    )]
    pub explicit_coalesce_lines: bool,
}

impl Default for ConvertSyntax {
    fn default() -> Self {
        Self {
            preset: None,
            verbatim: false,
            magnitude_ladder: None,
            ladder_step: super::DEFAULT_LADDER_STEP,
            entry_zoom: None,
            class_rank: None,
            collapse: false,
            collapse_square: false,
            no_collapse: false,
            representation: None,
            explicit_coalesce_lines: false,
        }
    }
}

/// Numeric facts used by the generated Python docstrings.
pub fn doc_constant(name: &str) -> Option<String> {
    use crate::overview::{assign, auto_zoom, cluster, convert, export, simplify, tiles};
    Some(match name {
        "CLUSTER_POINT_THINNING_DEFAULT" => assign::CLUSTER_POINT_THINNING_DEFAULT.to_string(),
        "DEFAULT_SIMPLIFY_FACTOR" => simplify::DEFAULT_SIMPLIFY_FACTOR.to_string(),
        "DEFAULT_POLYGON_SIMPLIFY_FACTOR" => simplify::DEFAULT_POLYGON_SIMPLIFY_FACTOR.to_string(),
        "TILES_FIXED_MAX_ZOOM" => tiles::TILES_FIXED_MAX_ZOOM.to_string(),
        "AUTO_MAX_ZOOM_CEILING" => auto_zoom::AUTO_MAX_ZOOM_CEILING.to_string(),
        "MAX_CLUSTER_CATEGORIES" => cluster::MAX_CLUSTER_CATEGORIES.to_string(),
        "WORKER_THREADS_MAX" => convert::WORKER_THREADS_MAX.to_string(),
        "WORKER_THREADS_CEILING_MIN" => convert::WORKER_THREADS_CEILING_MIN.to_string(),
        "READ_WORKERS_MAX" => convert::READ_WORKERS_MAX.to_string(),
        "MAX_EXACT_DOUBLE_INTEGER" => crate::tile_format::MAX_EXACT_DOUBLE_INTEGER.to_string(),
        "U32_BITS" => u32::BITS.to_string(),
        "U64_BITS" => u64::BITS.to_string(),
        "MAX_TILE_BUFFER_PX" => export::MAX_TILE_BUFFER_PX.to_string(),
        "DEFAULT_TILE_SIZE_LIMIT" => convert::human_bytes(export::DEFAULT_TILE_SIZE_LIMIT as u64),
        "DEFAULT_COMPRESSED_TILE_SIZE_LIMIT" => {
            convert::human_bytes(export::DEFAULT_COMPRESSED_TILE_SIZE_LIMIT as u64)
        }
        "DEFAULT_LINE_MAX_ZOOM_SIMPLIFY_FACTOR" => {
            export::DEFAULT_LINE_MAX_ZOOM_SIMPLIFY_FACTOR.to_string()
        }
        _ => return None,
    })
}

#[cfg(test)]
mod auto_max_zoom_tests {
    use super::*;

    fn keywords(v: Value) -> Map<String, Value> {
        v.as_object().expect("an object").clone()
    }

    /// #444/#788: `max_zoom="auto"` reaches the options as the auto flag
    /// with the placeholder zoom, through both serde round trips; a number
    /// clears it.
    #[test]
    fn max_zoom_auto_survives_the_keyword_round_trips() {
        use crate::overview::auto_zoom::MaxZoom;
        let auto = convert(
            keywords(serde_json::json!({"max_zoom": "AUTO"})),
            ConvertOptions::default(),
        )
        .unwrap();
        assert!(auto.auto_max_zoom);
        assert!(matches!(
            auto.levels,
            LevelPlan::ZoomRange { max_zoom, .. } if max_zoom == MaxZoom::Auto.plan_zoom()
        ));
        let fixed = convert(
            keywords(serde_json::json!({"max_zoom": 9})),
            ConvertOptions::default(),
        )
        .unwrap();
        assert!(!fixed.auto_max_zoom);
        assert!(
            tiles(keywords(serde_json::json!({"max_zoom": "auto"})))
                .unwrap()
                .convert
                .auto_max_zoom
        );
        assert!(convert(
            keywords(serde_json::json!({"max_zoom": "nope"})),
            ConvertOptions::default()
        )
        .is_err());
    }

    /// #964: `tiles` without a `max_zoom` is `auto`, except where `auto` does
    /// not serve. An overview keeps z6: past the zoom that tells features
    /// apart, its levels would be copies of the whole input.
    #[test]
    fn no_max_zoom_is_auto_for_tiles_except_with_bands_or_a_preset() {
        for (keys, auto) in [
            (serde_json::json!({}), true),
            (serde_json::json!({"min_zoom": 15}), true),
            (serde_json::json!({"gsds": [1000.0, 500.0]}), false),
            (serde_json::json!({"representation": "0-13:point"}), false),
            (serde_json::json!({"entry_zoom": "v:0=4,1=12"}), false),
            (serde_json::json!({"magnitude_ladder": "v"}), false),
            (serde_json::json!({"tile_range": "1365..1366"}), false),
            (serde_json::json!({"preset": "tippecanoe"}), false),
            (serde_json::json!({"bands": ["0-9:geom"]}), false),
        ] {
            let tiles = tiles(keywords(keys.clone())).unwrap().convert;
            assert_eq!(tiles.auto_max_zoom, auto, "{keys}");
            if let LevelPlan::ZoomRange { max_zoom, .. } = &tiles.levels {
                let want = if auto {
                    16
                } else if keys.get("bands").is_some() {
                    9
                } else {
                    14
                };
                assert_eq!(*max_zoom, want, "{keys}");
            }
        }
        let overview = convert(Map::new(), ConvertOptions::default()).unwrap();
        assert!(!overview.auto_max_zoom);
        assert_eq!(command_defaults("convert")["max_zoom"], "auto");
        assert_eq!(command_defaults("overview")["max_zoom"], 6);
    }

    #[test]
    fn capped_auto_keyword_validates() {
        let options = convert(
            keywords(serde_json::json!({"max_zoom": "auto:14"})),
            ConvertOptions::default(),
        )
        .unwrap();
        assert!(options.auto_max_zoom);
        assert!(matches!(
            options.levels,
            LevelPlan::ZoomRange { max_zoom: 14, .. }
        ));
        options.validate().unwrap();
        let invalid = convert(
            keywords(serde_json::json!({"max_zoom": "auto:31"})),
            ConvertOptions::default(),
        )
        .unwrap();
        assert!(invalid.validate().is_err());
        let inverted = convert(
            keywords(serde_json::json!({"min_zoom": 15, "max_zoom": "auto:14"})),
            ConvertOptions::default(),
        )
        .unwrap();
        assert!(inverted.validate().is_err());
    }
}
