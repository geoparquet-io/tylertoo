//! clap derives over core's actual option structs, plus syntax adapters.
use super::ConfigError;
use crate::overview::auto_zoom::MaxZoom;
use crate::overview::properties::PropertySelection as ExportPropertyArgs;
use crate::overview::tiles::{TilesError, TilesOptions};
use crate::TilesetMetadata as TilesetMetadataArgs;
use clap::{Args, FromArgMatches, Parser};
use std::path::PathBuf;
type ConvertTuningArgs = ConvertArgs;
use super::SizeCap;
use crate::overview::convert::{ConvertError, ConvertOptions, LevelPlan};
use crate::overview::export::ExportOptions;
use serde_json::{Map, Value};

/// Why a suffixed size did not parse: only the overflow branch should
/// mention the ceiling, so the caller's message is built per branch.
#[derive(Debug, PartialEq, Eq)]
pub enum SizeParseError {
    /// Not `<integer>[K|M|G]` at all.
    Malformed,
    /// Well-formed, but `n * multiplier` does not fit `usize` (#432).
    Overflow,
}

/// Parse `<integer>[K|KB|M|MB|G|GB]` (case-insensitive) to bytes.
///
/// The suffix multiplication is checked (#432), so `99999999999999999G` is
/// refused rather than wrapped to a small byte count.
///
/// # Errors
/// Returns a specific configuration error for invalid syntax or option values.
pub fn parse_suffixed_size(s: &str) -> Result<usize, SizeParseError> {
    let s = s.trim().to_uppercase();
    let (num_str, multiplier): (&str, usize) = if s.ends_with("G") || s.ends_with("GB") {
        (
            s.trim_end_matches("GB").trim_end_matches("G"),
            1024 * 1024 * 1024,
        )
    } else if s.ends_with("M") || s.ends_with("MB") {
        (s.trim_end_matches("MB").trim_end_matches("M"), 1024 * 1024)
    } else if s.ends_with("K") || s.ends_with("KB") {
        (s.trim_end_matches("KB").trim_end_matches("K"), 1024)
    } else {
        // Assume bytes if no suffix
        (s.as_str(), 1)
    };

    let n = num_str
        .trim()
        .parse::<usize>()
        .map_err(|_| SizeParseError::Malformed)?;
    n.checked_mul(multiplier).ok_or(SizeParseError::Overflow)
}

/// The ceiling clause appended to an overflow error, and nothing else: a
/// malformed value gets the format hint alone.
pub fn size_ceiling_hint(err: SizeParseError) -> String {
    match err {
        SizeParseError::Malformed => String::new(),
        SizeParseError::Overflow => format!(" (the value must fit in {} bytes)", usize::MAX),
    }
}

/// Parse a human-readable byte size (e.g., "500K", "1M", "2G") as usize.
///
/// A plain integer with no suffix is interpreted as raw bytes (e.g.
/// `--tile-size-limit 500000`).
///
/// # Errors
/// Returns a specific configuration error for invalid syntax or option values.
pub fn parse_size_bytes(s: &str) -> Result<usize, String> {
    parse_suffixed_size(s).map_err(|err| {
        format!(
            "Invalid size: '{s}'. Use a byte count or a suffixed size like '500K', '1M', '2G'{}",
            size_ceiling_hint(err)
        )
    })
}

/// Parse `--max-tile-size` / `--max-compressed-tile-size`: `auto` (the
/// command's core default) or a size, where 0 is no cap (#280, #761).
///
/// # Errors
/// Returns a specific configuration error for invalid syntax or option values.
pub fn parse_size_cap(s: &str) -> Result<SizeCap, String> {
    if s.trim().eq_ignore_ascii_case("auto") {
        return Ok(SizeCap::Auto);
    }
    parse_size_bytes(s).map(SizeCap::Bytes)
}

/// A flag whose value is one of `values`, parsed into core's type: clap
/// lists the values in `--help`, core's `FromStr` owns the meaning.
pub fn spelled<T>(
    values: &'static [&'static str],
) -> impl clap::builder::TypedValueParser<Value = T>
where
    T: std::str::FromStr + Clone + Send + Sync + 'static,
    T::Err: Into<Box<dyn std::error::Error + Send + Sync>>,
{
    clap::builder::TypedValueParser::try_map(
        clap::builder::PossibleValuesParser::new(values.iter().copied()),
        |s| s.parse::<T>(),
    )
}

/// Parse `--in-flight-batches`: `auto` (→ the core-sized sentinel 0) or an
/// explicit positive integer. See
/// [`crate::overview::convert::resolve_in_flight_batches`] for how the
/// sentinel is expanded at pass-2 setup.
///
/// # Errors
/// Returns a specific configuration error for invalid syntax or option values.
pub fn parse_in_flight_batches(s: &str) -> Result<usize, String> {
    positive_or_auto(
        s,
        crate::overview::convert::IN_FLIGHT_BATCHES_AUTO,
        "in-flight-batches",
    )
}

fn positive_or_auto(s: &str, automatic: usize, option: &str) -> Result<usize, String> {
    if s.eq_ignore_ascii_case("auto") {
        return Ok(automatic);
    }
    match s.parse::<usize>() {
        Ok(0) => Err(format!("{option} must be `auto` or >= 1")),
        Ok(n) => Ok(n),
        Err(_) => Err(format!("expected `auto` or a positive integer, got `{s}`")),
    }
}

/// Parse the worker spelling; core validates its range and expands `auto`.
///
/// # Errors
/// Returns a specific configuration error for invalid syntax or option values.
pub fn parse_read_workers(s: &str) -> Result<usize, String> {
    if s.eq_ignore_ascii_case("auto") {
        Ok(crate::overview::convert::READ_WORKERS_AUTO)
    } else {
        s.parse()
            .map_err(|_| format!("expected `auto` or an integer, got `{s}`"))
    }
}

/// Parse `--partition-wave`: `auto` or an explicit positive partition count.
///
/// # Errors
/// Returns a specific configuration error for invalid syntax or option values.
pub fn parse_partition_wave(s: &str) -> Result<usize, String> {
    positive_or_auto(
        s,
        crate::overview::export::PARTITION_WAVE_AUTO,
        "partition-wave",
    )
}

///
/// # Errors
/// Returns a specific configuration error for invalid syntax or option values.
pub fn parse_size_auto(s: &str) -> Result<usize, String> {
    if s.trim().eq_ignore_ascii_case("auto") {
        Ok(usize::MAX)
    } else {
        parse_size_bytes(s)
    }
}
pub use super::keywords::ConvertSyntax;

fn scoped_args(
    mut command: clap::Command,
    definition: &clap::Command,
    full: bool,
    scope: &'static str,
) -> clap::Command {
    let mut built = definition.clone();
    built.build();
    let excluded: Vec<_> = built
        .get_groups()
        .find(|group| group.get_id().as_str() == scope)
        .map(|group| group.get_args().cloned().collect())
        .unwrap_or_default();
    for arg in definition
        .get_arguments()
        .filter(|arg| full || !excluded.contains(arg.get_id()))
    {
        command = command.arg(arg.clone().required(false));
    }
    command.group(clap::ArgGroup::new(scope).multiple(true))
}

fn scoped_matches(
    definition: clap::Command,
    matches: &clap::ArgMatches,
    scope: Option<&str>,
) -> Result<clap::ArgMatches, clap::Error> {
    let mut built = definition.clone();
    built.build();
    let excluded: Vec<_> = built
        .get_groups()
        .filter(|group| Some(group.get_id().as_str()) == scope)
        .flat_map(clap::ArgGroup::get_args)
        .collect();
    let mut argv = vec![std::ffi::OsString::from("options")];
    for arg in definition.get_arguments() {
        if excluded.contains(&arg.get_id()) {
            continue;
        }
        let id = arg.get_id().as_str();
        if !matches.try_contains_id(id).unwrap_or(false)
            || matches.value_source(id) != Some(clap::parser::ValueSource::CommandLine)
        {
            continue;
        }
        let Some(long) = arg.get_long() else {
            continue;
        };
        if arg.get_action().takes_values() {
            if let Some(values) = matches.get_raw(id) {
                for value in values {
                    let mut flag = std::ffi::OsString::from(format!("--{long}="));
                    flag.push(value);
                    argv.push(flag);
                }
            }
        } else {
            argv.push(format!("--{long}").into());
        }
    }
    definition
        .mut_args(|arg| {
            let action = arg.get_action().clone();
            let arg = arg.required(false).default_value(None::<&str>);
            match action {
                clap::ArgAction::SetTrue => arg
                    .action(clap::ArgAction::Set)
                    .num_args(0..=1)
                    .default_missing_value("true"),
                clap::ArgAction::SetFalse => arg
                    .action(clap::ArgAction::Set)
                    .num_args(0..=1)
                    .default_missing_value("false"),
                _ => arg,
            }
        })
        .try_get_matches_from(argv)
}

/// The core convert options and their syntax. Only explicitly supplied flags
/// override the command's core defaults (including verbatim and clustering).
#[derive(Debug, Clone)]
pub struct ConvertArgs<const FULL: bool = false> {
    pub options: ConvertOptions,
    pub syntax: ConvertSyntax,
    matches: clap::ArgMatches,
}

impl<const FULL: bool> std::ops::Deref for ConvertArgs<FULL> {
    type Target = ConvertOptions;
    fn deref(&self) -> &ConvertOptions {
        &self.options
    }
}

impl<const FULL: bool> Args for ConvertArgs<FULL> {
    fn augment_args(command: clap::Command) -> clap::Command {
        scoped_args(command, &ConvertSyntax::augment_args(ConvertOptions::augment_args(clap::Command::new("options").disable_help_flag(true))), FULL, "overview_only").mut_arg("include_properties", |arg| arg.help("Keep only these property columns (repeatable) and skip decoding the rest. Columns that other flags read must stay in the list").long_help(None).help_heading("Properties").value_name("COL")).mut_arg("exclude_properties", |arg| arg.help("Drop these property columns (repeatable). `--include-property` overrides it").long_help(None).help_heading("Properties").value_name("COL")).mut_arg("exclude_all_properties", |arg| arg.help("Drop every property column, writing geometry only. `--include-property` overrides it").long_help(None).help_heading("Properties"))
    }
    fn augment_args_for_update(command: clap::Command) -> clap::Command {
        Self::augment_args(command)
    }
}

impl<const FULL: bool> FromArgMatches for ConvertArgs<FULL> {
    fn from_arg_matches(matches: &clap::ArgMatches) -> Result<Self, clap::Error> {
        let complete = scoped_matches(
            ConvertSyntax::augment_args(ConvertOptions::augment_args(
                clap::Command::new("options").disable_help_flag(true),
            )),
            matches,
            (!FULL).then_some("overview_only"),
        )?;
        let matches = &complete;
        let mut syntax = ConvertSyntax::default();
        syntax.update_from_arg_matches(matches)?;
        // Explicit flags overlay the preset's defaults (#822).
        let mut options = super::Preset::convert(syntax.preset, ConvertOptions::default());
        options.update_from_arg_matches(matches)?;
        options.check_finite_numbers().map_err(|error| {
            clap::Error::raw(clap::error::ErrorKind::ValueValidation, error.to_string())
        })?;
        Ok(Self {
            options,
            syntax,
            matches: complete,
        })
    }
    fn update_from_arg_matches(&mut self, matches: &clap::ArgMatches) -> Result<(), clap::Error> {
        *self = Self::from_arg_matches(matches)?;
        Ok(())
    }
}

impl<const FULL: bool> ConvertArgs<FULL> {
    /// Build core options from the explicitly supplied flags.
    ///
    ///
    /// # Errors
    /// Returns the core diagnostic for invalid syntax or conflicting options.
    ///
    /// # Panics
    /// Panics only if clap supplied values incompatible with the core override types.
    pub fn build_convert_options(
        &self,
        levels: LevelPlan,
        bbox: Option<[f64; 4]>,
    ) -> Result<ConvertOptions, ConvertError> {
        let mut options = self.options.clone();
        options.levels = levels;
        options.bbox = bbox;
        let mut explicit = Map::new();
        for id in self.matches.ids() {
            if let Ok(Some(value)) = self.matches.try_get_one::<f64>(id.as_str()) {
                explicit.insert(id.to_string(), (*value).into());
            } else if let Ok(Some(value)) = self.matches.try_get_one::<bool>(id.as_str()) {
                explicit.insert(id.to_string(), (*value).into());
            }
        }
        if self.syntax.explicit_coalesce_lines {
            explicit.insert("coalesce_lines".into(), true.into());
        }
        let overrides = serde_json::from_value(Value::Object(explicit))
            .expect("clap parsed typed generalization values");
        if self.syntax.collapse || self.syntax.collapse_square || self.syntax.no_collapse {
            options.simplify.collapse = super::collapse_mode(
                self.syntax.collapse,
                self.syntax.collapse_square,
                self.syntax.no_collapse,
            )?;
        }
        if self.syntax.magnitude_ladder.is_some() || self.syntax.entry_zoom.is_some() {
            options.entry_zoom = super::entry_zoom(
                self.syntax.magnitude_ladder.as_deref(),
                (self.syntax.magnitude_ladder.is_some()).then_some(self.syntax.ladder_step),
                self.syntax.entry_zoom.as_deref(),
            )?;
        }
        if let Some(spec) = self.syntax.class_rank.as_deref() {
            options.class_ranking = super::class_ranking(Some(spec), None, None, None)?;
        }
        if self.syntax.representation.is_some() {
            options.representation = super::representation(self.syntax.representation.as_deref())?;
        }
        options.with_generalization_preset(&overrides, self.syntax.verbatim, self.syntax.preset)
    }
}

/// Deserialize the supplied scope over the option type's core defaults.
fn parse_scoped_options<T: Args + Default>(
    matches: &clap::ArgMatches,
    excluded: Option<&str>,
) -> Result<(T, clap::ArgMatches), clap::Error> {
    let complete = scoped_matches(
        T::augment_args(clap::Command::new("options").disable_help_flag(true)),
        matches,
        excluded,
    )?;
    let mut options = T::default();
    options.update_from_arg_matches(&complete)?;
    Ok((options, complete))
}

/// Export flags parse directly into `ExportOptions`. The supplied-field set is
/// syntax provenance, so `auto` can use each command's own defaults.
#[derive(Debug, Clone)]
pub struct ExportArgs<const FULL: bool = false> {
    options: ExportOptions,
    matches: clap::ArgMatches,
    /// Removed: accepted only so the error can name it.
    coverage_fill: bool,
}
impl<const FULL: bool> std::ops::Deref for ExportArgs<FULL> {
    type Target = ExportOptions;
    fn deref(&self) -> &ExportOptions {
        &self.options
    }
}
impl<const FULL: bool> Args for ExportArgs<FULL> {
    fn augment_args(command: clap::Command) -> clap::Command {
        scoped_args(
            command,
            &ExportOptions::augment_args(clap::Command::new("options").disable_help_flag(true)),
            FULL,
            "export_only",
        )
        .arg(
            clap::Arg::new("coverage_fill")
                .long("coverage-fill")
                .action(clap::ArgAction::SetTrue)
                .hide(true),
        )
    }
    fn augment_args_for_update(command: clap::Command) -> clap::Command {
        Self::augment_args(command)
    }
}
impl<const FULL: bool> FromArgMatches for ExportArgs<FULL> {
    fn from_arg_matches(matches: &clap::ArgMatches) -> Result<Self, clap::Error> {
        let coverage_fill = matches.get_flag("coverage_fill");
        let (options, matches) = parse_scoped_options(matches, (!FULL).then_some("export_only"))?;
        Ok(Self {
            options,
            matches,
            coverage_fill,
        })
    }
    fn update_from_arg_matches(&mut self, matches: &clap::ArgMatches) -> Result<(), clap::Error> {
        *self = Self::from_arg_matches(matches)?;
        Ok(())
    }
}
impl<const FULL: bool> ExportArgs<FULL> {
    /// Apply explicit export flags over command defaults.
    ///
    /// # Errors
    /// Returns the core diagnostic for a removed flag.
    ///
    /// # Panics
    /// Panics only if clap supplied a value incompatible with its typed parser.
    pub fn apply(&self, mut base: ExportOptions) -> Result<ExportOptions, ConfigError> {
        if self.coverage_fill {
            return Err(ConfigError::OptionRemoved {
                option: "--coverage-fill",
                reason: super::NO_COVERAGE_FILL,
            });
        }
        let caps = (base.tile_size_limit, base.compressed_tile_size_limit);
        base.update_from_arg_matches(&self.matches)
            .expect("clap parsed typed export values");
        let cap = |key| {
            self.matches
                .get_raw(key)
                .and_then(|mut values| values.next())
                .map(|value| {
                    parse_size_cap(&value.to_string_lossy()).expect("clap parsed a size cap")
                })
                .unwrap_or_default()
        };
        base.tile_size_limit = cap("tile_size_limit").or(caps.0);
        base.compressed_tile_size_limit = cap("max_compressed_tile_size").or(caps.1);
        Ok(base)
    }
}
/// Clap fields from a facade's actual option struct, over its core defaults.
#[derive(Debug, Clone)]
pub struct FacadeArgs<T> {
    pub options: T,
}
impl<T> std::ops::Deref for FacadeArgs<T> {
    type Target = T;
    fn deref(&self) -> &T {
        &self.options
    }
}
impl<T: Args + Default> Args for FacadeArgs<T> {
    fn augment_args(command: clap::Command) -> clap::Command {
        T::augment_args(command)
    }
    fn augment_args_for_update(command: clap::Command) -> clap::Command {
        T::augment_args_for_update(command)
    }
}
impl<T: Args + Default> FromArgMatches for FacadeArgs<T> {
    fn from_arg_matches(matches: &clap::ArgMatches) -> Result<Self, clap::Error> {
        let (options, _) = parse_scoped_options(matches, None)?;
        Ok(Self { options })
    }
    fn update_from_arg_matches(&mut self, matches: &clap::ArgMatches) -> Result<(), clap::Error> {
        *self = Self::from_arg_matches(matches)?;
        Ok(())
    }
}

#[derive(Parser, Debug)]
// #803: a pyramid refuses variable depth (bands), so it does not offer it.
#[command(mut_arg("variable_depth", |arg| arg.hide(true)))]
pub struct PyramidArgs {
    /// Output PMTiles archive.
    pub output: PathBuf,

    /// One zoom band as `LO-HI:[SYSTEM:]INPUT[:LAYER]` or
    /// `LO-HI=[SYSTEM=]INPUT[=LAYER]` (repeatable; layer defaults to file stem).
    /// Omit SYSTEM to tile GeoParquet or reuse PMTiles; grid/h3/s2/a5 aggregate
    /// GeoParquet centroids into cells. Use `SYSTEM@RES` (for example,
    /// `0-5:h3@4:cells.parquet`) to draw resolution `RES` at every zoom,
    /// including for raw features; with `--cell-column`, `RES` cannot be finer
    /// than the input cells:
    /// <https://geoparquet-io.github.io/tylertoo/reference/tuning/#several-layers>.
    #[arg(
        long = "band",
        required = true,
        value_name = "LO-HI:[SYSTEM:]INPUT[:LAYER]"
    )]
    pub bands: Vec<String>,

    /// Publication metadata for the output. An unset field is inherited from
    /// the band archives.
    #[command(flatten)]
    pub publication: TilesetMetadataArgs,

    /// Generalize each GeoParquet band instead of tiling it verbatim. Use
    /// for raw features spanning several zooms.
    #[arg(long)]
    pub generalize: bool,

    #[command(flatten)]
    pub export: ExportArgs,

    /// Memory profile, as for tiles, for every GeoParquet band's convert
    /// and export; changes only speed and memory use, except for large line
    /// inputs with default coalescing limits
    #[arg(
        long,
        default_value = ExportOptions::default().profile.as_str(),
        value_parser = spelled::<crate::overview::level::MemoryProfile>(&["auto", "speed", "bounded"]),
        help_heading = "Memory & performance"
    )]
    pub profile: crate::overview::level::MemoryProfile,

    /// Worker threads, as for tiles.
    #[arg(long, value_name = "N", help_heading = "Memory & performance")]
    pub workers: Option<usize>,

    /// Memory the run may use, such as `24G`, as for tiles.
    #[arg(
        long,
        value_name = "SIZE",
        value_parser = parse_size_bytes,
        help_heading = "Memory & performance"
    )]
    pub memory_limit: Option<usize>,

    #[command(flatten)]
    pub properties: ExportPropertyArgs,

    /// Write the JSON pyramid report, with per-band tile counts, to this
    /// path.
    #[arg(long, value_name = "PATH")]
    pub report: Option<PathBuf>,

    /// Overwrite the output if it exists, but never a file the run reads.
    #[arg(short, long)]
    pub force: bool,
    #[command(flatten)]
    pub facade: FacadeArgs<crate::pyramid::PyramidOptions>,
}

#[derive(Parser, Debug)]
pub struct ExportPmtilesArgs {
    /// Input overview GeoParquet file from `tylertoo overview`.
    #[arg(value_name = "INPUT")]
    pub input: PathBuf,

    /// Output PMTiles archive.
    #[arg(value_name = "OUTPUT")]
    pub output: PathBuf,

    #[command(flatten)]
    pub publication: TilesetMetadataArgs,

    #[command(flatten)]
    pub properties: ExportPropertyArgs,

    #[command(flatten)]
    pub export: ExportArgs<true>,

    /// Start from another tool's export defaults instead of tylertoo's;
    /// options you pass still override them. `tippecanoe` sets its tile
    /// buffer, size caps, size valve, one valve threshold per zoom
    /// (`--valve-scope zoom`) and max-zoom simplification:
    /// <https://geoparquet-io.github.io/tylertoo/guides/tippecanoe/#the-tippecanoe-preset>.
    #[arg(long, value_name = "tippecanoe", hide_possible_values = true)]
    pub preset: Option<super::Preset>,

    /// Write the JSON export report, with per-zoom tile and feature counts,
    /// to this path.
    #[arg(long, value_name = "PATH")]
    pub report: Option<PathBuf>,

    /// Overwrite the output if it exists, but never a file the run reads.
    #[arg(short, long)]
    pub force: bool,

    /// Not supported here (single-file subcommand); accepted so the error
    /// can point at `overview`/`tiles` instead of clap's generic message.
    #[arg(long, value_name = "PATH", hide = true)]
    pub files_from: Option<PathBuf>,
}

#[derive(Parser, Debug)]
pub struct OverviewArgs {
    /// Input GeoParquet. Pass a file, directory, glob, URL, or `s3://` or
    /// `gs://` prefix, or omit it with `--files-from`.
    ///
    /// Quote a presigned or SAS URL; logs and saved plans redact its query.
    /// The run refuses URLs with a user name or password.
    /// Directory and prefix walks skip names starting with `.` or `_`;
    /// `key=value` partition keys do not become columns.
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
    #[arg(value_name = "INPUT", required_unless_present = "files_from")]
    pub input: Option<PathBuf>,

    /// Output overview GeoParquet file.
    #[arg(value_name = "OUTPUT", required_unless_present = "files_from")]
    pub output: Option<PathBuf>,

    /// Read `.parquet` files from this manifest instead of `INPUT`: one
    /// path or URL per line, in dataset row order. Ignores blank lines and
    /// lines starting with `#`.
    #[arg(long, value_name = "PATH")]
    pub files_from: Option<PathBuf>,

    /// Removed with the level-banded file (#840); accepted so the error can
    /// say so instead of clap's generic message.
    #[arg(long, num_args = 0..=1, default_missing_value = "", hide = true)]
    pub mode: Option<String>,

    /// Removed, as `mode`.
    #[arg(long, hide = true)]
    pub cogp_compat: bool,

    /// Minimum (coarsest) Web Mercator zoom.
    #[arg(long, default_value_t = default_zooms(&ConvertOptions::default()).0)]
    pub min_zoom: u8,

    /// Maximum (finest) Web Mercator zoom, or `auto` to choose it from a
    /// sample of the input. `auto` goes to z10 or deeper, up to z16, so that
    /// coordinates and shapes are drawn accurately. Deeper zooms can multiply
    /// the archive size; `auto:14` caps the choice at z14.
    /// Ignored with `--gsd`.
    #[arg(long, default_value_t = MaxZoom::Fixed(default_zooms(&ConvertOptions::default()).1))]
    pub max_zoom: MaxZoom,

    /// Comma-separated ground sample distances (GSDs) in meters, each
    /// smaller than the last. Overrides `--min-zoom` and `--max-zoom`.
    #[arg(long, value_name = "GSDS")]
    pub gsd: Option<String>,

    /// Write the JSON conversion report to this path.
    #[arg(long, value_name = "PATH")]
    pub report: Option<PathBuf>,

    /// Overwrite the output if it exists, but never a file the run reads.
    #[arg(short, long)]
    pub force: bool,

    #[command(flatten)]
    pub tuning: ConvertArgs<true>,
}

#[derive(Parser, Debug)]
pub struct TilesArgs {
    /// Input GeoParquet. Pass a file, directory, glob, URL, or `s3://` or
    /// `gs://` prefix, or omit it with `--files-from`.
    ///
    /// Quote a presigned or SAS URL; logs and saved plans redact its query.
    /// The run refuses URLs with a user name or password.
    /// Directory and prefix walks skip names starting with `.` or `_`;
    /// `key=value` partition keys do not become columns.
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
    #[arg(value_name = "INPUT", required_unless_present = "files_from")]
    pub input: Option<PathBuf>,

    /// Output PMTiles file. Omit it with `--plan-only`, which writes no
    /// archive.
    #[arg(
        value_name = "OUTPUT",
        required_unless_present_any = ["files_from", "plan_only"]
    )]
    pub output: Option<PathBuf>,

    /// Read `.parquet` files from this manifest instead of `INPUT`: one
    /// path or URL per line, in dataset row order. Ignores blank lines and
    /// lines starting with `#`.
    #[arg(long, value_name = "PATH")]
    pub files_from: Option<PathBuf>,

    /// Minimum (coarsest) Web Mercator zoom.
    #[arg(long, default_value_t = default_zooms(&TilesOptions::default().convert).0)]
    pub min_zoom: u8,

    /// `--max-zoom` (#444). Unset: `TilesOptions::settle_max_zoom` decides.
    #[arg(long, help = format!("Maximum (finest) Web Mercator zoom. Defaults to `auto`, which samples the input and chooses z10 to z16. Deeper zooms can multiply the archive size; `auto:14` caps the choice at z14. With `--entry-zoom`, `--magnitude-ladder`, `--representation`, `--tile-range`, `--preset tippecanoe`, `--shard` or `--shard-plan`, defaults to {fixed}. With no signal (one location or only empty geometry), warns and uses {fixed}. Ignored with `--gsd`", fixed = crate::overview::tiles::TILES_FIXED_MAX_ZOOM))]
    pub max_zoom: Option<MaxZoom>,

    /// Comma-separated ground sample distances (GSDs) in meters, each
    /// smaller than the last. Overrides `--min-zoom` and `--max-zoom`.
    #[arg(long, value_name = "GSDS")]
    pub gsd: Option<String>,

    /// Draw features or cells by zoom range. Repeat with LO-HI:KIND or
    /// Z:KIND (inclusive). Use geom, point or square for features; grid,
    /// h3, s2 or a5 for cells in the same layer. Requires contiguous
    /// feature bands. No overlaps. Excludes `--min-zoom`, `--max-zoom`,
    /// `--gsd` and `--representation`. See
    /// <https://geoparquet-io.github.io/tylertoo/reference/tuning/#several-layers>.
    // Exclusive with the zoom flags: clap's rule here, core's
    // (`ConfigError::BandWithZoomOption`) for Python's keywords.
    #[arg(
        long = "band",
        value_name = "LO-HI:KIND",
        conflicts_with_all = ["min_zoom", "max_zoom", "gsd", "representation"]
    )]
    pub band: Vec<String>,

    #[command(flatten)]
    pub publication: TilesetMetadataArgs,

    #[command(flatten)]
    pub export: ExportArgs,

    /// Write a JSON report with `convert` and `export` sections, matching
    /// the reports of `overview` and `export-pmtiles`.
    #[arg(long, value_name = "PATH")]
    pub report: Option<PathBuf>,

    /// Build one shard: `I/N` for data shard I of N, or
    /// `coarse` for the zooms below the pivot. Requires `--shard-plan`, and
    /// data shards also need `--plan`. Use `--shards` to run the whole build. See
    /// <https://geoparquet-io.github.io/tylertoo/tutorials/brazil/#2-split-the-build-across-workers>.
    #[arg(
        long,
        value_name = "I/N|coarse",
        requires = "shard_plan",
        help_heading = "Sharded builds"
    )]
    pub shard: Option<String>,

    /// The shard plan from `tylertoo shard-plan` that every job shares.
    /// Use `--shards` to prepare and run the whole build.
    /// Give every job the same inputs and settings. If a saved convert plan
    /// no longer matches the inputs or selection settings, rebuild it with
    /// `--plan-only` and `--save-plan` before restarting the data jobs.
    #[arg(long, value_name = "PATH", help_heading = "Sharded builds")]
    pub shard_plan: Option<PathBuf>,

    /// Emit only the tiles in this tile-id range, `LO..HI`: two tile ids at
    /// one zoom, plus their descendants. Prefer `--shard`, which also skips
    /// input the range cannot reach.
    // Exclusive with --shard: core's rule (`ConfigError::TileRangeWithShard`).
    #[arg(long, value_name = "LO..HI", help_heading = "Sharded builds")]
    pub tile_range: Option<String>,

    /// Write the convert plan (`--save-plan`) and stop, with no export and
    /// no OUTPUT. Requires `--save-plan`. Use it when only the data jobs need
    /// tiles. The plan still covers the whole input and its selection settings;
    /// it does not create the separate `--shard-plan`.
    // Needs --save-plan: core's rule (`ConfigError::PlanOnlyWithoutSavePlan`).
    #[arg(long, help_heading = "Sharded builds")]
    pub plan_only: bool,

    /// Build the same tiles as a coarse job, N data shards, then a merge.
    /// Use it to resume after failure: rerun the same command to keep finished
    /// jobs and run the rest. An ordinary run is faster on one machine.
    /// Up to four shards run as separate processes, dividing cores and memory.
    /// For a cluster, add `--shard-prepare`.
    /// List signed input URLs in a `--files-from` manifest.
    #[arg(
        long,
        value_name = "N",
        conflicts_with_all = ["shard", "shard_plan", "plan_only"],
        help_heading = "Sharded builds"
    )]
    pub shards: Option<usize>,

    /// First zoom of the data shards; the coarse job builds lower zooms and
    /// the convert plan. Must be above `--min-zoom` and at most the finest zoom.
    #[arg(
        long,
        value_name = "ZOOM",
        requires = "shards",
        default_value_t = crate::overview::tiles::sharded::DEFAULT_PIVOT,
        help_heading = "Sharded builds"
    )]
    pub pivot: u8,

    /// Keep build jobs in DIR to resume after failure (otherwise OUTPUT.build).
    /// Removed after writing the output. Refuses a directory for different
    /// input, options, or tylertoo version.
    #[arg(
        long,
        value_name = "DIR",
        requires = "shards",
        help_heading = "Sharded builds"
    )]
    pub shard_dir: Option<PathBuf>,

    /// Prepare a cluster build, print its Slurm commands, and stop.
    /// Put the build directory, input, and output on storage every job can reach.
    #[arg(
        long,
        requires = "shards",
        conflicts_with = "report",
        help_heading = "Sharded builds"
    )]
    pub shard_prepare: bool,

    /// Print per-level and per-zoom breakdowns.
    #[arg(short, long)]
    pub verbose: bool,

    /// Overwrite the output if it exists, but never a file the run reads.
    #[arg(short, long)]
    pub force: bool,

    #[command(flatten)]
    pub tuning: ConvertTuningArgs,
    #[command(flatten)]
    pub facade: FacadeArgs<TilesOptions>,
}

///
/// # Errors
/// Returns a specific configuration error for invalid syntax or option values.
pub fn parse_bbox(s: &str) -> Result<[f64; 4], ConfigError> {
    let parts: Vec<&str> = s.split(',').collect();
    if parts.len() != 4 {
        return Err(ConfigError::InvalidSpec {
            option: "--bbox",
            message: "--bbox must be xmin,ymin,xmax,ymax (4 comma-separated values)".into(),
        });
    }
    let vals: Vec<f64> = parts
        .iter()
        .map(|p| {
            p.trim()
                .parse::<f64>()
                .map_err(|e| ConfigError::InvalidSpec {
                    option: "--bbox",
                    message: format!("invalid number in --bbox: {e}"),
                })
        })
        .collect::<Result<Vec<_>, ConfigError>>()?;
    // xmin <= xmax and ymin <= ymax is core's rule (`ConvertOptions::validate`).
    Ok([vals[0], vals[1], vals[2], vals[3]])
}

///
/// # Errors
/// Returns a specific configuration error for invalid syntax or option values.
pub fn resolve_level_plan(
    gsd: Option<&str>,
    min_zoom: u8,
    max_zoom: u8,
) -> Result<crate::overview::convert::LevelPlan, ConfigError> {
    use crate::overview::convert::LevelPlan;

    match gsd {
        Some(gsd_str) => {
            let gsds = gsd_str
                .split(',')
                .map(|s| s.trim().parse::<f64>())
                .collect::<std::result::Result<Vec<f64>, _>>()
                .map_err(|e| ConfigError::InvalidSpec {
                    option: "--gsd",
                    message: format!("invalid --gsd list {gsd_str:?}: {e}"),
                })?;
            Ok(LevelPlan::Gsds(gsds))
        }
        None => Ok(LevelPlan::ZoomRange { min_zoom, max_zoom }),
    }
}

///
/// # Errors
/// Returns a specific configuration error for invalid syntax or option values.
pub fn level_plan(
    gsd: Option<&str>,
    min_zoom: u8,
    max_zoom: MaxZoom,
    bbox: Option<[f64; 4]>,
) -> Result<(crate::overview::convert::LevelPlan, Option<[f64; 4]>), ConfigError> {
    Ok((
        resolve_level_plan(gsd, min_zoom, max_zoom.plan_zoom())?,
        bbox,
    ))
}

pub fn default_zooms(options: &ConvertOptions) -> (u8, u8) {
    match options.levels {
        crate::overview::convert::LevelPlan::ZoomRange { min_zoom, max_zoom } => {
            (min_zoom, max_zoom)
        }
        crate::overview::convert::LevelPlan::Gsds(_) => {
            unreachable!("a core default is a zoom range")
        }
    }
}

/// The export defaults a `tiles` command line starts from, before its
/// explicit export flags: `--verbatim`'s, then `--preset`'s (#822).
pub fn tiles_export_defaults(args: &TilesArgs) -> ExportOptions {
    super::Preset::export(
        args.tuning.syntax.preset,
        TilesOptions::export_defaults(args.tuning.syntax.verbatim),
    )
}

///
/// # Errors
/// Returns a specific configuration error for invalid syntax or option values.
pub fn tiles_options(args: &TilesArgs) -> Result<TilesOptions, TilesError> {
    let max_zoom = args.max_zoom.unwrap_or(MaxZoom::Auto);
    let (levels, bbox) = level_plan(
        args.gsd.as_deref(),
        args.min_zoom,
        max_zoom,
        args.tuning.options.bbox,
    )?;
    let mut convert = args
        .tuning
        .build_convert_options(levels, bbox)
        .map_err(TilesError::Convert)?;
    // LOCKSTEP with the plan's placeholder zoom: see `keywords::convert`.
    convert.auto_max_zoom = max_zoom.is_auto();
    convert.max_zoom_unset = args.max_zoom.is_none();
    let export = args.export.apply(tiles_export_defaults(args))?;
    let mut options = TilesOptions {
        export: ExportOptions {
            metadata: args.publication.clone(),
            tile_range: parse_tile_range(args.tile_range.as_deref())?,
            shared_nodes: convert.simplify.shared_nodes,
            ..export
        },
        convert,
        ..args.facade.options.clone()
    };
    let syntax = &args.tuning.syntax;
    options.settle_max_zoom(
        syntax.preset.is_some()
            || syntax.representation.is_some()
            || args.shard.is_some()
            || args.shard_plan.is_some(),
    );
    super::apply_bands(&mut options, &args.band, &[])?;
    Ok(options)
}

///
/// # Errors
/// Returns a specific configuration error for invalid syntax or option values.
pub fn parse_tile_range(
    range: Option<&str>,
) -> Result<Option<crate::shard::TileRange>, ConfigError> {
    range
        .map(|s| {
            crate::shard::TileRange::parse(s).map_err(|e| ConfigError::InvalidSpec {
                option: "--tile-range",
                message: format!("--tile-range: {e}"),
            })
        })
        .transpose()
}

///
/// # Errors
/// Returns a specific configuration error for invalid syntax or option values.
pub fn overview_options(args: &OverviewArgs) -> Result<ConvertOptions, ConvertError> {
    for (option, given) in [
        ("--mode", args.mode.is_some()),
        ("--cogp-compat", args.cogp_compat),
    ] {
        if given {
            let reason = super::ONE_LAYOUT;
            return Err(ConfigError::OptionRemoved { option, reason }.into());
        }
    }
    let (levels, bbox) = level_plan(
        args.gsd.as_deref(),
        args.min_zoom,
        args.max_zoom,
        args.tuning.options.bbox,
    )?;
    let mut options = args.tuning.build_convert_options(levels, bbox)?;
    // LOCKSTEP with the plan's placeholder zoom: see `keywords::convert`.
    options.auto_max_zoom = args.max_zoom.is_auto();
    Ok(options)
}

///
/// # Errors
/// Returns a specific configuration error for invalid syntax or option values.
pub fn export_options(args: &ExportPmtilesArgs) -> Result<ExportOptions, ConfigError> {
    Ok(ExportOptions {
        properties: args.properties.clone(),
        metadata: args.publication.clone(),
        ..args
            .export
            .apply(super::Preset::export(args.preset, ExportOptions::default()))?
    })
}

/// # Errors
/// Returns a specific configuration error for invalid syntax or option values.
pub fn pyramid_options(args: &PyramidArgs) -> Result<crate::pyramid::PyramidOptions, ConfigError> {
    let base = crate::pyramid::PyramidOptions::new(args.generalize);
    Ok(crate::pyramid::PyramidOptions {
        export: ExportOptions {
            properties: args.properties.clone(),
            profile: args.profile,
            workers: args.workers,
            memory_limit: args.memory_limit,
            ..args.export.apply(base.export)?
        },
        // The final archive's overrides; the band exports write none, so
        // GeoParquet bands contribute no inherited value.
        metadata: args.publication.clone(),
        convert: base.convert,
        ..args.facade.options.clone()
    })
}

impl std::ops::Deref for TilesArgs {
    type Target = TilesOptions;
    fn deref(&self) -> &Self::Target {
        &self.facade
    }
}

impl std::ops::Deref for PyramidArgs {
    type Target = crate::pyramid::PyramidOptions;
    fn deref(&self) -> &Self::Target {
        &self.facade
    }
}
