//! CLI for tylertoo - Convert GeoParquet to PMTiles
//!
//! This is a thin wrapper around the tylertoo-core library. [`run`] is the
//! whole CLI: the `tylertoo` binary and the Python wheel's
//! `python -m tylertoo` (#819) both call it.

use anyhow::{Context, Result};
use clap::{CommandFactory, Parser, Subcommand};
use indicatif::{HumanBytes, HumanCount};
use std::path::{Path, PathBuf};
use std::sync::atomic::{self, Ordering};
use tylertoo_core::internal::error::{Classify, ErrorKind};
use tylertoo_core::internal::input::redact_query;
use tylertoo_core::internal::overview::auto_zoom::MaxZoom;
use tylertoo_core::internal::overview::config::cli::{
    export_options, overview_options, pyramid_options, tiles_export_defaults, tiles_options,
    ExportPmtilesArgs, OverviewArgs, PyramidArgs, TilesArgs,
};

use tylertoo_core::internal::overview::config::{self, OutputKind};
use tylertoo_core::internal::overview::tiles::{self, sharded, TilesOptions};
use tylertoo_core::MemoryProfile;
use tylertoo_core::TilesetMetadata as TilesetMetadataArgs;

mod allocator;
pub use allocator::{apply_memory_profile_allocator, AllocatorGuard};

/// `-q/--quiet` (#452), set once in [`run`] before dispatch.
#[expect(
    clippy::disallowed_types,
    reason = "#452: immutable CLI quiet setting shared by status output"
)]
static QUIET: atomic::AtomicBool = atomic::AtomicBool::new(false);

/// `println!` for the status and summary lines of a subcommand that writes
/// a file, which `--quiet` silences. What `stats` and `validate` print is
/// their result, so they keep `println!`.
macro_rules! say {
    ($($arg:tt)*) => {
        if !QUIET.load(Ordering::Relaxed) {
            println!($($arg)*);
        }
    };
}

/// Exit-status contract (#452), shown under `tylertoo --help` and in the
/// generated CLI reference. Exit 1 is [`run`] printing an `Err` (as anyhow
/// prints it); exit 2 is clap's for a parse error, which core's option refusals
/// (`exit_status`) and `--quiet` with `tiles --verbose` reuse.
const EXIT_STATUS_HELP: &str = "\
Exit status:

- 0: success.
- 1: the run failed, with the error on stderr. `validate` also exits 1 when a check fails.
- 2: the command line was rejected: while it was parsed, or by an option or output-path rule checked before any input is read.
- 101: a panic, from an internal bug or an output pipe closed early.";

/// Convert GeoParquet to PMTiles vector tiles and multi-resolution
/// overviews.
///
/// `tylertoo INPUT OUTPUT` with no subcommand runs `tiles`.
#[derive(Parser, Debug)]
#[command(
    name = "tylertoo",
    about = "Convert GeoParquet to PMTiles vector tiles and multi-resolution overviews",
    version,
    after_help = EXIT_STATUS_HELP
)]
struct Cli {
    #[command(subcommand)]
    command: Command,

    // DIVERGENCE FROM TIPPECANOE: its `-q` also silences warnings ("Work
    // quietly instead of reporting progress or warning messages"). Ours
    // keeps them: several report data loss that a quiet run should still
    // show.
    /// Print only warnings and errors. The output of `stats` and `validate`
    /// still prints.
    #[arg(short, long, global = true)]
    quiet: bool,
}

#[derive(Subcommand, Debug)]
enum Command {
    /// Generate PMTiles vector tiles from GeoParquet (the default command).
    Tiles(Box<TilesArgs>),
    /// Build an overview GeoParquet file: each feature once, with its geometry at every zoom.
    Overview(Box<OverviewArgs>),
    /// Check a GeoParquet overview file against the overviews spec.
    Validate(ValidateArgs),
    /// Export a PMTiles archive from an overview GeoParquet file.
    ExportPmtiles(Box<ExportPmtilesArgs>),
    /// Decode a PMTiles vector-tile archive back to GeoParquet.
    Decode(DecodeArgs),
    /// Bake a PMTiles archive into a GeoParquet file, or strip it back out.
    ///
    /// The archive goes between the data and the footer, and the footer
    /// gains a `geo:pmtiles` entry that points at it. Parquet readers see
    /// the original GeoParquet; `serve`, `stats`, `decode` and `merge` read
    /// the tiles. `--strip` gives back the original file, byte for byte.
    Bake(BakeArgs),
    /// Report per-zoom tile sizes and optional per-layer stats for a PMTiles archive.
    Stats(StatsArgs),
    /// Build one archive from several inputs, each owning a zoom range.
    Pyramid(Box<PyramidArgs>),
    /// Combine PMTiles archives that hold disjoint tiles into one.
    Merge(MergeArgs),
    /// Cut a dataset's tile space into N disjoint shards for a sharded build.
    ///
    /// If row groups lack usable bounding-box statistics, or cover too much
    /// of the pivot zoom, their rows are spread evenly instead of balanced.
    /// Prepare tighter row groups with `gpio sort hilbert --add-bbox`.
    /// Empty ranges are legal and produce empty archives that `merge` skips.
    /// If many ranges are empty, reduce `--shards` or use a finer `--pivot`.
    /// Choose a pivot with a few populated tiles per shard, within the build's
    /// finest zoom. See
    /// <https://geoparquet-io.github.io/tylertoo/tutorials/brazil/#2-split-the-build-across-workers>.
    ShardPlan(ShardPlanArgs),
    /// Run one job prepared by `tiles --shards --shard-prepare`.
    /// Run `coarse` first, then data shards in any order, then `merge`.
    ShardJob(ShardJobArgs),
    /// Serve PMTiles archives over HTTP with a map viewer.
    #[command(long_about = format!(r#"Serve PMTiles archives over HTTP with a map viewer.

Run until Ctrl-C. The viewer at `/` handles MVT and MLT archives.
It loads MapLibre GL JS from unpkg.com and needs internet access.

`/index.json` lists archive names. Each `{{name}}` is the archive's file
stem. `/{{name}}.json` returns TileJSON; `/{{name}}/{{z}}/{{x}}/{{y}}` returns
tiles, with HTTP 204 for absent tiles. `/{{name}}/metadata.json` returns
archive metadata; `/{{name}}/stats.json` returns tile-size statistics.
`/{{name}}.pmtiles` serves the archive with HTTP Range support.
It honors `If-Match` and `If-Range` against its `ETag`.
If a Range read detects the file being rewritten in place during the
read, it returns HTTP 412 for requests with `If-Match` or `If-Range`,
or HTTP 503 otherwise. A whole-file download caught by a rewrite is
cut off before its `Content-Length`. Renaming another file over the
path does not affect a download in progress.

At most {responses} responses can be in flight at once. Further requests get
HTTP 503 with a `Retry-After` header.

`serve` returns HTTP 204 for missing tiles without scaling up a stored
ancestor, so variable-depth archives (`tiles --generate-variable-depth-tile-pyramid`)
show holes below stopped tiles; `serve` warns when it opens one.

An archive rewritten on disk is reopened on the next request for it;
if it does not reopen, requests for it return HTTP 503 until it does."#, responses = tylertoo_core::internal::serve::MAX_RESPONSES))]
    Serve(ServeArgs),
    /// Emit the full CLI reference as Markdown (docs generator, hidden).
    ///
    /// Compiled only under the `gen-docs` feature; used by CI to regenerate
    /// `docs/reference/cli.md` and diff-guard the committed copy. Not part
    /// of the production binary.
    #[cfg(feature = "gen-docs")]
    #[command(hide = true)]
    GenReferenceDocs {
        #[arg(value_enum)]
        mode: Option<ReferenceDocsMode>,
    },
}

#[cfg(feature = "gen-docs")]
#[derive(Debug, Clone, clap::ValueEnum)]
enum ReferenceDocsMode {
    Tippecanoe,
}

/// Print a composed archive's publication metadata (`merge`, `pyramid`).
///
/// The values written, since an inherited attribution is HTML the map will
/// render and should be visible without re-reading the archive. Marked `!`
/// like the bounds-less inputs: each field left out because the `inputs`
/// disagreed, and the inputs whose metadata did not decode, any of which
/// may have been meant to carry a credit.
fn print_publication(
    meta: &tylertoo_core::TilesetMetadata,
    conflicts: &[String],
    without_metadata: &[String],
    inputs: &str,
) {
    for (key, value) in [
        ("name", &meta.name),
        ("description", &meta.description),
        ("attribution", &meta.attribution),
    ] {
        if let Some(value) = value {
            say!("  {key}: {}", quoted_preview(value));
        }
    }
    for key in conflicts {
        say!("  ! the {inputs} carry different {key}s, so the output has none; set --{key} to give it one");
    }
    if !without_metadata.is_empty() {
        say!(
            "  ! {} of the {inputs} carried no readable metadata, so passed on no name, \
             description or attribution:",
            without_metadata.len()
        );
        for name in without_metadata {
            say!("      {name}");
        }
    }
}

/// `value` quoted and escaped for one output line, cut after 200 characters.
fn quoted_preview(value: &str) -> String {
    match value.char_indices().nth(200) {
        None => format!("{value:?}"),
        Some((cut, _)) => format!("{:?}… ({} bytes)", &value[..cut], value.len()),
    }
}

/// Arguments for `tylertoo merge`.
///
/// The merge copies tile bodies unchanged and refuses inputs whose tile
/// ids overlap. Empty archives are skipped. See
/// <https://geoparquet-io.github.io/tylertoo/tutorials/brazil/#2-split-the-build-across-workers>.
#[derive(Parser, Debug)]
pub struct MergeArgs {
    /// Output PMTiles archive.
    pub output: PathBuf,

    /// Two or more input PMTiles archives with disjoint tile ids and one tile
    /// type and compression. The output's bounds, zoom range, and
    /// `vector_layers` are the union of the inputs'.
    #[arg(required = true, value_name = "INPUT")]
    pub inputs: Vec<PathBuf>,

    /// Publication metadata for the output. An unset field is inherited from
    /// the inputs.
    #[command(flatten)]
    pub publication: TilesetMetadataArgs,

    /// Directory for the spool file that holds tile data until the archive
    /// is complete. Defaults to the system temp directory.
    #[arg(long, value_name = "DIR")]
    pub work_dir: Option<PathBuf>,

    /// Write the JSON merge report, with per-zoom tile counts, to this path.
    #[arg(long, value_name = "PATH")]
    pub report: Option<PathBuf>,

    /// Overwrite the output if it exists.
    #[arg(short, long)]
    pub force: bool,
}

/// Arguments for `tylertoo decode`.
///
/// The output schema and its limits are in the `after_help` text below.
#[derive(Parser, Debug)]
#[command(after_help = "\
Decoding reconstructs tile features. A round trip from `A.parquet` to
`B.pmtiles` to `C.parquet` changes the data:

- Tiling simplifies vertices at lower zooms. Decode the maximum zoom
  for the most detail.
- Features are clipped at buffered tile edges.
- Features repeat for each tile they touch and each zoom. Filter with
  `--zoom` or the `zoom` column.
- Properties dropped during tiling cannot be recovered.

Output columns, in order:

1. `zoom` (UInt8), `layer` (Utf8), and `mvt_id` (UInt64; null if the
   encoder set no id) identify each row's origin.
2. All properties found in any tile, alphabetically ordered and null
   where absent. Integers become Int64; floats become Float64. Mixed
   integers and floats become Float64; other mixed types become Utf8.
3. `geometry`: Well-Known Binary (WKB) in lon/lat (`EPSG:4326`), with a
   bbox covering.

A source property named `zoom`, `layer`, `mvt_id`, or `geometry` is an error.")]
struct DecodeArgs {
    /// Input PMTiles archive (vector tiles).
    #[arg(value_name = "INPUT")]
    input: PathBuf,

    /// Output GeoParquet file.
    #[arg(value_name = "OUTPUT")]
    output: PathBuf,

    /// Decode one zoom level, which suits most uses.
    #[arg(long, conflicts_with_all = ["min_zoom", "max_zoom"])]
    zoom: Option<u8>,

    /// Minimum zoom level to decode.
    #[arg(long)]
    min_zoom: Option<u8>,

    /// Maximum zoom level to decode.
    #[arg(long)]
    max_zoom: Option<u8>,

    /// Only decode features from this MVT layer.
    #[arg(long, value_name = "NAME")]
    layer: Option<String>,

    /// Write the JSON decode report to this path.
    #[arg(long, value_name = "PATH")]
    report: Option<PathBuf>,

    /// Overwrite the output if it exists.
    #[arg(short, long)]
    force: bool,

    /// Not supported here (single-file subcommand); accepted so the error
    /// can point at `overview`/`tiles` instead of clap's generic message.
    #[arg(long, value_name = "PATH", hide = true)]
    files_from: Option<PathBuf>,
}

/// Arguments for `tylertoo bake`.
#[derive(Parser, Debug)]
struct BakeArgs {
    /// GeoParquet file to bake the archive into, or with `--strip`, a
    /// baked file.
    #[arg(value_name = "GEOPARQUET")]
    input: PathBuf,

    /// PMTiles archive to bake. Omit it with `--strip`.
    #[arg(value_name = "ARCHIVE", required_unless_present = "strip")]
    archive: Option<PathBuf>,

    /// Output GeoParquet file.
    #[arg(short, long, value_name = "OUTPUT")]
    output: PathBuf,

    /// Remove the baked archive instead, giving back the original file.
    #[arg(long, conflicts_with = "archive")]
    strip: bool,

    /// Overwrite the output if it exists.
    #[arg(short, long)]
    force: bool,
}

/// Arguments for `tylertoo shard-plan`, step 0 of a sharded build.
///
/// Reads Parquet footers only, so planning a large input takes seconds.
#[derive(Parser, Debug)]
pub struct ShardPlanArgs {
    /// Input GeoParquet that every job in the fleet tiles, in any form
    /// `tiles` accepts. Omit it with `--files-from`.
    #[arg(value_name = "INPUT", required_unless_present = "files_from")]
    pub input: Option<PathBuf>,

    /// Plan for the inputs this manifest lists, one path or URL per line in
    /// dataset row order, instead of `INPUT`. Give every job in the fleet
    /// the same manifest.
    #[arg(long, value_name = "PATH")]
    pub files_from: Option<PathBuf>,

    /// Where to write the shard plan.
    #[arg(short, long, value_name = "PATH")]
    pub output: PathBuf,

    /// Number of data shards. Run one `tiles --shard i/N` job per
    /// shard plus one `--shard coarse` job, then merge the data archives and the coarse archive.
    #[arg(long, value_name = "N")]
    pub shards: usize,

    /// Pivot zoom: data shards cover this zoom through `tiles --max-zoom`; the
    /// coarse job covers lower zooms. Choose a zoom with a few populated
    /// tiles per shard.
    #[arg(long, value_name = "ZOOM", default_value_t = tiles::sharded::DEFAULT_PIVOT)]
    pub pivot: u8,

    /// Overwrite an existing plan at `--output`.
    #[arg(short, long)]
    pub force: bool,
}

/// Arguments for `tylertoo shard-job`.
#[derive(Parser, Debug)]
struct ShardJobArgs {
    /// Build directory on storage every job can reach.
    #[arg(value_name = "DIR")]
    dir: PathBuf,

    /// Job to run: `coarse`, a data shard's index from 0, or `merge`.
    /// `merge` removes DIR, so it runs once.
    #[arg(value_name = "JOB")]
    job: sharded::Job,

    /// Worker threads for this job, replacing the build setting.
    #[arg(long, value_name = "N")]
    workers: Option<usize>,

    /// Memory limit for this job, replacing the build setting.
    #[arg(long, value_name = "SIZE", value_parser = config::cli::parse_size_bytes)]
    memory_limit: Option<usize>,

    /// `tiles --shards` runs this job beside others.
    #[arg(long, hide = true)]
    supervised: bool,
}

/// Arguments for `tylertoo validate`.
#[derive(Parser, Debug)]
struct ValidateArgs {
    /// GeoParquet overview file to validate.
    #[arg(value_name = "FILE")]
    file: PathBuf,

    /// Not supported here (single-file subcommand); accepted so the error
    /// can point at `overview`/`tiles` instead of clap's generic message.
    #[arg(long, value_name = "PATH", hide = true)]
    files_from: Option<PathBuf>,
}

/// Arguments for `tylertoo stats`.
#[derive(Parser, Debug)]
struct StatsArgs {
    /// PMTiles archive to report on.
    #[arg(value_name = "ARCHIVE")]
    archive: PathBuf,

    /// Number of largest tiles to list, ranked by stored size.
    #[arg(long, value_name = "N", default_value_t = tylertoo_core::internal::stats::DEFAULT_LARGEST)]
    largest: usize,

    /// Add per-zoom, per-layer feature counts, uncompressed bytes, and geometry
    /// types. Decodes tile bodies; requires a vector (MVT) archive.
    #[arg(long)]
    layers: bool,

    /// Print the report as JSON instead of a human-readable table.
    #[arg(long)]
    json: bool,
}

/// Arguments for `tylertoo serve`.
#[derive(Parser, Debug)]
struct ServeArgs {
    /// PMTiles archives to serve, each named by its file stem.
    #[arg(value_name = "ARCHIVE", required = true)]
    archives: Vec<PathBuf>,

    /// Address to bind. The default allows local access only.
    /// Use `--host 0.0.0.0` or another address to expose it to the network.
    #[arg(long, value_name = "ADDR", default_value = "127.0.0.1")]
    host: String,

    /// Port to listen on. Use `--port 0` to pick a free port.
    #[arg(long, value_name = "N", default_value_t = 8080)]
    port: u16,

    /// Allow pages from ORIGIN to read responses. Repeat `--cors ORIGIN` for
    /// multiple origins. Each value is an exact origin such as
    /// `https://pmtiles.io`, or `*` for any origin.
    /// With no `--cors`, no Access-Control headers are sent, so pages on
    /// other origins cannot read the archives. The built-in viewer is
    /// same-origin and needs none.
    #[arg(long, value_name = "ORIGIN")]
    cors: Vec<String>,
}

/// Run the CLI on `argv` (program name first) and return its exit status,
/// one of those in [`EXIT_STATUS_HELP`].
///
/// It never exits the process and never unwinds, so the Python wheel can
/// call it (#819): clap's help and usage errors print and return their
/// status, and a panic, which the panic hook has already reported on
/// stderr, returns 101 as the binary's runtime would.
pub fn run<I>(argv: I) -> u8
where
    I: IntoIterator<Item = std::ffi::OsString>,
{
    let status =
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run_cli(argv))).unwrap_or(101);
    // Outside a Rust binary nothing flushes stdout at exit.
    let _ = std::io::Write::flush(&mut std::io::stdout());
    status
}

/// The command that runs this CLI again, where that is not the current
/// executable: under Python, it is the interpreter.
#[expect(
    clippy::disallowed_types,
    reason = "#548: a process is started one way, and it is no warning state"
)]
pub static PROGRAM: std::sync::OnceLock<Vec<std::ffi::OsString>> = std::sync::OnceLock::new();

/// The memory profile and limit of a command that takes them.
fn command_profile(command: &Command) -> Option<(MemoryProfile, Option<usize>)> {
    match command {
        Command::Tiles(args) => Some((args.tuning.profile, args.tuning.memory_limit)),
        Command::Overview(args) => Some((args.tuning.profile, args.tuning.memory_limit)),
        Command::ExportPmtiles(args) => Some((args.export.profile, args.export.memory_limit)),
        Command::Pyramid(args) => Some((args.profile, args.memory_limit)),
        _ => None,
    }
}

fn run_cli<I>(argv: I) -> u8
where
    I: IntoIterator<Item = std::ffi::OsString>,
{
    // Backward-compatible bare invocation: `tylertoo input.parquet out.pmtiles`
    // is rewritten to `tylertoo tiles input.parquet out.pmtiles` when the first
    // positional token is not a known subcommand (and not --help/--version).
    let cli = match Cli::try_parse_from(rewrite_bare_args(argv)) {
        Ok(cli) => cli,
        Err(e) => return clap_exit(&e),
    };

    // Set the allocator policy before starting workers or pipeline work. The
    // worker pool is built by the command's options validation (#876).
    let _allocator = command_profile(&cli.command)
        .map(|(profile, limit)| apply_memory_profile_allocator(profile, limit));

    // Checked here, not with clap's `conflicts_with`: `quiet` is a global
    // arg that only `tiles` has a `verbose` to conflict with, and clap's
    // debug asserts reject a conflict target missing from any subcommand.
    if let Command::Tiles(args) = &cli.command {
        if args.verbose && cli.quiet {
            // Built, so the usage line reads `tylertoo tiles ...`, not the root's.
            let mut command = Cli::command();
            command.build();
            if let Some(tiles) = command.find_subcommand_mut("tiles") {
                return clap_exit(&tiles.error(
                    clap::error::ErrorKind::ArgumentConflict,
                    "--quiet and --verbose cannot be used together",
                ));
            }
        }
    }

    // One logger for every subcommand: INFO by default, RUST_LOG overrides,
    // and `--quiet` caps whatever that gave at WARN. `try_init`: a process
    // that already has a logger (the Python bindings' pyo3-log, once a
    // binding function ran) keeps it.
    let _ = env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info"))
        .try_init();
    QUIET.store(cli.quiet, Ordering::Relaxed);
    if cli.quiet {
        log::set_max_level(log::max_level().min(log::LevelFilter::Warn));
    }

    let result = match cli.command {
        Command::Overview(args) => run_overview(*args),
        Command::Validate(args) => run_validate(args),
        Command::ExportPmtiles(args) => run_export_pmtiles(*args),
        Command::Decode(args) => run_decode(args),
        Command::Bake(args) => run_bake(&args),
        Command::Stats(args) => run_stats(args),
        Command::Pyramid(args) => run_pyramid(*args),
        Command::Merge(args) => run_merge(args),
        Command::ShardPlan(args) => run_shard_plan(args),
        Command::ShardJob(args) => run_shard_job(&args),
        Command::Serve(args) => run_serve(&args),
        Command::Tiles(args) => run_tiles(*args),
        #[cfg(feature = "gen-docs")]
        Command::GenReferenceDocs { mode } => {
            print!(
                "{}",
                match mode {
                    Some(ReferenceDocsMode::Tippecanoe) => tippecanoe_doc::render(),
                    None => gen_reference_markdown(),
                }
            );
            Ok(())
        }
    };
    match result {
        Ok(()) => 0,
        // #779: an option core refused before any work is a usage error,
        // like clap's: exit 2, the message alone (it names no failed step).
        Err(e) if exit_status(error_kind(&e)) == 2 => {
            eprintln!("Error: {e:#}");
            2
        }
        // What a `main` returning this `Err` prints: the chain, `Caused by:`.
        Err(e) => {
            use std::io::Write as _;
            let _ = writeln!(std::io::stderr(), "Error: {e:?}");
            1
        }
    }
}

/// Print a clap error (or `--help`/`--version`) as `Error::exit` does,
/// returning its status instead of exiting.
fn clap_exit(e: &clap::Error) -> u8 {
    let _ = e.print();
    u8::try_from(e.exit_code()).unwrap_or(2)
}

/// The kind core gives the first of its errors in `e`'s chain (#438), or
/// `None` when no link is one of core's (an untyped `anyhow!` message). Core's
/// wrapping errors classify as what they wrap, so the first one decides.
fn error_kind(e: &anyhow::Error) -> Option<ErrorKind> {
    e.chain().find_map(tylertoo_core::internal::error::kind_of)
}

/// The exit status for a failure of `kind`: 2 for an option refused before
/// any work, the code clap gives its own usage errors, so a script can tell
/// "fix the command" from "the run failed" (1).
fn exit_status(kind: Option<ErrorKind>) -> u8 {
    match kind {
        Some(ErrorKind::Usage) => 2,
        _ => 1,
    }
}

/// `what failed: e`, or `e` alone (keeping its type, for [`error_kind`])
/// when `e` is an option refused before any work.
fn step_failed<E>(what: &str, e: E) -> anyhow::Error
where
    E: Classify + std::error::Error + Send + Sync + 'static,
{
    if e.kind() == ErrorKind::Usage {
        anyhow::Error::new(e)
    } else {
        anyhow::anyhow!("{what} failed: {e}")
    }
}

#[cfg(feature = "gen-docs")]
mod reference_docs;

#[cfg(feature = "gen-docs")]
mod tippecanoe_doc;

/// Render the CLI reference from the clap help strings and option definitions.
#[cfg(feature = "gen-docs")]
fn gen_reference_markdown() -> String {
    let options = clap_markdown::MarkdownOptions::new()
        .title("CLI reference".to_string())
        .show_footer(false)
        .show_table_of_contents(false);
    let command = reference_docs::command_for_markdown(Cli::command());
    let body = reference_docs::format(clap_markdown::help_markdown_command_custom(
        &command, &options,
    ));
    format!(
        "<!-- GENERATED FILE — do not edit by hand.\n     \
         Regenerate: cargo run -p tylertoo --features gen-docs -- \
         gen-reference-docs > docs/reference/cli.md\n     \
         CI fails if this file drifts from the clap definitions. -->\n\n{body}"
    )
}

/// Insert an implicit `tiles` subcommand for the backward-compatible bare form.
///
/// If the first token after the global flags is already a subcommand (any
/// of clap's, or `help`) or the invocation is a help/version query, the
/// arguments are returned unchanged.
fn rewrite_bare_args<I>(args: I) -> Vec<std::ffi::OsString>
where
    I: IntoIterator<Item = std::ffi::OsString>,
{
    // The subcommands come from clap itself, so a new one cannot be missed.
    // `help` is clap's built-in. `gen-reference-docs` is reserved even when
    // the `gen-docs` feature compiles it out, so the bare-form rewrite never
    // prepends `tiles` to it: clap then rejects it as unknown (correct).
    let is_subcommand_name = |name: &str| {
        matches!(name, "help" | "gen-reference-docs")
            || Cli::command()
                .get_subcommands()
                .any(|c| c.get_name() == name)
    };
    let argv: Vec<std::ffi::OsString> = args.into_iter().collect();

    // Nothing to rewrite for a bare `tylertoo` (clap prints help/usage).
    if argv.len() <= 1 {
        return argv;
    }

    // A subcommand can only follow the global flags, none of which takes a
    // value. Looking past any other flag for "the first positional" would
    // take a flag's value for one: `tylertoo --name overview in out` named
    // the tileset `overview` and was routed to the `overview` subcommand.
    let first_after_globals = argv
        .iter()
        .skip(1)
        .find(|a| !matches!(a.to_string_lossy().as_ref(), "-q" | "--quiet"));
    let is_subcommand = first_after_globals
        .map(|a| is_subcommand_name(a.to_string_lossy().as_ref()))
        .unwrap_or(false);
    let is_help_or_version = argv.iter().skip(1).any(|a| {
        matches!(
            a.to_string_lossy().as_ref(),
            "-h" | "--help" | "-V" | "--version"
        )
    });

    if is_subcommand || is_help_or_version {
        return argv;
    }

    let mut rewritten = Vec::with_capacity(argv.len() + 1);
    rewritten.push(argv[0].clone());
    rewritten.push(std::ffi::OsString::from("tiles"));
    rewritten.extend(argv.into_iter().skip(1));
    rewritten
}

/// The resolved input shape of `tiles`/`overview`.
#[derive(Debug)]
enum InputSpec {
    /// Positional INPUT: file, directory, glob, or URL/prefix.
    Path(PathBuf),
    /// `--files-from` manifest of explicit files/URLs.
    Manifest(PathBuf),
}

impl InputSpec {
    /// The input as the user wrote it, for messages that name it in full
    /// (a re-runnable command line, not a summary line), minus a URL's
    /// query: it can be a presigned signature (#820).
    fn display(&self) -> String {
        match self {
            InputSpec::Path(p) => redact_query(&p.to_string_lossy()).into_owned(),
            InputSpec::Manifest(p) => format!("--files-from {}", p.display()),
        }
    }

    /// The input path, or the manifest's.
    fn path(&self) -> &Path {
        match self {
            InputSpec::Path(p) | InputSpec::Manifest(p) => p,
        }
    }

    /// Label for summary lines (input file name or manifest file name).
    fn label(&self) -> String {
        let shown = redact_query(&self.path().to_string_lossy()).into_owned();
        Path::new(&shown)
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into()
    }
}

/// Sort out positional INPUT/OUTPUT vs `--files-from`, shared by `tiles`
/// and `overview`. Without `--files-from`, clap enforces both positionals.
/// With it, exactly ONE positional is expected — the OUTPUT, which clap
/// slots into the INPUT position; a second positional means INPUT was also
/// given, which conflicts with the manifest.
fn resolve_io(
    input: Option<PathBuf>,
    output: Option<PathBuf>,
    files_from: Option<PathBuf>,
) -> Result<(InputSpec, PathBuf)> {
    match files_from {
        None => match (input, output) {
            (Some(i), Some(o)) => Ok((InputSpec::Path(i), o)),
            // Unreachable via clap (`required_unless_present`), kept for
            // direct callers/tests.
            _ => anyhow::bail!("INPUT and OUTPUT are required"),
        },
        Some(manifest) => match (input, output) {
            (Some(out), None) => Ok((InputSpec::Manifest(manifest), out)),
            (Some(input), Some(output)) => anyhow::bail!(
                "--files-from conflicts with the positional INPUT: got both the \
                 manifest and {:?}; pass only the OUTPUT ({:?})",
                redact_query(&input.to_string_lossy()),
                output
            ),
            (None, _) => {
                anyhow::bail!("missing OUTPUT (usage: --files-from <PATH> OUTPUT)")
            }
        },
    }
}

/// `shard-plan`'s input resolution: a positional INPUT or a `--files-from`
/// manifest, exactly the pair `tiles` accepts, minus the OUTPUT (which
/// `shard-plan` takes as `-o`).
fn resolve_io_for_planning(
    input: Option<PathBuf>,
    files_from: Option<PathBuf>,
) -> Result<InputSpec> {
    match (input, files_from) {
        (Some(i), None) => Ok(InputSpec::Path(i)),
        (None, Some(m)) => Ok(InputSpec::Manifest(m)),
        (Some(i), Some(m)) => anyhow::bail!(
            "--files-from conflicts with the positional INPUT: got both {} and the manifest \
             {}; pass one",
            redact_query(&i.to_string_lossy()),
            m.display()
        ),
        // Unreachable via clap (`required_unless_present`), kept for direct
        // callers/tests.
        (None, None) => anyhow::bail!("INPUT is required (or --files-from <PATH>)"),
    }
}

/// Convert via the core pipeline, dispatching on the input shape: a path
/// (file/dir/glob/URL/prefix, resolved by core) or a `--files-from`
/// manifest (explicit ordered file list, order preserved verbatim).
///
/// The dispatch itself is core's ([`TilesInput::convert`], #439) — the
/// `tiles` facade routes both shapes the same way, and two copies of that
/// would drift. This only adds `overview`'s `anyhow` context.
///
/// [`TilesInput::convert`]: tylertoo_core::internal::overview::tiles::TilesInput::convert
fn run_convert(
    spec: &InputSpec,
    output: &std::path::Path,
    options: &tylertoo_core::internal::overview::convert::ConvertOptions,
) -> Result<tylertoo_core::internal::overview::convert::ConvertReport> {
    tiles_input(spec)
        .convert(output, options)
        .map_err(|e| step_failed("overview conversion", e))
}

/// The core-side view of a resolved input shape.
fn tiles_input(spec: &InputSpec) -> tylertoo_core::internal::overview::tiles::TilesInput {
    use tylertoo_core::internal::overview::tiles::TilesInput;
    match spec {
        InputSpec::Path(p) => TilesInput::Path(p.clone()),
        InputSpec::Manifest(m) => TilesInput::Manifest(m.clone()),
    }
}

/// One line naming which half of the tile space this job owns (#498), logged
/// before any work so a fleet's logs say what each task was for.
fn log_shard_job(job: &ShardJob, min_zoom: u8, max_zoom: MaxZoom) {
    // `auto` is resolved inside the facade, which logs the pick (#444).
    let finest = match max_zoom {
        MaxZoom::Fixed(z) => format!("z{z}"),
        MaxZoom::Auto | MaxZoom::AutoCapped(_) => "the auto max zoom".to_string(),
    };
    log::info!(
        "[tiles] shard job {}: {}",
        job.role,
        match job.range {
            Some(r) => format!("zooms z{}..={finest} of tile range {r}", job.pivot),
            None => format!("zooms z{min_zoom}..=z{}", job.pivot.saturating_sub(1)),
        }
    );
}

/// Which job of a sharded fleet this `tiles` run is, and the slice of the
/// tile space it owns (#498).
#[derive(Debug, Clone)]
struct ShardJob {
    role: tylertoo_core::internal::shard::ShardRole,
    /// The data shard's range, or `None` for the coarse job — which owns the
    /// zooms below the pivot instead, and expresses that as an export ceiling.
    range: Option<tylertoo_core::internal::shard::TileRange>,
    pivot: u8,
    /// `ShardPlan::cut_digest_hex` — the fleet-wide identity of the cut.
    cut_digest: String,
    /// The loaded plan and its path: the facade verifies it against the
    /// input it opens and re-checks the pivot once `--max-zoom auto` is
    /// resolved (#444), on that same source.
    plan: tylertoo_core::internal::shard::ShardPlan,
    plan_path: PathBuf,
}

impl ShardJob {
    /// The core-side view of this job: everything the facade needs, without
    /// the bound plan the CLI keeps for its own `--max-zoom auto` re-check.
    /// Core owns every consequence of it (#439).
    fn as_tiles_shard(&self) -> tylertoo_core::internal::overview::tiles::TilesShard {
        tylertoo_core::internal::overview::tiles::TilesShard::new(
            self.role,
            self.range,
            self.pivot,
            self.cut_digest.clone(),
            Some(tylertoo_core::internal::overview::tiles::ShardBinding::new(
                self.plan.clone(),
                self.plan_path.clone(),
            )),
        )
    }
}

/// Resolve `--shard` / `--shard-plan` into a [`ShardJob`], failing fast on
/// everything that can be known before a byte of input is read.
///
/// The shard plan is verified against the input here as well, so a plan cut
/// for a different (or since-rewritten) file is an error in milliseconds
/// rather than a fleet of jobs that each tile something slightly different.
fn resolve_shard_job(
    shard: Option<&str>,
    shard_plan: Option<&Path>,
    max_zoom: u8,
) -> Result<Option<ShardJob>> {
    use tylertoo_core::internal::shard::ShardRole;

    let Some(shard) = shard else {
        // clap's `requires` makes the reverse pairing impossible, but a plan
        // with no role is a silent no-op worth naming.
        anyhow::ensure!(
            shard_plan.is_none(),
            "--shard-plan needs --shard to say which job this is: `--shard coarse` for the run \
             that owns the zooms coarser than the pivot and writes the convert plan, or \
             `--shard I/N` \
             for data shard I"
        );
        return Ok(None);
    };
    let plan_path = shard_plan.expect("clap requires --shard-plan alongside --shard");
    let role = ShardRole::parse(shard)?;

    // The plan is bound to the input by the facade, on the source it
    // converts (#788: one source per run): a plan cut for a different (or
    // since-rewritten) file is refused there before any row is read.
    let (plan, range) = tylertoo_core::internal::shard::resolve_range(plan_path, role, None)?;

    // Core owns the pivot-vs-finest-zoom rule (inclusive: pivot == max_zoom
    // leaves every shard exactly one zoom, which is legal), so the Rust API
    // gets the same guard and the CLI only surfaces it.
    plan.check_max_zoom(max_zoom, plan_path)?;
    // The coarse job's own half (a pivot at or below --min-zoom leaves it
    // nothing to build, unless --plan-only) is core's rule
    // (`ConfigError::CoarseShardHasNoZoom`, #779), checked by the
    // `TilesOptions::validate` that runs right after this.
    Ok(Some(ShardJob {
        role,
        range,
        pivot: plan.pivot_zoom,
        // #498: the digest of the CUT, stamped into the convert plan's
        // fingerprint so the fleet is bound to one `shards.json` by
        // construction. Set on the coarse job (which writes the plan) and on
        // every data shard (which must present the same cut).
        cut_digest: plan.cut_digest_hex(),
        plan,
        plan_path: plan_path.to_path_buf(),
    }))
}

/// Resolve an [`InputSpec`] to the core's [`ConvertSource`](tylertoo_core::internal::input_set::ConvertSource), the one way.
///
/// Shared by `tiles --shard` and `shard-plan` so the two can never disagree
/// about what an input *is* — a shard plan cut over a manifest has to bind to
/// the same part list the shard jobs will read.
fn resolve_convert_source(
    spec: &InputSpec,
) -> Result<tylertoo_core::internal::input_set::ConvertSource> {
    use tylertoo_core::internal::input_set::ConvertSource;
    Ok(match spec {
        InputSpec::Path(p) => ConvertSource::resolve_path(p)?,
        InputSpec::Manifest(p) => ConvertSource::from_manifest(p)?,
    })
}

/// The sharded-fleet half of a `tiles` configuration (#498): load the shard
/// plan, bind it to the input, and hand the job to the facade, which
/// re-checks the binding on the input it converts and resolves `--max-zoom
/// auto` there (#444, #788). Core's validation runs before and after.
fn resolve_tiles_job(
    args: &TilesArgs,
    spec: &InputSpec,
    options: &mut TilesOptions,
) -> Result<Option<ShardJob>> {
    let validate = |options: &TilesOptions| {
        if args.plan_only {
            options.validate_plan_only()
        } else {
            options.validate().map(|_| ())
        }
    };
    validate(options)?;
    // The options' zoom range: `--band` sets it in place of the flags.
    let asked = args.max_zoom.unwrap_or(MaxZoom::Auto);
    let (min_zoom, max_zoom) = match options.convert.levels {
        tylertoo_core::LevelPlan::ZoomRange { min_zoom, max_zoom } => (min_zoom, max_zoom),
        _ => (args.min_zoom, asked.plan_zoom()),
    };
    let shard = resolve_shard_job(args.shard.as_deref(), args.shard_plan.as_deref(), max_zoom)?;
    if let Some(job) = &shard {
        // A plan cut for a different (or since-rewritten) input is refused
        // first, before the fleet rules the validation below adds (`--shard
        // requires --plan`): the mismatch is the error that names the fix.
        // Main's order; it reads the footers, so only a sharded job pays it.
        job.plan
            .verify_source(&resolve_convert_source(spec)?, &job.plan_path)?;
        // The fleet-wide selection now, so `--max-zoom auto` estimates over
        // the rows this job reads; the facade applies the rest (#439).
        let tiles_shard = job.as_tiles_shard();
        tiles_shard.apply_selection(&mut options.convert);
        options.shard = Some(tiles_shard);
        validate(options)?;
    }
    // #444/#788: `--max-zoom auto` is estimated by the facade over the
    // source it converts (the shard plan is verified, and its pivot
    // re-checked against the resolved zoom, on that same source).
    if let Some(job) = &shard {
        if args.plan_only {
            // The coarse job's usual line names the zooms it builds; this one
            // builds none (and its pivot may sit at --min-zoom, #560).
            log::info!(
                "[tiles] shard job {}: plan only — writes the convert plan for pivot z{}, \
                 builds no zoom",
                job.role,
                job.pivot
            );
        } else {
            let finest = if options.convert.auto_max_zoom {
                asked
            } else {
                MaxZoom::Fixed(max_zoom)
            };
            log_shard_job(job, min_zoom, finest);
        }
    }
    Ok(shard)
}

/// The flags a `--plan-only` run ignores (#600): the export options core
/// names ([`TilesOptions::ignored_by_plan_only`]), then this CLI's own
/// `--report` and `--force`.
fn plan_only_ignored(args: &TilesArgs, options: &TilesOptions) -> Vec<&'static str> {
    let mut ignored = options.ignored_by_plan_only(&tiles_export_defaults(args));
    ignored.extend(
        [("--report", args.report.is_some()), ("--force", args.force)]
            .into_iter()
            .filter_map(|(flag, set)| set.then_some(flag)),
    );
    ignored
}

/// `tiles --plan-only` (#560): pass 1 + the level assignment, `--save-plan`,
/// stop. No archive, no intermediate overview, no export.
///
/// The fleet's coarse job splits into two products — the zooms below the pivot,
/// and the plan the data shards consume. When an external archive owns those
/// zooms (an aggregate-into-fields handover build) the tiles are thrown away,
/// and this is the job without them.
fn run_plan_only(args: TilesArgs) -> Result<()> {
    // No OUTPUT is written, so none is accepted: a path on the command line
    // that nothing would ever create is a misunderstanding worth failing on,
    // not a silently ignored argument. (With --files-from the lone positional
    // lands in `input`, which `resolve_io_for_planning` reports on.)
    anyhow::ensure!(
        args.output.is_none(),
        "--plan-only writes no PMTiles archive, so it takes no OUTPUT: got {}. \
         The plan goes to --save-plan; drop the output path",
        args.output.as_ref().expect("checked").display()
    );
    let spec = resolve_io_for_planning(args.input.clone(), args.files_from.clone())?;

    // #600: export flags are ignored here, but not unchecked: core validates
    // the same `TilesOptions` the full coarse job runs with.
    let mut options = tiles_options(&args)?;
    let shard = resolve_tiles_job(&args, &spec, &mut options)?;
    // #600: the fleet recipe is the coarse job's line plus this flag, and that
    // line carries export-only flags. They cannot move the plan, so they are
    // tolerated, and said so once, now that every refusal has run. Core names
    // the ignored export options; `--report` and `--force` are this CLI's.
    let ignored = plan_only_ignored(&args, &options);
    if !ignored.is_empty() {
        log::info!(
            "--plan-only: ignoring export options {}",
            ignored.join(", ")
        );
    }

    let save_plan = args
        .tuning
        .save_plan
        .clone()
        .expect("clap requires --save-plan alongside --plan-only");

    let start = std::time::Instant::now();
    let report =
        tylertoo_core::internal::overview::tiles::write_plan(&tiles_input(&spec), &options)
            .map_err(|e| match e {
                tylertoo_core::internal::overview::tiles::TilesError::Convert(e) => {
                    anyhow::Error::new(e).context("writing the convert plan failed")
                }
                other => other.into(),
            })?;

    say!("✓ Wrote the convert plan (no tiles: --plan-only)");
    say!("  input:  {}", spec.display());
    say!(
        "  plan:   {} ({})",
        save_plan.display(),
        HumanBytes(report.plan_bytes)
    );
    say!(
        "  rows:   {} input row(s) → {} feature(s) ({} point, {} line, {} polygon)",
        format_number(report.input_rows as u64),
        format_number(report.input_features as u64),
        format_number(report.points as u64),
        format_number(report.lines as u64),
        format_number(report.polygons as u64),
    );
    say!(
        "  levels: {} planned level(s) populated{}",
        report.levels.len(),
        if report.skipped_empty_levels.is_empty() {
            String::new()
        } else {
            format!(
                ", {} empty and omitted (z{})",
                report.skipped_empty_levels.len(),
                report
                    .skipped_empty_levels
                    .iter()
                    .map(|s| s.zoom.map_or_else(|| "-".to_string(), |z| z.to_string()))
                    .collect::<Vec<_>>()
                    .join(",")
            )
        }
    );
    for layer in &report.layers {
        say!(
            "  layer {:?}: {} row(s) → {} feature(s), {} level(s)",
            layer.layer,
            format_number(layer.plan.input_rows as u64),
            format_number(layer.plan.input_features as u64),
            layer.plan.levels.len(),
        );
    }
    // The provenance an operator most often wants to check before spending
    // shard hours: which column decided every cell winner, and the ladder.
    say!(
        "  ranking: {}{}",
        report.ranking.mode,
        report
            .ranking
            .column
            .as_deref()
            .map_or_else(String::new, |c| format!(" on {c:?}"))
    );
    if let Some(spec) = &report.entry_zoom {
        say!("  entry-zoom ladder: {spec}");
    }
    if args.verbose {
        for l in &report.levels {
            say!(
                "  level {:<2} (z{:<2}) gsd {:>10.2} m: {:>9} feature(s)",
                l.planned_level,
                l.zoom.map_or_else(|| "-".to_string(), |z| z.to_string()),
                l.gsd,
                format_number(l.feature_count as u64),
            );
        }
    }
    say!(
        "  time:   {:.2}s total (pass 1 {:.2}s, assignment {:.2}s)",
        start.elapsed().as_secs_f64(),
        report.pass1_secs,
        report.assign_secs,
    );
    if shard.is_some() {
        say!(
            "  next:   give this plan to every data shard with --plan {}",
            save_plan.display()
        );
    } else if let Some(column) = &options.layer_column {
        say!(
            "  next:   replay this plan in an unsharded run (`tiles --layer-column {column} \
             --plan {}`). For a sharded build, re-run with --shard coarse --shard-plan",
            save_plan.display()
        );
    } else {
        // No cut digest in the fingerprint, so a data shard (which presents
        // its shard plan's) refuses this plan — say so here rather than at
        // the first shard of the fleet.
        say!(
            "  next:   replay this plan in an unsharded run (`tiles --plan {0}` or \
             `overview --plan {0}`). It records no shard plan, so a fleet's data shards \
             refuse it: for a fleet, re-run with --shard coarse --shard-plan <the fleet's \
             shard plan>",
            save_plan.display()
        );
    }
    Ok(())
}

/// Run `tylertoo tiles`: the one-shot GeoParquet → PMTiles facade.
///
/// The policy — intermediate-overview lifecycle and preflights, the #380
/// declaration rule, empty shard/coarse outcomes, the combined report —
/// lives in core ([`tylertoo_core::internal::overview::tiles`], #439). This maps the
/// parsed arguments onto [`TilesOptions`] and prints.
///
/// [`TilesOptions`]: tylertoo_core::internal::overview::tiles::TilesOptions
/// Whether a convert with `options` stands in for dropped polygons with
/// placeholder squares (#745), for the empty-zoom hint: the square disposition globally (the default, unless an entry-zoom
/// ladder turns it into points) or in a `--representation` square band.
fn makes_placeholder_squares(
    options: &tylertoo_core::internal::overview::convert::ConvertOptions,
) -> bool {
    use tylertoo_core::internal::overview::simplify::{CollapseMode, Representation};

    let global = match options.simplify.collapse {
        CollapseMode::Square => true,
        CollapseMode::Auto => options.entry_zoom.is_none(),
        _ => false,
    };
    let banded = options
        .representation
        .iter()
        .any(|b| b.repr == Representation::Square);
    global || banded
}

fn run_tiles(args: TilesArgs) -> Result<()> {
    use tylertoo_core::internal::overview::convert::ConvertReport;
    use tylertoo_core::internal::overview::tiles::{
        self, IntermediateOverview, TilesObserver, TilesOutcome,
    };

    // #560: the plan-writing half of the coarse job, on its own. Branches
    // before the OUTPUT is resolved, because there is none.
    if args.plan_only {
        return run_plan_only(args);
    }

    let (spec, output) = resolve_io(
        args.input.clone(),
        args.output.clone(),
        args.files_from.clone(),
    )?;

    config::check_output(&output, OutputKind::Pmtiles, args.force)?;
    let named: Vec<&Path> = [output.as_path(), spec.path()]
        .into_iter()
        .chain(args.keep_overview.as_deref())
        .chain(args.shard_plan.as_deref())
        .chain(args.tuning.plan_paths())
        .collect();
    preflight_report(args.report.as_deref(), &named)?;

    // #433/#779: the whole configuration is checked before the convert,
    // which on a large input runs for minutes before the export would
    // otherwise refuse a knob; core re-checks inside the facade.
    let mut tiles_options = tiles_options(&args)?;
    if let Some(bake) = &tiles_options.bake {
        config::check_output(bake, OutputKind::GeoParquet, args.force)?;
    }
    resolve_tiles_job(&args, &spec, &mut tiles_options)?;
    let squares = makes_placeholder_squares(&tiles_options.convert);
    let input = tiles_input(&spec);
    if let Some(shards) = args.shards {
        return run_sharded(&args, shards, &input, &output, &tiles_options);
    }

    // #314: the disk cost of the one-shot facade must not be silent — name
    // the intermediate's path, size and fate between the two halves, so a
    // failed export has already said where the file is.
    struct Printer {
        verbose: bool,
    }
    impl TilesObserver for Printer {
        fn overview_written(&mut self, intermediate: &IntermediateOverview, c: &ConvertReport) {
            say!(
                "  intermediate overview: {} ({}{})",
                intermediate.path.display(),
                HumanBytes(intermediate.bytes),
                if intermediate.retained {
                    ", retained"
                } else {
                    ", removed after export; --keep-overview PATH retains it"
                }
            );
            if self.verbose {
                say!(
                    "Overview: {} input features → {} drawn across {} levels in {:.2}s",
                    format_number(c.input_features as u64),
                    format_number(c.drawn_features as u64),
                    c.levels.len(),
                    c.duration_secs
                );
            }
        }
    }
    let mut printer = Printer {
        verbose: args.verbose,
    };

    let report =
        match tiles::convert_to_pmtiles_observed(&input, &output, &tiles_options, &mut printer)? {
            // #498 / #541: an empty data shard and an empty coarse job are
            // legal outcomes — core wrote the valid tile-less archive; this
            // only reports it.
            TilesOutcome::EmptyShard(info) => {
                if let Some(report_path) = &args.report {
                    write_report(report_path, &info)?;
                }
                say!(
                    "✓ shard {} owns no input rows; wrote an empty archive at {}",
                    info.role,
                    output.display()
                );
                say!(
                    "  z{}..z{} declared, 0 tiles. This is normal for a cut whose data is \
                     concentrated elsewhere — `tylertoo merge` skips a tile-less input.",
                    info.min_zoom,
                    info.max_zoom,
                );
                return Ok(());
            }
            TilesOutcome::EmptyCoarse(info) => {
                if let Some(report_path) = &args.report {
                    write_report(report_path, &info)?;
                }
                // #332: a coarse job's cell zooms, without feature tiles.
                if info.total_tiles > 0 {
                    say!(
                        "✓ coarse job wrote {} cell tiles across z{}..z{} to {}; {}",
                        format_number(info.total_tiles as u64),
                        info.min_zoom,
                        info.max_zoom,
                        output.display(),
                        info.why
                    );
                    print_diagnostics(&info.diagnostics);
                    return Ok(());
                }
                say!(
                    "✓ coarse job has no features at z{}..z{}; wrote an empty archive at {}",
                    info.min_zoom,
                    info.max_zoom,
                    output.display()
                );
                say!(
                    "  Every feature first appears at or past the pivot z{}, so the data shards \
                     hold all of it. Any --save-plan was written as usual; `tylertoo merge` \
                     skips a tile-less input.",
                    info.pivot_zoom
                );
                return Ok(());
            }
            TilesOutcome::Converted(report) => report,
            TilesOutcome::Layered(report) => {
                let name = output.file_name().unwrap_or_default().to_string_lossy();
                print_layered(&report, &spec.label(), &name);
                say_baked(tiles_options.bake.as_deref(), &output);
                if let Some(report_path) = &args.report {
                    write_report(report_path, &*report)?;
                }
                return Ok(());
            }
            other => anyhow::bail!("unhandled tiles outcome: {other:?}"),
        };
    let (convert_report, export_report) = (&report.convert, &report.export);

    if args.verbose {
        for z in &export_report.zooms {
            say!(
                "  z{:<2} (level {}): {:>7} tiles, {:>9} features",
                z.zoom,
                z.level,
                z.tile_count,
                z.tile_feature_count
            );
        }
    }

    say!(
        "✓ Converted {} → {}",
        spec.label(),
        output.file_name().unwrap_or_default().to_string_lossy()
    );
    say!(
        "  {} tiles across z{}..z{} in {:.2}s",
        format_number(export_report.total_tiles as u64),
        export_report.min_zoom,
        export_report.max_zoom,
        convert_report.duration_secs + export_report.duration_secs
    );
    print_diagnostics(
        convert_report
            .diagnostics
            .iter()
            .chain(&export_report.diagnostics),
    );
    // #380: the summary line above covers the requested (declared) range,
    // which can be wider than the archive's own PMTiles header (#529, #522:
    // the header always reflects the zooms that actually hold a tile) — say
    // which zooms in the requested range hold nothing rather than let the
    // summary imply they do.
    let empty_zooms: Vec<String> = report
        .empty_declared_zooms()
        .iter()
        .map(|z| format!("z{z}"))
        .collect();
    if !empty_zooms.is_empty() {
        // With placeholder squares on, the level was empty because no patch
        // added up to a placeholder of area (accumulate.rs). Otherwise point at the
        // generalization, and at `--no-collapse` only when it was given.
        if squares {
            say!(
                "  {} declared but empty: too little polygon area in any one spot to draw a \
                 placeholder there",
                empty_zooms.join(", ")
            );
        } else {
            say!(
                "  {} declared but empty: every feature generalized away there{}, \
                 or an entry-zoom ladder holds every feature out of them",
                empty_zooms.join(", "),
                if args.tuning.syntax.no_collapse {
                    " (drop --no-collapse to keep placeholders)"
                } else {
                    ""
                },
            );
        }
    }

    say_baked(tiles_options.bake.as_deref(), &output);

    // The combined report so the one-step run captures both halves the
    // two-step chain would write (`overview --report` + `export-pmtiles
    // --report`). Core owns its shape ({"convert", "export"}).
    if let Some(report_path) = &args.report {
        write_report(report_path, &*report)?;
    }

    Ok(())
}

/// The `tiles --bake` line: where the baked copy went and where its
/// archive sits in it.
fn say_baked(bake: Option<&Path>, archive: &Path) {
    let Some(bake) = bake else { return };
    match tylertoo_core::locate_baked(bake) {
        Ok(Some(at)) => say!(
            "✓ Baked {} into {} ({} at byte {})",
            archive.file_name().unwrap_or_default().to_string_lossy(),
            bake.display(),
            HumanBytes(at.length),
            format_number(at.offset)
        ),
        _ => say!("✓ Baked {} into {}", archive.display(), bake.display()),
    }
}

/// The `tiles --layer-column` summary (#821): a line per layer, then totals.
fn print_layered(report: &tylertoo_core::LayeredReport, input: &str, output: &str) {
    for layer in &report.layers {
        say!(
            "  layer {:?}: {} rows → {} tiles across z{}..z{}",
            layer.layer,
            format_number(layer.input_rows),
            format_number(layer.report.export.total_tiles as u64),
            layer.report.export.min_zoom,
            layer.report.export.max_zoom,
        );
    }
    for layer in &report.empty_layers {
        say!("  layer {layer:?}: nothing left to draw; left out");
    }
    if report.filtered_rows > 0 {
        say!(
            "  {} rows dropped by --filter or --bbox",
            format_number(report.filtered_rows)
        );
    }
    say!(
        "✓ Converted {input} → {output} ({} layers by {:?})",
        report.layers.len(),
        report.layer_column,
    );
    say!("  {} tiles", format_number(report.total_tiles as u64));
    print_diagnostics(report.layers.iter().flat_map(|l| {
        l.report
            .convert
            .diagnostics
            .iter()
            .chain(&l.report.export.diagnostics)
    }));
    print_diagnostics(&report.diagnostics);
}

fn write_report(path: &Path, report: &impl serde::Serialize) -> Result<()> {
    tylertoo_core::internal::diagnostics::write_report(path, report)
        .with_context(|| format!("failed to write report to {}", path.display()))?;
    say!("  report written to {}", path.display());
    Ok(())
}

/// Print the core diagnostic channel for any completed command.
fn print_diagnostics<'a>(
    events: impl IntoIterator<Item = &'a tylertoo_core::internal::diagnostics::Diagnostic>,
) {
    for diagnostic in events.into_iter().filter(|d| !d.is_detail()) {
        say!("  {diagnostic}");
    }
}

/// `tiles --shards N` (#548).
fn run_sharded(
    args: &TilesArgs,
    shards: usize,
    input: &tiles::TilesInput,
    output: &Path,
    options: &TilesOptions,
) -> Result<()> {
    let sharded = sharded::ShardedOptions {
        shards,
        pivot_zoom: args.pivot,
        dir: args.shard_dir.clone(),
    };
    let prepared = sharded::prepare(input, output, options, &sharded)?;
    if args.shard_prepare {
        print_fleet(&prepared);
        return Ok(());
    }

    struct Printer;
    impl tiles::TilesObserver for Printer {
        fn job_finished(&mut self, job: &sharded::JobReport) {
            say!(
                "  {}: {} tiles in {:.2}s",
                job.job,
                format_number(job.tiles as u64),
                job.duration_secs
            );
        }
    }
    let program = match PROGRAM.get() {
        Some(program) => program.clone(),
        None => vec![std::env::current_exe()?.into_os_string()],
    };
    let report = sharded::build(prepared, &program, &mut Printer)?;
    say!(
        "✓ Built {} from {shards} data shard(s): {} tiles across z{}..z{} in {:.2}s",
        output.file_name().unwrap_or_default().to_string_lossy(),
        format_number(report.merge.tiles_total),
        report.merge.min_zoom,
        report.merge.max_zoom,
        report.duration_secs
    );
    print_diagnostics(&report.diagnostics);
    if let Some(path) = &args.report {
        write_report(path, &report)?;
    }
    Ok(())
}

/// The commands that run `prepared` on a Slurm cluster.
fn print_fleet(prepared: &sharded::Prepared) {
    let dir = prepared.dir().display().to_string();
    let last = prepared.cut().shards() - 1;
    say!("✓ Prepared {dir}. Every job reads it, so it must be on shared storage.");
    say!("  On Slurm, with the resources each job needs added to its sbatch:");
    // Quoted for the shell of the job, then for the one that submits it.
    let job = |job: &str| {
        let command = format!("tylertoo shard-job '{}' {job}", dir.replace('\'', r"'\''"));
        command
            .replace('\\', r"\\")
            .replace('"', "\\\"")
            .replace('$', r"\$")
            .replace('`', r"\`")
    };
    say!("  coarse=$(sbatch --parsable --wrap \"{}\")", job("coarse"));
    say!(
        "  shards=$(sbatch --parsable --dependency=afterok:$coarse --array=0-{last} --wrap \"{}\")",
        job("$SLURM_ARRAY_TASK_ID")
    );
    say!(
        "  sbatch --dependency=afterok:$shards --wrap \"{}\"",
        job("merge")
    );
}

/// Run `tylertoo shard-job`.
fn run_shard_job(args: &ShardJobArgs) -> Result<()> {
    let resources = sharded::JobResources {
        workers: args.workers,
        memory_limit: args.memory_limit,
        supervised: args.supervised,
    };
    let build = sharded::Prepared::open(&args.dir)?;
    let (profile, limit) = build.memory();
    let _allocator = apply_memory_profile_allocator(profile, args.memory_limit.or(limit));
    match build.run_job(args.job, resources)? {
        sharded::JobOutcome::Tiled(job) => {
            say!("✓ {}: {} tiles", job.job, format_number(job.tiles as u64));
            print_diagnostics(&job.diagnostics);
        }
        sharded::JobOutcome::Merged(merge, output) => say!(
            "✓ Merged {} archives into {}: {} tiles across z{}..z{}",
            merge.inputs,
            output.display(),
            format_number(merge.tiles_total),
            merge.min_zoom,
            merge.max_zoom
        ),
    }
    Ok(())
}

/// Run `tylertoo overview`: build a multi-resolution overview GeoParquet file.
fn run_overview(args: OverviewArgs) -> Result<()> {
    let (spec, output) = resolve_io(
        args.input.clone(),
        args.output.clone(),
        args.files_from.clone(),
    )?;

    // #427: refuse an existing output (without --force) before any work. The
    // overview itself is written to a sibling and renamed over OUTPUT at the
    // end, so an interrupted run leaves a previous file intact either way.
    config::check_output(&output, OutputKind::GeoParquet, args.force)?;
    let named: Vec<&Path> = [output.as_path(), spec.path()]
        .into_iter()
        .chain(args.tuning.plan_paths())
        .collect();
    preflight_report(args.report.as_deref(), &named)?;

    let options = overview_options(&args)?;
    // #779: every rule that needs no input. `--max-zoom auto` is estimated
    // by the conversion over its own source (#444, #788).
    options.validate()?;

    let report = run_convert(&spec, &output, &options)?;

    // Human-readable summary.
    say!();
    say!(
        "✓ Overview {} → {}",
        spec.label(),
        output.file_name().unwrap_or_default().to_string_lossy()
    );
    say!(
        "  {} input features → {} drawn across {} levels in {:.2}s",
        format_number(report.input_features as u64),
        format_number(report.drawn_features as u64),
        report.levels.len(),
        report.duration_secs
    );
    say!(
        "  {:>3}  {:>12}  {:>10}  {:>10}  {:>12}",
        "lvl",
        "gsd(m)",
        "features",
        "vertices",
        "bytes"
    );
    for lvl in &report.levels {
        say!(
            "  {:>3}  {:>12.2}  {:>10}  {:>10}  {:>12}",
            lvl.level,
            lvl.gsd,
            format_number(lvl.feature_count as u64),
            format_number(lvl.vertex_count as u64),
            HumanBytes(lvl.compressed_bytes.max(0) as u64)
        );
    }
    print_diagnostics(report.diagnostics.iter());

    if let Some(report_path) = &args.report {
        write_report(report_path, &report)?;
    }

    Ok(())
}

/// Run `tylertoo validate`: check a GeoParquet overview file (spec §6.2).
fn run_validate(args: ValidateArgs) -> Result<()> {
    use tylertoo_core::internal::overview::check::validate_file;

    reject_files_from(args.files_from.as_ref(), "validate")?;
    require_single_local_file(&args.file, "validate")?;

    let report = validate_file(&args.file)
        .map_err(|e| anyhow::anyhow!("could not open '{}': {e}", args.file.display()))?;

    println!("Validating {}", args.file.display());
    for check in &report.checks {
        let mark = if check.passed { "PASS" } else { "FAIL" };
        println!("  [{mark}] {}: {}", check.name, check.message);
    }

    if report.is_valid() {
        println!(
            "\n✓ valid overview file ({} checks passed)",
            report.checks.len()
        );
        Ok(())
    } else {
        let failed = report.failures().count();
        anyhow::bail!("{failed} check(s) failed");
    }
}

/// `validate`, `decode`, and `export-pmtiles` read exactly ONE local file.
/// Multi-partition inputs (directories, globs, `s3://`/`gs://` prefixes,
/// `--files-from` manifests) and remote URLs are converter features
/// (`overview`, `tiles`); reject them here with a one-line pointer instead
/// of an obscure I/O or parquet error.
fn require_single_local_file(input: &std::path::Path, subcommand: &str) -> Result<()> {
    let s = input.to_string_lossy();
    if s.contains("://") {
        // Query string / fragment stripped: `s3://b/set/?x` is a prefix.
        let no_meta = s.split(['?', '#']).next().unwrap_or(&s);
        let shown = redact_query(&s);
        if no_meta.ends_with('/') {
            anyhow::bail!(
                "`tylertoo {subcommand}` reads a single local file, but {} is a \
                 remote prefix; multi-partition input (directories, globs, \
                 s3://gs:// prefixes, --files-from) is supported by the `overview` \
                 and `tiles` subcommands",
                shown
            );
        }
        anyhow::bail!(
            "`tylertoo {subcommand}` does not support remote inputs (got {}); \
             remote URLs (s3://, https://, gs://) are supported by the `overview` \
             and `tiles` subcommands — download the file first (e.g. `aws s3 cp`)",
            shown
        );
    }
    let kind = if input.is_dir() {
        "a directory"
    } else if s.contains(['*', '?', '[']) {
        "a glob pattern"
    } else {
        return Ok(());
    };
    anyhow::bail!(
        "`tylertoo {subcommand}` reads a single local file, but {} is {kind}; \
         multi-partition input (directories, globs, s3://gs:// prefixes, \
         --files-from) is supported by the `overview` and `tiles` subcommands",
        input.display()
    );
}

/// Reject `--files-from` on single-file subcommands with the same pointer
/// (clap alone would say only "unexpected argument '--files-from'").
fn reject_files_from(files_from: Option<&PathBuf>, subcommand: &str) -> Result<()> {
    if files_from.is_some() {
        anyhow::bail!(
            "`tylertoo {subcommand}` reads a single local file and does not \
             support --files-from; multi-partition input is supported by the \
             `overview` and `tiles` subcommands"
        );
    }
    Ok(())
}

fn run_export_pmtiles(args: ExportPmtilesArgs) -> Result<()> {
    use tylertoo_core::internal::overview::export::export_pmtiles;

    // #427: refuse an existing output (without --force) and a bad option
    // before the input is even looked at. The option rules are core's.
    config::check_output(&args.output, OutputKind::Pmtiles, args.force)?;
    preflight_report(args.report.as_deref(), &[&args.output, &args.input])?;
    let opts = export_options(&args)?;
    opts.validate()?;
    reject_files_from(args.files_from.as_ref(), "export-pmtiles")?;
    require_single_local_file(&args.input, "export-pmtiles")?;

    say!(
        "Exporting {} → {}",
        args.input.display(),
        args.output.display()
    );
    let report =
        export_pmtiles(&args.input, &args.output, &opts).map_err(|e| step_failed("export", e))?;

    say!("  zooms z{}..z{}", report.min_zoom, report.max_zoom);
    if let Some(vd) = &report.variable_depth {
        say!(
            "  variable depth: canonical z{}, deepest stored z{}, {} of {} probed tile(s) stopped",
            vd.canonical_max_zoom,
            vd.stored_max_zoom
                .map_or_else(|| "-".to_string(), |z| z.to_string()),
            vd.stopped_tiles,
            vd.probed_tiles,
        );
    }
    for z in &report.zooms {
        say!(
            "  z{:<2} (level {}): {:>7} tiles, {:>9} features{}{}{}{}",
            z.zoom,
            z.level,
            z.tile_count,
            z.tile_feature_count,
            if z.stopped_tiles > 0 {
                format!(" ({} stopped)", z.stopped_tiles)
            } else {
                String::new()
            },
            if z.oversized_tiles > 0 {
                format!(", {} oversized", z.oversized_tiles)
            } else {
                String::new()
            },
            if z.encode_dropped_features > 0 {
                format!(", {} unencodable", z.encode_dropped_features)
            } else {
                String::new()
            },
            if z.encode_quantized_features > 0 {
                format!(", {} collapsed at extent", z.encode_quantized_features)
            } else {
                String::new()
            }
        );
    }
    say!(
        "\n✓ {} tiles, {} features, {} oversized tiles in {:.2}s{}",
        report.total_tiles,
        report.total_tile_features,
        report.oversized_tiles,
        report.duration_secs,
        if report.encode_dropped_features > 0 {
            // #431: never let the summary read as an unqualified success.
            format!(
                " \u{2014} {} tile feature(s) dropped at MVT encode; see below",
                report.encode_dropped_features
            )
        } else {
            String::new()
        }
    );
    print_diagnostics(report.diagnostics.iter());

    if let Some(path) = &args.report {
        write_report(path, &report)?;
    }
    Ok(())
}

/// Run `tylertoo pyramid`: merge per-band PMTiles archives into one (thin
/// facade over `tylertoo_core::internal::pyramid::merge_bands`).
fn run_pyramid(args: PyramidArgs) -> Result<()> {
    use tylertoo_core::internal::pyramid::{build_pyramid, parse_bands};

    // #452: the archive is created only after every band is tiled.
    config::check_output(&args.output, OutputKind::Pmtiles, args.force)?;
    preflight_report(args.report.as_deref(), &[&args.output])?;

    // #779: the option rules, before any band is tiled.
    let opts = pyramid_options(&args)?;
    opts.validate()?;

    // Spec parsing, band-set validation and the band-input existence check
    // (with its stripped-`=LAYER` hint) all live in core (#445).
    let bands = parse_bands(&args.bands)
        .map_err(|message| config::ConfigError::invalid_spec("--band", message))?;

    let report =
        build_pyramid(&bands, &args.output, &opts).map_err(|e| step_failed("pyramid build", e))?;

    for (layer, lo, hi, n) in &report.per_band_tiles {
        say!(
            "  z{lo}-{hi} -> layer {layer:?}: {} tiles",
            format_number(*n as u64)
        );
    }
    print_diagnostics(report.diagnostics.iter());
    print_publication(
        &report.metadata,
        &report.metadata_conflicts,
        &report.bands_without_metadata,
        "bands",
    );
    say!(
        "✓ Built {} band(s) → {} ({} tiles)",
        bands.len(),
        args.output.display(),
        format_number(report.total_tiles as u64)
    );
    if let Some(path) = &args.report {
        write_report(path, &report)?;
    }
    Ok(())
}

/// A path's identity for "is this the same file?", resolved as far as the
/// filesystem allows.
///
/// The file itself need not exist (the output usually does not), so the
/// *parent* is canonicalized and the file name re-joined — that collapses
/// `./out.pmtiles`, `dir/../out.pmtiles` and a symlinked directory to one
/// key. When even the parent cannot be resolved the literal path is the key,
/// which is what the comparison did before and is never worse.
fn canonical_key(path: &Path) -> PathBuf {
    if let Ok(real) = path.canonicalize() {
        return real;
    }
    match (path.parent(), path.file_name()) {
        (Some(parent), Some(name)) => {
            let parent = if parent.as_os_str().is_empty() {
                Path::new(".")
            } else {
                parent
            };
            match parent.canonicalize() {
                Ok(real) => real.join(name),
                Err(_) => path.to_path_buf(),
            }
        }
        _ => path.to_path_buf(),
    }
}

/// `--report` preflight (#452): the report is written when the run ends, so
/// a bad path would otherwise throw the finished run away. It is rewritten
/// in place, so an existing report must itself be writable. It must not be
/// any of `others` (the paths the command line names for the run to write
/// or read): written last, it would replace the finished output, or the
/// source data, with JSON. Only those paths are compared, not the files a
/// directory, glob or `--files-from` input expands to.
fn preflight_report(report: Option<&Path>, others: &[&Path]) -> Result<()> {
    let Some(path) = report else {
        return Ok(());
    };
    let key = canonical_key(path);
    if let Some(other) = others.iter().find(|o| canonical_key(o) == key) {
        anyhow::bail!(
            "--report {} is the same file as {}; the report would overwrite it",
            path.display(),
            other.display()
        );
    }
    tylertoo_core::internal::atomic_output::check_writable_in_place(path)
        .map_err(|e| anyhow::anyhow!("--report: {e}"))
}

/// Run `tylertoo merge`: several disjoint PMTiles archives → one (thin facade
/// over `tylertoo_core::internal::merge::merge_shards`).
/// `tylertoo shard-plan` — step 0 of a sharded build (#498).
fn run_shard_plan(args: ShardPlanArgs) -> Result<()> {
    use tylertoo_core::internal::shard::ShardPlan;

    // No `exists()` precheck: a shard plan is cut for whatever a fleet will
    // read, which may be a directory, a glob, an s3:// prefix or a manifest.
    // `ConvertSource::resolve` names a bad input far better than a bare
    // stat() ever could, and is the same resolution `tiles` performs.
    let spec = resolve_io_for_planning(args.input, args.files_from)?;
    // Every job of a fleet must be given the SAME shard plan, so replacing
    // one mid-build silently re-cuts the tile space: --force to overwrite.
    config::check_output(&args.output, OutputKind::ShardPlan, args.force)?;

    let source = resolve_convert_source(&spec)?;
    let plan = ShardPlan::compute(&source, args.pivot, args.shards)?;
    plan.save(&args.output)?;

    let input_label = spec.display();
    say!(
        "Cut {} shard(s) at pivot z{} for {input_label}",
        plan.shards(),
        plan.pivot_zoom,
    );
    let total = plan.estimated_rows_total.max(1);
    for (i, r) in plan.ranges.iter().enumerate() {
        say!(
            "  shard {i:<3} tiles {}..={}  ({:>5} pivot tile(s), ~{} row(s), {:.1}%)",
            r.lo,
            r.hi,
            r.hi - r.lo + 1,
            r.estimated_rows,
            100.0 * r.estimated_rows as f64 / total as f64,
        );
    }
    // This and the empty-shard note are `println!`, not `say!`: they are
    // warnings, which `--quiet` keeps, and core logs no copy of them.
    if plan.unplaced_rows > 0 {
        println!(
            "\n  ! ~{} row(s) could not be placed: their row groups carry no usable bbox \
             statistics (or cover so much of the pivot zoom that they name no cut point), so \
             they were spread evenly instead of balanced. Run the input through `gpio \
             sort hilbert --add-bbox` to give every row group a tight covering, and the cut \
             improves for free.",
            plan.unplaced_rows
        );
    }
    // A range with no estimated rows is legal — the cut has to tile the pivot
    // zoom with no gap, so a dataset concentrated in one corner leaves the
    // rest of the fleet empty — but it is also almost always a sign the fleet
    // is too large for the data. Those jobs still run (and now exit 0 with an
    // empty archive), so the only place to notice is here, at cut time.
    let empty = plan.ranges.iter().filter(|r| r.estimated_rows == 0).count();
    if empty > 0 {
        println!(
            "\n  ! {empty} of {} shard(s) are empty of data: their ranges own pivot tiles the \
             estimator places no rows in. Those jobs will run, find nothing and write a valid \
             empty archive (the merge skips it), so nothing breaks — but a smaller --shards, \
             or a finer --pivot on a concentrated dataset, would balance the fleet better.",
            plan.shards(),
        );
    }
    say!("\n✓ wrote {}", args.output.display());
    say!(
        "\nNext:\n  \
         tylertoo tiles {input_label} coarse.pmtiles --shard coarse --shard-plan {} --save-plan convert.plan\n  \
         tylertoo tiles {input_label} shard-$i.pmtiles --shard $i/{} --shard-plan {} --plan convert.plan\n  \
         tylertoo merge out.pmtiles coarse.pmtiles shard-*.pmtiles",
        args.output.display(),
        plan.shards(),
        args.output.display(),
    );
    Ok(())
}

fn run_merge(args: MergeArgs) -> Result<()> {
    use tylertoo_core::internal::merge::{merge_shards, MergeOptions};

    // Preflight the paths the run will write, before it reads gigabytes: an
    // existing output without --force, a `--report` in a directory that does
    // not exist, or an output whose parent is missing or read-only, would
    // otherwise surface only at the end. This mirrors `--work-dir`, which
    // fails fast because the writer creates its spool file up front.
    config::check_output(&args.output, OutputKind::Pmtiles, args.force)?;
    let written_or_read: Vec<&Path> = std::iter::once(args.output.as_path())
        .chain(args.inputs.iter().map(PathBuf::as_path))
        .collect();
    preflight_report(args.report.as_deref(), &written_or_read)?;

    // Name a missing input here rather than letting the reader fail later
    // with a bare "No such file or directory" and no path. Every input is a
    // local archive read by offset, so `exists()` has a useful answer for all
    // of them — unlike `pyramid`'s bands, which may be globs or URLs.
    //
    // The input/output comparison is on canonical paths: `merge out.pmtiles
    // ./out.pmtiles shard.pmtiles` walked straight past a `PathBuf` equality
    // test. All the reads complete before `finalize` creates the output, so
    // the merge itself would have succeeded — and silently destroyed the
    // input it had just consumed, which is worse than a failed merge.
    let out_key = canonical_key(&args.output);
    for input in &args.inputs {
        if !input.exists() {
            anyhow::bail!("input archive not found: {}", input.display());
        }
        if canonical_key(input) == out_key {
            anyhow::bail!(
                "{} is both an input and the output; the merge would read it and then \
                 overwrite it, destroying the input",
                input.display()
            );
        }
    }

    if args.inputs.len() < 2 {
        // Not an error: merging one archive is a well-defined (if pointless)
        // copy, and a script that shards dynamically can legitimately end up
        // with one shard. Worth saying out loud, though.
        if !QUIET.load(Ordering::Relaxed) {
            eprintln!("note: merging a single archive just rewrites it");
        }
    }

    say!(
        "Merging {} archive(s) → {}",
        args.inputs.len(),
        args.output.display()
    );
    let opts = MergeOptions {
        work_dir: args.work_dir.clone(),
        metadata: args.publication.clone(),
    };
    let report =
        merge_shards(&args.inputs, &args.output, &opts).map_err(|e| step_failed("merge", e))?;

    for (zoom, count) in &report.per_zoom_tile_counts {
        say!("  z{:<2} {:>10} tiles", zoom, format_number(*count));
    }
    if !report.inputs_without_bounds.is_empty() {
        // Almost always a shard exported without bounds, which quietly
        // shrinks the merged archive's extent, so it belongs on stdout next
        // to the counts and not only in the log.
        say!(
            "  ! {} input(s) carried no usable bounds and were excluded from the merged bounds:",
            report.inputs_without_bounds.len()
        );
        for name in &report.inputs_without_bounds {
            say!("      {name}");
        }
    }
    print_publication(
        &report.metadata,
        &report.metadata_conflicts,
        &report.inputs_without_metadata,
        "inputs",
    );
    say!(
        "\n✓ {} tiles ({} unique) from {} archive(s), z{}..z{} in {:.2}s",
        format_number(report.tiles_total),
        format_number(report.unique_tiles),
        report.inputs,
        report.min_zoom,
        report.max_zoom,
        report.duration_secs
    );

    if let Some(path) = &args.report {
        write_report(path, &report)?;
    }
    Ok(())
}

/// Run `tylertoo decode`: PMTiles → GeoParquet (thin facade over
/// `tylertoo_core::internal::decode::decode_pmtiles`).
fn run_bake(args: &BakeArgs) -> Result<()> {
    config::check_output(&args.output, OutputKind::GeoParquet, args.force)?;
    require_single_local_file(&args.input, "bake")?;
    let report = match &args.archive {
        Some(archive) if !args.strip => {
            require_single_local_file(archive, "bake")?;
            tylertoo_core::bake(&args.input, archive, &args.output)?
        }
        _ => tylertoo_core::strip(&args.input, &args.output)?,
    };
    let verb = if args.strip { "Stripped" } else { "Baked" };
    say!(
        "✓ {verb} {} → {} ({} archive at byte {}, {} written)",
        args.input.display(),
        args.output.display(),
        HumanBytes(report.archive.length),
        format_number(report.archive.offset),
        HumanBytes(report.output_bytes)
    );
    Ok(())
}

fn run_decode(args: DecodeArgs) -> Result<()> {
    use tylertoo_core::internal::decode::{decode_pmtiles, DecodeOptions};

    // #427: refuse an existing output (without --force) before any work.
    config::check_output(&args.output, OutputKind::GeoParquet, args.force)?;
    preflight_report(args.report.as_deref(), &[&args.output, &args.input])?;
    reject_files_from(args.files_from.as_ref(), "decode")?;
    require_single_local_file(&args.input, "decode")?;

    // `--zoom N` is shorthand for `--min-zoom N --max-zoom N` (clap already
    // rejects combining them).
    let (min_zoom, max_zoom) = match args.zoom {
        Some(z) => (Some(z), Some(z)),
        None => (args.min_zoom, args.max_zoom),
    };
    let options = DecodeOptions::default()
        .with_min_zoom(min_zoom)
        .with_max_zoom(max_zoom)
        .with_layer(args.layer);
    // Before the "Decoding" line, so an inverted range prints nothing else.
    options.validate()?;

    say!(
        "Decoding {} → {}",
        args.input.display(),
        args.output.display()
    );
    let report = decode_pmtiles(&args.input, &args.output, &options)
        .with_context(|| format!("decode failed for {}", args.input.display()))?;

    match report.zoom_range {
        Some((lo, hi)) => say!("  zooms z{lo}..z{hi}, layers: {}", report.layers.join(", ")),
        None => say!("  no features matched the filters"),
    }
    say!(
        "\n✓ {} features from {} tiles ({} skipped as degenerate) in {:.2}s",
        format_number(report.features_written),
        format_number(report.tiles_read),
        report.features_skipped,
        report.elapsed_secs
    );
    say!(
        "  note: output is the tiled representation (simplified, clipped, \
         duplicated across zooms); see `tylertoo decode --help`"
    );

    if let Some(path) = &args.report {
        write_report(path, &report)?;
    }
    Ok(())
}

fn run_serve(args: &ServeArgs) -> Result<()> {
    let server = tylertoo_core::internal::serve::Server::bind(
        &args.archives,
        &args.host,
        args.port,
        &args.cors,
    )?;
    // The URL is the result, so `--quiet` keeps it.
    println!("Serving {} on {}", args.archives.len(), server.url());
    Ok(server.run(|| true)?)
}

/// Run `tylertoo stats`: per-zoom tile-weight report over a PMTiles archive
/// (issue #552). Thin facade over `tylertoo_core::internal::stats::compute_stats`,
/// which does all the work off `ArchiveIndex` (header + directories only).
fn run_stats(args: StatsArgs) -> Result<()> {
    use tylertoo_core::internal::archive_index::ArchiveIndex;
    use tylertoo_core::internal::stats::compute_stats;

    let archive = ArchiveIndex::open(&args.archive).map_err(|e| {
        // `ArchiveIndex` reports read failures as "Failed to read PMTiles:
        // ..."; for a file that is not an archive at all, say so plainly. A
        // Parquet file may carry one baked in, and the error says why not.
        let magic = std::fs::File::open(&args.archive).and_then(|mut f| {
            let mut magic = [0u8; 7];
            std::io::Read::read_exact(&mut f, &mut magic).map(|()| magic)
        });
        let parquet = magic.as_ref().is_ok_and(|m| m[..4] == *b"PAR1");
        let not_pmtiles = magic.map_or(args.archive.is_file(), |m| m != *b"PMTiles");
        if parquet {
            anyhow::anyhow!(
                "{} is not a PMTiles v3 archive: {e}",
                args.archive.display()
            )
        } else if not_pmtiles {
            anyhow::anyhow!(
                "{} is not a PMTiles v3 archive (missing the PMTiles magic): {e}",
                args.archive.display()
            )
        } else {
            anyhow::anyhow!("could not open {}: {e}", args.archive.display())
        }
    })?;
    let report = compute_stats(&archive, args.largest, args.layers)
        .map_err(|e| anyhow::anyhow!("stats failed for {}: {e}", args.archive.display()))?;

    if args.json {
        let json = serde_json::to_string_pretty(&report)
            .map_err(|e| anyhow::anyhow!("serialize stats report: {e}"))?;
        println!("{json}");
        return Ok(());
    }

    print_stats_table(&report);
    Ok(())
}

/// Right-align every column of a table to its widest cell (header included),
/// two spaces between columns.
fn render_table(headers: &[&str], rows: &[Vec<String>]) -> String {
    let mut widths: Vec<usize> = headers.iter().map(|h| h.len()).collect();
    for row in rows {
        for (i, cell) in row.iter().enumerate() {
            widths[i] = widths[i].max(cell.len());
        }
    }
    let render_row = |cells: &[String]| -> String {
        cells
            .iter()
            .enumerate()
            .map(|(i, c)| format!("{c:>width$}", width = widths[i]))
            .collect::<Vec<_>>()
            .join("  ")
    };
    let header_cells: Vec<String> = headers.iter().map(|h| h.to_string()).collect();
    let mut lines = vec![render_row(&header_cells)];
    lines.extend(rows.iter().map(|row| render_row(row)));
    lines.join("\n")
}

/// The human-readable form of a [`tylertoo_core::internal::stats::StatsReport`]: the
/// per-zoom table the issue asked for, followed by the largest tiles (when
/// any were requested).
fn print_stats_table(report: &tylertoo_core::internal::stats::StatsReport) {
    if report.per_zoom.is_empty() {
        println!("(archive holds no tiles)");
        return;
    }

    let rows: Vec<Vec<String>> = report
        .per_zoom
        .iter()
        .map(|z| {
            vec![
                z.z.to_string(),
                format_number(z.tile_count),
                format_number(z.total_bytes),
                format_number(z.mean_bytes),
                format_number(z.p50_bytes),
                format_number(z.p99_bytes),
                format_number(z.max_bytes),
            ]
        })
        .collect();
    println!(
        "{}",
        render_table(&["z", "tiles", "total", "mean", "p50", "p99", "max"], &rows)
    );

    if !report.largest.is_empty() {
        println!("\nLargest {} tile(s):", report.largest.len());
        let largest_rows: Vec<Vec<String>> = report
            .largest
            .iter()
            .map(|t| {
                vec![
                    t.z.to_string(),
                    t.x.to_string(),
                    t.y.to_string(),
                    format_number(t.bytes),
                ]
            })
            .collect();
        println!("{}", render_table(&["z", "x", "y", "bytes"], &largest_rows));
    }

    if let Some(per_layer) = &report.per_layer {
        let rows: Vec<Vec<String>> = per_layer
            .iter()
            .map(|l| {
                let types = l
                    .geometry_types
                    .iter()
                    .map(|(t, n)| format!("{t}:{n}"))
                    .collect::<Vec<_>>()
                    .join(",");
                vec![
                    l.z.to_string(),
                    l.layer.clone(),
                    format_number(l.feature_count),
                    format_number(l.bytes),
                    types,
                ]
            })
            .collect();
        println!("\nPer layer:");
        println!(
            "{}",
            render_table(&["z", "layer", "features", "bytes", "geometry"], &rows)
        );
    }
}

/// Format a number with thousands separators. A `String`, not the
/// `HumanCount` itself, so the `{:>10}`-style padding at call sites applies
/// (`HumanCount`'s `Display` ignores width).
fn format_number(n: u64) -> String {
    HumanCount(n).to_string()
}

#[cfg(test)]
mod tests {
    // Foreign tools may be named when comparing their controls with ours.
    const FOREIGN_FLAGS: &[&str] = &[
        "buffer",
        "coalesce-densest-as-needed",
        "layer-by-column",
        "use-attribute-for-id",
        "no-default-features",
    ];
    // Publication, plumbing, and fleet orchestration belong to their references.
    const UNTUNED_FLAGS: &[&str] = &[
        "help",
        "version",
        "quiet",
        "verbose",
        "name",
        "description",
        "attribution",
        "report",
        "force",
        "files-from",
        "shard",
        "shard-plan",
        "shards",
        "pivot",
        "shard-dir",
        "shard-prepare",
        "plan-only",
        "tile-range",
        "zoom-ceiling",
        "preset",
    ];

    /// Split the literal shell examples without executing a shell. Reject
    /// substitutions so examples stay self-contained and safe to validate.
    fn tuning_shell_words(line: &str) -> Vec<String> {
        let mut words = Vec::new();
        let mut word = String::new();
        let mut quote = None;
        let mut escape = false;
        for c in line.chars() {
            assert!(!matches!(c, '$' | '`'), "nonliteral example: {line}");
            if escape {
                word.push(c);
                escape = false;
            } else if c == '\\' && quote != Some('\'') {
                escape = true;
            } else if quote == Some(c) {
                quote = None;
            } else if quote.is_none() && matches!(c, '\'' | '"') {
                quote = Some(c);
            } else if quote.is_none() && c.is_whitespace() {
                if !word.is_empty() {
                    words.push(std::mem::take(&mut word));
                }
            } else {
                word.push(c);
            }
        }
        assert!(quote.is_none() && !escape, "unfinished shell word: {line}");
        if !word.is_empty() {
            words.push(word);
        }
        words
    }

    #[test]
    fn tuning_page_follows_the_cli() {
        let page = include_str!("../../../docs/reference/tuning.md");
        let mut root = Cli::command();
        root.build();
        let mut known = Vec::new();
        walk_commands(&root, &mut |command| {
            for arg in command.get_arguments() {
                known.extend(arg.get_long().map(str::to_owned));
                known.extend(
                    arg.get_all_aliases()
                        .unwrap_or_default()
                        .into_iter()
                        .map(str::to_owned),
                );
            }
        });
        // Rules 1 and 2: spellings and coverage follow clap.
        let mentioned: Vec<_> = named_flags(page).collect();
        for flag in &mentioned {
            assert!(
                known.iter().any(|s| s == flag) || FOREIGN_FLAGS.contains(flag),
                "unknown --{flag}"
            );
        }
        for name in ["tiles", "overview", "export-pmtiles", "pyramid"] {
            for arg in root
                .find_subcommand(name)
                .unwrap()
                .get_arguments()
                .filter(|a| !a.is_hide_set())
            {
                if let Some(flag) = arg.get_long() {
                    assert!(
                        mentioned.contains(&flag) || UNTUNED_FLAGS.contains(&flag),
                        "mention --{flag} in docs/reference/tuning.md or add it to UNTUNED_FLAGS"
                    );
                }
            }
        }
        let lower = page.to_lowercase();
        // Rule 3: no default table or numeric default statement.
        for line in lower.lines() {
            assert!(
                !line.split('|').any(|cell| cell.trim() == "default"),
                "default table: {line}"
            );
            for rest in line.split("default").skip(1) {
                let rest = rest.trim_start();
                let rest = rest
                    .strip_prefix("is ")
                    .or_else(|| rest.strip_prefix("of "))
                    .unwrap_or(rest);
                assert!(
                    !rest.starts_with(|c: char| c.is_ascii_digit()),
                    "numeric default: {line}"
                );
                if line.contains("(default") {
                    assert!(
                        !rest
                            .split(')')
                            .next()
                            .unwrap()
                            .contains(|c: char| c.is_ascii_digit()),
                        "numeric default: {line}"
                    );
                }
            }
        }
        // Rules 4 and 5: no measurements in prose, or issue citations anywhere.
        let mut fence = None;
        let mut bench = false;
        for line in page.lines() {
            if line.contains("<!-- bench:") {
                bench = true;
            }
            if line.contains("<!-- /bench") {
                bench = false;
            }
            for rest in line.split('#').skip(1) {
                let digits = rest.chars().take_while(char::is_ascii_digit).count();
                assert!(
                    digits == 0 || rest[digits..].starts_with('-'),
                    "issue citation: {line}"
                );
            }
            if let Some(lang) = line.strip_prefix("```") {
                fence = if fence.is_some() {
                    None
                } else {
                    Some(lang.trim())
                };
                continue;
            }
            if fence.is_none() && !bench {
                for (i, c) in line.char_indices().filter(|(_, c)| c.is_ascii_digit()) {
                    let tail = &line[i + c.len_utf8()..];
                    assert!(
                        !["s", "ms", "MB", "GB", "MiB", "GiB", "%", "×", "x"]
                            .iter()
                            .any(|u| tail.starts_with(u)),
                        "measurement: {line}"
                    );
                }
            }
            // Rule 7: parse commands, then invoke the same pre-I/O owner as dispatch.
            if fence == Some("bash") && line.trim_start().starts_with("tylertoo ") {
                let cli = Cli::try_parse_from(tuning_shell_words(line))
                    .unwrap_or_else(|e| panic!("{line}: {e}"));
                match cli.command {
                    Command::Tiles(args) => {
                        tiles_options(&args).unwrap().validate().unwrap();
                    }
                    Command::Overview(args) => {
                        overview_options(&args).unwrap().validate().unwrap();
                    }
                    Command::ExportPmtiles(args) => {
                        export_options(&args).unwrap().validate().unwrap();
                    }
                    _ => panic!("add pre-I/O validation for example: {line}"),
                }
            }
        }
        // Rule 6: Python spellings follow the core keyword registry.
        let keys: std::collections::BTreeSet<_> =
            ["convert", "overview", "export_pmtiles", "pyramid"]
                .into_iter()
                .flat_map(|name| {
                    tylertoo_core::internal::overview::config::keywords::command_defaults(name)
                        .into_iter()
                        .map(|(key, _)| key)
                })
                .collect();
        for (i, token) in page.split('`').enumerate().filter(|(i, _)| i % 2 == 1) {
            let prefix = page.split('`').take(i).collect::<Vec<_>>().join("`");
            if !token.starts_with('-') && (token.ends_with('=') || prefix.ends_with("Python ")) {
                let key = token.trim_end_matches('=');
                assert!(keys.contains(key), "unknown Python keyword: {key}");
            }
        }
    }
    use super::*;

    fn help_texts(command: &clap::Command) -> Vec<String> {
        command
            .get_arguments()
            .flat_map(|arg| [arg.get_help(), arg.get_long_help()])
            .chain([command.get_about(), command.get_long_about()])
            .flatten()
            .map(ToString::to_string)
            .collect()
    }

    fn has_measurement(text: &str) -> bool {
        text.char_indices().any(|(index, c)| {
            if !c.is_ascii_digit() {
                return false;
            }
            let rest = text[index..]
                .trim_start_matches(|c: char| c.is_ascii_digit() || c == '.')
                .trim_start();
            ["%", "×", "x ", "ms", "min", "s"].iter().any(|unit| {
                rest.strip_prefix(unit).is_some_and(|after| {
                    matches!(*unit, "%" | "×" | "x ")
                        || after.chars().next().is_none_or(|c| !c.is_alphanumeric())
                })
            })
        })
    }

    #[test]
    fn help_states_no_measurements() {
        assert!(has_measurement("costs 5-7% more"));
        assert!(has_measurement("takes 1.5x longer"));
        assert!(has_measurement("takes 10 ms"));
        assert!(!has_measurement("limit 1024 bytes"));
        let mut failures = Vec::new();
        walk_commands(&Cli::command(), &mut |command| {
            for text in help_texts(command) {
                if has_measurement(&text) {
                    failures.push(format!("{}: {text}", command.get_name()));
                }
            }
        });
        assert!(failures.is_empty(), "measured claims: {failures:#?}");
    }

    fn named_flags(text: &str) -> impl Iterator<Item = &str> {
        text.split("--")
            .skip(1)
            .map(|rest| {
                rest.split(|c: char| !c.is_ascii_alphanumeric() && c != '-')
                    .next()
                    .unwrap()
            })
            .filter(|flag| flag.starts_with(|c: char| c.is_ascii_alphanumeric()))
    }

    #[test]
    fn pass1_memory_message_flags_exist_on_tiles_and_overview() {
        let mut root = Cli::command();
        root.build();
        for message in tylertoo_core::internal::pass1_memory_messages_for_docs() {
            let flags: Vec<_> = named_flags(&message).collect();
            for required in [
                "memory-limit",
                "plan",
                "coalesce-max-level-rows",
                "no-coalesce-lines",
            ] {
                assert!(flags.contains(&required), "missing --{required}: {message}");
            }
            for name in ["tiles", "overview"] {
                let command = root.find_subcommand(name).unwrap();
                for flag in &flags {
                    assert!(
                        command
                            .get_arguments()
                            .any(|arg| arg.get_long() == Some(*flag)),
                        "{name} has no --{flag}: {message}"
                    );
                }
            }
        }
    }

    #[test]
    fn tile_memory_message_flags_exist_on_tiles_and_overview() {
        let message = tylertoo_core::internal::overview::export::tile_memory_message_for_docs();
        let mut root = Cli::command();
        root.build();
        for name in ["tiles", "overview"] {
            let command = root.find_subcommand(name).unwrap();
            for flag in named_flags(&message).chain(named_flags(
                tylertoo_core::internal::diagnostics::EMPTY_LEVEL_ADVICE,
            )) {
                // The export-only partition control cannot fix this failure;
                // the diagnostic should focus on remedies available to both.
                assert!(
                    command.get_arguments().any(|a| a.get_long() == Some(flag)),
                    "{name}: --{flag}"
                );
            }
        }
    }

    #[test]
    fn read_batch_help_range_matches_validation() {
        use tylertoo_core::internal::overview::convert::{
            READ_BATCH_SIZE_MAX, READ_BATCH_SIZE_MIN, READ_WORKERS_MAX,
        };
        let root = Cli::command();
        let help = root
            .find_subcommand("tiles")
            .unwrap()
            .get_arguments()
            .find(|a| a.get_long() == Some("read-batch-size"))
            .unwrap()
            .get_help()
            .unwrap()
            .to_string();
        let range = help
            .split("range ")
            .nth(1)
            .expect("missing range")
            .split_whitespace()
            .next()
            .unwrap();
        let numbers: Vec<usize> = range
            .trim_end_matches('.')
            .split("..=")
            .map(|n| n.parse().unwrap())
            .collect();
        assert_eq!(numbers, [READ_BATCH_SIZE_MIN, READ_BATCH_SIZE_MAX]);
        let help = root
            .find_subcommand("tiles")
            .unwrap()
            .get_arguments()
            .find(|a| a.get_long() == Some("read-workers"))
            .unwrap()
            .get_help()
            .unwrap()
            .to_string();
        let cap: usize = help
            .split("up to ")
            .nth(1)
            .unwrap()
            .split('.')
            .next()
            .unwrap()
            .parse()
            .unwrap();
        assert_eq!(cap, READ_WORKERS_MAX);
        let message =
            tylertoo_core::internal::overview::convert::InvalidOption::ReadBatchSize.to_string();
        let numbers: Vec<usize> = message
            .split(|c: char| !c.is_ascii_digit())
            .filter(|s| !s.is_empty())
            .map(|s| s.parse().unwrap())
            .collect();
        assert_eq!(numbers, [READ_BATCH_SIZE_MIN, READ_BATCH_SIZE_MAX]);
    }

    #[test]
    fn shard_plan_help_explains_unplaced_rows_and_empty_ranges() {
        let mut root = Cli::command();
        root.build();
        let help = root
            .find_subcommand_mut("shard-plan")
            .unwrap()
            .render_long_help()
            .to_string();
        for remedy in [
            "gpio sort hilbert --add-bbox",
            "empty",
            "--shards",
            "--pivot",
        ] {
            assert!(help.contains(remedy), "missing {remedy}: {help}");
        }
    }

    #[cfg(feature = "gen-docs")]
    #[test]
    fn reference_has_option_row_anchors() {
        let text = gen_reference_markdown();
        for anchor in ["option-point-thinning", "option-max-zoom", "option-band"] {
            assert!(
                text.contains(&format!("<a id=\"{anchor}\"></a>")),
                "missing {anchor}"
            );
        }
    }

    #[test]
    fn every_flag_named_in_help_exists() {
        let mut root = Cli::command();
        root.build();
        let mut failures = Vec::new();
        walk_commands(&root, &mut |command| {
            for text in help_texts(command) {
                let allowed: Vec<_> = std::iter::once(command)
                    .chain(root.get_subcommands().filter(|sibling| {
                        text.contains(&format!("`{}", sibling.get_name()))
                            || text.contains(&format!("tylertoo {}", sibling.get_name()))
                    }))
                    .flat_map(|cmd| cmd.get_arguments())
                    .flat_map(|arg| {
                        arg.get_long()
                            .into_iter()
                            .chain(arg.get_all_aliases().unwrap_or_default())
                            .collect::<Vec<_>>()
                    })
                    .collect();
                // External tippecanoe spellings, only when named explicitly.
                const TIPPECANOE: &[&str] = &["generate-variable-depth-tile-pyramid"];
                for flag in named_flags(&text) {
                    if !allowed.contains(&flag)
                        && !(text.contains("gpio sort hilbert") && flag == "add-bbox")
                        && !(text.contains("tippecanoe") && TIPPECANOE.contains(&flag))
                    {
                        failures.push(format!("{}: --{flag} in {text}", command.get_name()));
                    }
                }
            }
        });
        assert!(failures.is_empty(), "unknown help flags: {failures:#?}");
    }

    #[test]
    fn server_help_response_limit_matches_owner() {
        let command = Cli::command();
        let text = command
            .find_subcommand("serve")
            .unwrap()
            .get_long_about()
            .unwrap()
            .to_string();
        let rendered: usize = text
            .split("At most ")
            .nth(1)
            .unwrap()
            .split_whitespace()
            .next()
            .unwrap()
            .parse()
            .unwrap();
        assert_eq!(rendered, tylertoo_core::internal::serve::MAX_RESPONSES);
    }

    fn walk_commands(command: &clap::Command, visit: &mut impl FnMut(&clap::Command)) {
        visit(command);
        for child in command.get_subcommands() {
            walk_commands(child, visit);
        }
    }

    #[test]
    fn no_option_hides_its_default() {
        let mut hidden = std::collections::BTreeSet::new();
        walk_commands(&Cli::command(), &mut |command| {
            for arg in command.get_arguments() {
                if arg.is_hide_default_value_set() {
                    hidden.insert(arg.get_id().to_string());
                }
            }
        });
        assert!(hidden.is_empty(), "hidden defaults: {hidden:?}");
    }
    use tylertoo_core::internal::overview::config::cli::resolve_level_plan;
    use tylertoo_core::internal::overview::config::cli::{
        parse_in_flight_batches, parse_partition_wave, parse_read_workers, parse_size_bytes,
        parse_size_cap,
    };
    use tylertoo_core::internal::overview::config::cli::{parse_suffixed_size, SizeParseError};
    use tylertoo_core::internal::overview::config::SizeCap;
    use tylertoo_core::internal::overview::export::ExportOptions;
    use tylertoo_core::internal::overview::export::FeatureOrder;

    /// #498: a sharded `tiles` job names the slice of the tile space it
    /// owns before any work, so a fleet's logs say what each task was for.
    #[test]
    fn a_shard_job_logs_the_zooms_it_owns() {
        use std::sync::Mutex;
        static LINES: Mutex<Vec<String>> = Mutex::new(Vec::new());
        struct Capture;
        impl log::Log for Capture {
            fn enabled(&self, _: &log::Metadata<'_>) -> bool {
                true
            }
            fn log(&self, record: &log::Record<'_>) {
                LINES.lock().unwrap().push(record.args().to_string());
            }
            fn flush(&self) {}
        }
        // Process-global: under a shared `cargo test` process another test
        // may own the logger, and only nextest's own process can check.
        if log::set_logger(&Capture).is_err() {
            return;
        }
        log::set_max_level(log::LevelFilter::Info);
        let plan: tylertoo_core::internal::shard::ShardPlan =
            serde_json::from_value(serde_json::json!({
                "format": "tylertoo-shard-plan",
                "version": 1,
                "pivot_zoom": 6,
                "ranges": [],
                "inputs": [],
                "estimated_rows_total": 0,
                "unplaced_rows": 0,
            }))
            .unwrap();
        let job = ShardJob {
            role: tylertoo_core::internal::shard::ShardRole::Coarse,
            range: None,
            pivot: 6,
            cut_digest: plan.cut_digest_hex(),
            plan,
            plan_path: PathBuf::from("shards.json"),
        };
        log_shard_job(&job, 2, MaxZoom::Fixed(10));
        assert_eq!(
            *LINES.lock().unwrap(),
            ["[tiles] shard job coarse: zooms z2..=z5"]
        );
    }

    #[cfg(feature = "gen-docs")]
    #[test]
    fn generated_reference_matches_committed_documentation() {
        assert!(
            gen_reference_markdown() == include_str!("../../../docs/reference/cli.md"),
            "regenerate docs/reference/cli.md with the gen-reference-docs command"
        );
    }

    #[test]
    fn usage_errors_retain_their_classification_through_context() {
        use tylertoo_core::internal::overview::convert::ConvertError;
        use tylertoo_core::internal::overview::export::ExportError;
        use tylertoo_core::internal::overview::tiles::TilesError;
        use tylertoo_core::internal::pyramid::PyramidError;

        let config_error = || config::ConfigError::CollapseConflict;
        for error in [
            anyhow::Error::new(config_error()),
            step_failed(
                "overview conversion",
                ConvertError::AccumulateWithoutCluster,
            ),
            step_failed("export", ExportError::Config(config_error())),
            anyhow::Error::new(TilesError::Convert(ConvertError::AccumulateWithoutCluster)),
            anyhow::Error::new(TilesError::Export(ExportError::Config(config_error()))),
            step_failed(
                "pyramid build",
                PyramidError::InvalidConfig(tylertoo_core::InvalidConfigError::BandConvertOptions(
                    Box::new(ConvertError::AccumulateWithoutCluster),
                )),
            ),
        ] {
            assert_eq!(exit_status(error_kind(&error)), 2, "{error:#}");
            assert!(!error.to_string().contains("failed:"), "{error}");
            let error = error.context("outer context").context("caller");
            assert_eq!(exit_status(error_kind(&error)), 2, "{error:#}");
        }
        // #438: a refused option inside a band's convert is still one; the
        // message names the band.
        let band = step_failed(
            "pyramid build",
            PyramidError::band_convert("a", ConvertError::AccumulateWithoutCluster),
        );
        assert_eq!(exit_status(error_kind(&band)), 2, "{band:#}");
        assert!(!band.to_string().contains("pyramid build failed"), "{band}");
        for error in [
            anyhow::anyhow!("untyped run failure"),
            anyhow::Error::new(ExportError::Io(std::io::Error::other("disk full"))),
            anyhow::Error::new(tylertoo_core::Error::Io(std::io::Error::other("disk full"))),
        ] {
            assert_eq!(exit_status(error_kind(&error.context("caller"))), 1);
        }
    }

    /// #438: every kind core gives an error maps to one exit status.
    #[test]
    fn exit_status_follows_the_error_kind() {
        use tylertoo_core::internal::pyramid::PyramidError;

        // Core classifies its own errors (e.g. `BudgetExceeded` is Resource);
        // this table checks the CLI's kind -> status map.
        assert_eq!(exit_status(Some(ErrorKind::Resource)), 1);
        let table: [(anyhow::Error, Option<ErrorKind>, u8); 4] = [
            (
                anyhow::Error::new(config::ConfigError::CollapseConflict),
                Some(ErrorKind::Usage),
                2,
            ),
            (
                anyhow::Error::new(PyramidError::BandMismatch("empty band".into())),
                Some(ErrorKind::Input),
                1,
            ),
            (
                anyhow::Error::new(tylertoo_core::Error::Io(std::io::Error::other("disk"))),
                Some(ErrorKind::Runtime),
                1,
            ),
            (anyhow::anyhow!("untyped"), None, 1),
        ];
        for (error, kind, status) in table {
            assert_eq!(error_kind(&error), kind, "{error:#}");
            assert_eq!(exit_status(kind), status, "{error:#}");
        }
    }

    #[test]
    fn shard_jobs_retain_the_bound_plan_and_role() {
        use tylertoo_core::internal::input_set::ConvertSource;
        use tylertoo_core::internal::shard::{ShardPlan, ShardRole};

        let input = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../tests/fixtures/streaming/sharding-grid.parquet");
        let source = ConvertSource::resolve_path(&input).unwrap();
        let plan = ShardPlan::compute(&source, 3, 2).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("shards.json");
        plan.save(&path).unwrap();
        assert!(resolve_shard_job(None, None, 6).unwrap().is_none());
        assert!(resolve_shard_job(None, Some(&path), 6).is_err());
        for (selector, role, range) in [
            ("coarse", ShardRole::Coarse, None),
            (
                "0/2",
                ShardRole::Shard {
                    index: 0,
                    shards: 2,
                },
                Some((plan.ranges[0].lo, plan.ranges[0].hi)),
            ),
        ] {
            let job = resolve_shard_job(Some(selector), Some(&path), 6)
                .unwrap()
                .expect("a requested shard must not become an unsharded run");
            assert_eq!(job.role, role);
            assert_eq!(job.pivot, 3);
            assert_eq!(job.range.map(|r| (r.lo(), r.hi())), range);
            assert_eq!(job.cut_digest, plan.cut_digest_hex());
            assert_eq!(job.plan.cut_digest_hex(), plan.cut_digest_hex());
        }
        assert!(resolve_shard_job(Some("0/2"), Some(&path), 2).is_err());
    }

    /// Every subcommand clap knows is left alone by the bare-form rewrite.
    #[test]
    fn bare_form_rewrite_leaves_every_subcommand_alone() {
        let mut names: Vec<String> = Cli::command()
            .get_subcommands()
            .map(|c| c.get_name().to_string())
            .collect();
        names.extend(
            [
                "tiles",
                "overview",
                "validate",
                "export-pmtiles",
                "decode",
                "stats",
                "pyramid",
                "merge",
                "shard-plan",
                "gen-reference-docs",
                "help",
            ]
            .map(String::from),
        );
        for name in names {
            let argv: Vec<std::ffi::OsString> = ["tylertoo", name.as_str(), "a.parquet"]
                .map(Into::into)
                .to_vec();
            assert_eq!(rewrite_bare_args(argv.clone()), argv, "{name}");
        }
        let bare: Vec<std::ffi::OsString> = ["tylertoo", "in.parquet", "out.pmtiles"]
            .map(Into::into)
            .to_vec();
        assert_eq!(rewrite_bare_args(bare)[1], "tiles");
    }

    #[test]
    fn format_number_groups_thousands() {
        assert_eq!(format_number(0), "0");
        assert_eq!(format_number(999), "999");
        assert_eq!(format_number(1_000), "1,000");
        assert_eq!(format_number(1_234_567), "1,234,567");
        assert_eq!(format_number(u64::MAX), "18,446,744,073,709,551,615");
        assert_eq!(format!("{:>8}", format_number(1_000)), "   1,000");
    }

    /// clap's own consistency checks over the whole command tree (conflict
    /// targets that exist, unique short flags, ...), which otherwise run
    /// only when a debug build happens to parse the offending subcommand.
    #[test]
    fn cli_definition_is_consistent() {
        Cli::command().debug_assert();
    }

    /// #452: `-q/--quiet` is global: accepted before or after any
    /// subcommand.
    #[test]
    fn quiet_is_accepted_on_either_side_of_any_subcommand() {
        for args in [
            &["tylertoo", "-q", "stats", "a.pmtiles"][..],
            &["tylertoo", "stats", "a.pmtiles", "--quiet"],
            &[
                "tylertoo",
                "merge",
                "-q",
                "out.pmtiles",
                "a.pmtiles",
                "b.pmtiles",
            ],
        ] {
            let cli = Cli::try_parse_from(args).unwrap_or_else(|e| panic!("{args:?}: {e}"));
            assert!(cli.quiet, "{args:?}");
        }
        assert!(
            !Cli::try_parse_from(["tylertoo", "stats", "a.pmtiles"])
                .unwrap()
                .quiet
        );
    }

    // --- single-file-only rejections (v0.7 PR-C) -----------------------------

    /// `validate`/`decode`/`export-pmtiles` are single-file only: a
    /// directory, glob, or remote-prefix input must fail with a one-line
    /// error naming the subcommand and pointing at `overview`/`tiles`,
    /// not an obscure I/O or parquet error.
    #[test]
    fn single_file_subcommands_reject_multi_inputs() {
        let dir = tempfile::tempdir().unwrap();

        // Directory input.
        let err = require_single_local_file(dir.path(), "validate")
            .unwrap_err()
            .to_string();
        assert!(err.contains("validate"), "names the subcommand: {err}");
        assert!(err.contains("single"), "says single-file only: {err}");
        assert!(
            err.contains("overview") && err.contains("tiles"),
            "points at the multi-partition subcommands: {err}"
        );

        // Remote prefix (trailing slash).
        let err =
            require_single_local_file(std::path::Path::new("s3://bucket/set/"), "export-pmtiles")
                .unwrap_err()
                .to_string();
        assert!(err.contains("export-pmtiles"), "{err}");
        assert!(err.contains("overview") && err.contains("tiles"), "{err}");

        // Glob pattern.
        let err = require_single_local_file(std::path::Path::new("/data/*.parquet"), "decode")
            .unwrap_err()
            .to_string();
        assert!(err.contains("decode"), "{err}");
        assert!(err.contains("overview") && err.contains("tiles"), "{err}");

        // A plain (single) local file passes.
        let f = dir.path().join("x.parquet");
        std::fs::write(&f, b"x").unwrap();
        assert!(require_single_local_file(&f, "validate").is_ok());
        // Nonexistent single file also passes (open reports the io error).
        assert!(require_single_local_file(
            std::path::Path::new("/no/such/file.parquet"),
            "validate"
        )
        .is_ok());

        // A single remote object gets the download-first pointer.
        let err =
            require_single_local_file(std::path::Path::new("s3://bucket/file.parquet"), "validate")
                .unwrap_err()
                .to_string();
        assert!(err.contains("remote"), "{err}");
        assert!(err.contains("aws s3 cp"), "{err}");
    }

    // --- --files-from (v0.7 multi-partition) ---------------------------------

    /// `--files-from` parses on BOTH subcommands; the single positional is
    /// the OUTPUT (clap slots it into the INPUT position; `resolve_io` swaps).
    #[test]
    fn files_from_parses_on_both_subcommands() {
        let cli =
            Cli::try_parse_from(["tylertoo", "tiles", "--files-from", "m.txt", "out.pmtiles"])
                .expect("tiles --files-from should parse");
        let Command::Tiles(a) = cli.command else {
            panic!("expected tiles");
        };
        let (spec, out) = resolve_io(a.input, a.output, a.files_from).unwrap();
        assert!(matches!(spec, InputSpec::Manifest(ref m) if m == &PathBuf::from("m.txt")));
        assert_eq!(out, PathBuf::from("out.pmtiles"));

        let cli = Cli::try_parse_from([
            "tylertoo",
            "overview",
            "--files-from",
            "m.txt",
            "out.parquet",
        ])
        .expect("overview --files-from should parse");
        let Command::Overview(a) = cli.command else {
            panic!("expected overview");
        };
        let (spec, out) = resolve_io(a.input, a.output, a.files_from).unwrap();
        assert!(matches!(spec, InputSpec::Manifest(_)));
        assert_eq!(out, PathBuf::from("out.parquet"));
    }

    /// `--files-from` conflicts with a positional INPUT; INPUT stays
    /// required without it; OUTPUT is still required with it.
    #[test]
    fn files_from_conflicts_with_positional_input() {
        let cli = Cli::try_parse_from([
            "tylertoo",
            "overview",
            "--files-from",
            "m.txt",
            "in.parquet",
            "out.parquet",
        ])
        .expect("clap accepts; resolve_io rejects");
        let Command::Overview(a) = cli.command else {
            panic!("expected overview");
        };
        let err = resolve_io(a.input, a.output, a.files_from).unwrap_err();
        assert!(
            err.to_string().contains("conflicts"),
            "conflict named: {err}"
        );

        // Without --files-from, INPUT/OUTPUT stay clap-required.
        assert!(Cli::try_parse_from(["tylertoo", "overview"]).is_err());
        assert!(Cli::try_parse_from(["tylertoo", "tiles", "only-one"]).is_err());

        // With --files-from but no positional at all: OUTPUT is missing.
        let cli = Cli::try_parse_from(["tylertoo", "tiles", "--files-from", "m.txt"])
            .expect("parses; resolve_io names the missing OUTPUT");
        let Command::Tiles(a) = cli.command else {
            panic!("expected tiles");
        };
        let err = resolve_io(a.input, a.output, a.files_from).unwrap_err();
        assert!(err.to_string().contains("OUTPUT"), "names OUTPUT: {err}");
    }

    fn parse_command(base: &[&str], flags: &[&str]) -> Command {
        let mut argv = base.to_vec();
        argv.extend_from_slice(flags);
        Cli::try_parse_from(argv)
            .expect("command args should parse")
            .command
    }

    #[test]
    fn command_profile_covers_profile_commands() {
        let profiled: &[&[&str]] = &[
            &["tylertoo", "tiles", "in.parquet", "out.pmtiles"],
            &["tylertoo", "overview", "in.parquet", "out.parquet"],
            &["tylertoo", "export-pmtiles", "in.parquet", "out.pmtiles"],
            &[
                "tylertoo",
                "pyramid",
                "out.pmtiles",
                "--band",
                "0-5:in.parquet",
            ],
        ];
        for base in profiled {
            let command = parse_command(base, &["--profile", "bounded", "--memory-limit", "1G"]);
            assert_eq!(
                command_profile(&command),
                Some((MemoryProfile::Bounded, Some(1 << 30))),
                "{base:?}"
            );
        }

        let unprofiled: &[&[&str]] = &[
            &["tylertoo", "merge", "out.pmtiles", "a.pmtiles", "b.pmtiles"],
            &["tylertoo", "serve", "a.pmtiles"],
        ];
        for base in unprofiled {
            let command = parse_command(base, &[]);
            assert_eq!(command_profile(&command), None, "{base:?}");
        }
    }

    /// Parse a `tiles` invocation and return its args (INPUT/OUTPUT are dummies).
    fn parse_tiles(flags: &[&str]) -> TilesArgs {
        match parse_command(&["tylertoo", "tiles", "in.parquet", "out.pmtiles"], flags) {
            Command::Tiles(a) => *a,
            other => panic!("expected tiles subcommand, got {other:?}"),
        }
    }

    /// Parse a `tiles --plan-only` invocation (no OUTPUT, as the run takes).
    fn parse_plan_only(flags: &[&str]) -> Result<TilesArgs, clap::Error> {
        let mut argv = vec![
            "tylertoo",
            "tiles",
            "in.parquet",
            "--save-plan",
            "p.plan",
            "--plan-only",
        ];
        argv.extend_from_slice(flags);
        Cli::try_parse_from(argv).map(|cli| match cli.command {
            Command::Tiles(a) => *a,
            other => panic!("expected tiles subcommand, got {other:?}"),
        })
    }

    /// What a plan-only command line ignores, through the real builder.
    fn ignored_export_options(args: &TilesArgs) -> Vec<&'static str> {
        plan_only_ignored(args, &tiles_options(args).expect("the options build"))
    }

    /// #600: every export-only flag parses alongside `--plan-only` and is
    /// named by core's list (plus the CLI's own two); nothing set, nothing
    /// named.
    #[test]
    fn plan_only_parses_and_names_every_export_only_flag() {
        let bare = parse_plan_only(&[]).expect("bare --plan-only parses");
        assert!(ignored_export_options(&bare).is_empty());

        for (argv, name) in [
            (&["--layer-name", "x"][..], "--layer-name"),
            (&["--max-tile-size", "1M"][..], "--max-tile-size"),
            (
                &["--no-simple-clip-fastpath"][..],
                "--no-simple-clip-fastpath",
            ),
            (&["--tile-buffer", "4"][..], "--tile-buffer"),
            (&["--partition-wave", "4"][..], "--partition-wave"),
            (&["--feature-order", "pop:desc"][..], "--feature-order"),
            (&["--feature-id", "id"][..], "--feature-id"),
            (&["--string-property", "id"][..], "--string-property"),
            (
                &["--property-min-zoom", "name:2"][..],
                "--property-min-zoom",
            ),
            (&["--report", "r.json"][..], "--report"),
            (&["--keep-overview", "o.parquet"][..], "--keep-overview"),
            (&["--tile-range", "21..40"][..], "--tile-range"),
            (&["--force"][..], "--force"),
        ] {
            let a = parse_plan_only(argv)
                .unwrap_or_else(|e| panic!("--plan-only with {argv:?} must parse: {e}"));
            assert_eq!(ignored_export_options(&a), vec![name], "{argv:?}");
        }

        // Several at once: one list, core's in --help order, then the CLI's.
        let a = parse_plan_only(&["--force", "--layer-name", "x", "--report", "r.json"]).unwrap();
        assert_eq!(
            ignored_export_options(&a),
            vec!["--layer-name", "--report", "--force"]
        );

        // The clap default IS export's default, so a bare run never names
        // --tile-buffer.
        assert_eq!(
            bare.export.tile_buffer,
            ExportOptions::default().tile_buffer
        );
        // Under --verbatim the caps' defaults are off, so the bare caps are
        // not "set" either.
        let a = parse_plan_only(&["--verbatim"]).unwrap();
        assert!(ignored_export_options(&a).is_empty());

        // A default typed explicitly is the same run as omitting it.
        let a = parse_plan_only(&[
            "--tile-buffer",
            "5",
            "--partition-wave",
            "auto",
            "--feature-order",
            "input",
        ])
        .unwrap();
        assert!(ignored_export_options(&a).is_empty());
    }

    /// #600 kept these hard errors: `--plan-only` still requires
    /// `--save-plan`, and `--tile-range` still conflicts with `--shard`.
    /// #779: they are core's rules now, not clap's, so the line parses and
    /// core refuses it (`tests/cli_suite/config_rules.rs` runs the binary).
    #[test]
    fn plan_only_contradictions_parse_and_are_refused_by_core() {
        let a = match Cli::try_parse_from(["tylertoo", "tiles", "in.parquet", "--plan-only"])
            .expect("parses: the rule is core's")
            .command
        {
            Command::Tiles(a) => *a,
            other => panic!("expected tiles subcommand, got {other:?}"),
        };
        let err = tiles_options(&a).unwrap().validate_plan_only().unwrap_err();
        assert!(
            matches!(
                err,
                tylertoo_core::internal::overview::tiles::TilesError::Config(
                    config::ConfigError::PlanOnlyWithoutSavePlan
                )
            ),
            "{err:?}"
        );

        parse_plan_only(&[
            "--shard",
            "coarse",
            "--shard-plan",
            "s.json",
            "--tile-range",
            "21..40",
        ])
        .expect("parses: core refuses it once the shard plan is read");
    }

    fn parse_export(flags: &[&str]) -> ExportPmtilesArgs {
        match parse_command(
            &["tylertoo", "export-pmtiles", "in.parquet", "out.pmtiles"],
            flags,
        ) {
            Command::ExportPmtiles(a) => *a,
            other => panic!("expected export-pmtiles subcommand, got {other:?}"),
        }
    }

    fn parse_pyramid(flags: &[&str]) -> PyramidArgs {
        match parse_command(
            &[
                "tylertoo",
                "pyramid",
                "out.pmtiles",
                "--band",
                "0-5:coarse.parquet",
            ],
            flags,
        ) {
            Command::Pyramid(a) => *a,
            other => panic!("expected pyramid subcommand, got {other:?}"),
        }
    }

    /// #374: `pyramid` takes the same `--feature-order` as `tiles` and
    /// `export-pmtiles`, once for the whole pyramid, and it has to reach
    /// `PyramidOptions::export` — the library already honours it per band,
    /// the CLI just never set it, so `ExportOptions::default()` always won.
    #[test]
    fn feature_order_flag_reaches_pyramid() {
        let column = |name: &str, descending| FeatureOrder::Column {
            name: name.to_string(),
            descending,
        };

        assert_eq!(parse_pyramid(&[]).export.feature_order, FeatureOrder::Input);
        assert_eq!(
            pyramid_options(&parse_pyramid(&[]))
                .unwrap()
                .export
                .feature_order,
            FeatureOrder::Input
        );

        assert_eq!(
            parse_pyramid(&["--feature-order", "level:desc"])
                .export
                .feature_order,
            column("level", true)
        );
        let opts = pyramid_options(&parse_pyramid(&["--feature-order", "level:desc"])).unwrap();
        assert_eq!(opts.export.feature_order, column("level", true));
        // The rest of the export options are untouched by the new knob, and
        // a band keeps every feature: neither cap is on (#761).
        assert_eq!(opts.export.tile_size_limit, None);
        assert_eq!(opts.export.compressed_tile_size_limit, None);
        assert_eq!(
            pyramid_options(&parse_pyramid(&["--feature-order", "level"]))
                .unwrap()
                .export
                .feature_order,
            column("level", false)
        );

        // Same parser as the other two commands: a bad direction is rejected
        // at parse time.
        let mut argv = vec![
            "tylertoo",
            "pyramid",
            "out.pmtiles",
            "--band",
            "0-5:a.parquet",
        ];
        argv.extend_from_slice(&["--feature-order", "level:dsc"]);
        assert!(Cli::try_parse_from(argv).is_err());
    }

    /// #361: the flag has to actually reach `ExportOptions` on both commands.
    /// `FromStr` coverage alone would pass with the flag wired to nothing.
    #[test]
    fn feature_order_flag_reaches_both_commands() {
        let column = |name: &str, descending| FeatureOrder::Column {
            name: name.to_string(),
            descending,
        };

        assert_eq!(parse_tiles(&[]).export.feature_order, FeatureOrder::Input);
        assert_eq!(parse_export(&[]).export.feature_order, FeatureOrder::Input);

        assert_eq!(
            parse_tiles(&["--feature-order", "level:desc"])
                .export
                .feature_order,
            column("level", true)
        );
        assert_eq!(
            parse_export(&["--feature-order", "level"])
                .export
                .feature_order,
            column("level", false)
        );

        // A bad direction is rejected at parse time rather than silently
        // sorting by a column that does not exist.
        let mut argv = vec!["tylertoo", "tiles", "in.parquet", "out.pmtiles"];
        argv.extend_from_slice(&["--feature-order", "level:dsc"]);
        assert!(Cli::try_parse_from(argv).is_err());
    }

    /// #443: the flag parses on both `tiles` and `export-pmtiles` (both
    /// copy it verbatim into `ExportOptions::feature_id`; the end-to-end
    /// behaviour is covered in `tests/cli_suite/tiles_facade.rs` and core's export
    /// tests).
    #[test]
    fn feature_id_flag_parses_on_both_commands() {
        assert_eq!(parse_tiles(&[]).export.feature_id, None);
        assert_eq!(parse_export(&[]).export.feature_id, None);

        assert_eq!(
            parse_tiles(&["--feature-id", "osm_id"]).export.feature_id,
            Some("osm_id".to_string())
        );
        assert_eq!(
            parse_export(&["--feature-id", "osm_id"]).export.feature_id,
            Some("osm_id".to_string())
        );
    }

    #[test]
    fn parse_size_bytes_accepts_suffixed_and_raw() {
        assert_eq!(parse_size_bytes("500K").unwrap(), 500 * 1024);
        assert_eq!(parse_size_bytes("1M").unwrap(), 1024 * 1024);
        // A plain integer is raw bytes — keeps pre-reconciliation invocations working.
        assert_eq!(parse_size_bytes("500000").unwrap(), 500_000);
        assert!(parse_size_bytes("banana").is_err());
    }

    /// #432: a size whose suffix multiplication overflows `usize` must be a
    /// parse error, not a wrapped (silently small) byte count. Before the
    /// fix `99999999999999999G` wrapped in release builds and was accepted.
    #[test]
    fn parse_size_bytes_rejects_overflow() {
        let ceiling = format!("must fit in {} bytes", usize::MAX);
        for s in [
            "99999999999999999G",
            "9223372036854775808K",
            "18446744073709551615M",
        ] {
            assert_eq!(parse_suffixed_size(s), Err(SizeParseError::Overflow), "{s}");
            // The public message (--max-tile-size / --tile-size-limit) names
            // the ceiling on this branch instead of hiding it behind the
            // generic format hint.
            let err = parse_size_bytes(s).expect_err(s);
            assert!(err.starts_with("Invalid size: "), "{s}: {err}");
            assert!(err.contains(&ceiling), "{s}: {err}");
        }
        // The largest representable value still parses.
        assert_eq!(
            parse_size_bytes(&usize::MAX.to_string()).unwrap(),
            usize::MAX
        );
    }

    /// The ceiling clause is for the overflow branch only: garbage gets the
    /// format hint, not a 20-digit number that has nothing to do with it.
    #[test]
    fn malformed_size_error_does_not_mention_the_ceiling() {
        for s in ["banana", "", "1.5G", "-1M", "G"] {
            assert_eq!(
                parse_suffixed_size(s),
                Err(SizeParseError::Malformed),
                "{s:?}"
            );
            let err = parse_size_bytes(s).expect_err(s);
            assert!(err.starts_with("Invalid size: "), "{s:?}: {err}");
            assert!(!err.contains("must fit in"), "{s:?}: {err}");
        }
    }

    #[test]
    fn parse_in_flight_batches_accepts_auto_and_positive() {
        // `auto` maps to the core-sized sentinel; case-insensitive.
        assert_eq!(
            parse_in_flight_batches("auto").unwrap(),
            tylertoo_core::internal::overview::convert::IN_FLIGHT_BATCHES_AUTO
        );
        assert_eq!(parse_in_flight_batches("AUTO").unwrap(), 0);
        // Explicit positive integers pass through.
        assert_eq!(parse_in_flight_batches("8").unwrap(), 8);
        // Numeric values pass to core validation, including the auto sentinel.
        assert_eq!(parse_read_workers("0").unwrap(), 0);
        assert!(parse_read_workers("banana").is_err());
        assert_eq!(
            parse_read_workers(&usize::MAX.to_string()).unwrap(),
            usize::MAX
        );
    }

    #[test]
    fn tiles_accepts_convert_tuning_flags() {
        // #249: every shared convert knob must be reachable on the one-shot command.
        let a = parse_tiles(&[
            "--polygon-visibility",
            "2.0",
            "--collapse",
            "--drop-rate",
            "1.3",
            "--profile",
            "bounded",
            "--cluster",
            "--no-coalesce-lines",
        ]);
        // `Some` rather than a bare 2.0: the knob records whether it was
        // given, so an explicit 2.0 is distinguishable from silence. That is
        // what lets --verbatim supply a different default without clobbering
        // an override.
        assert_eq!(a.tuning.assign.polygon_visibility, 2.0);
        assert!(a.tuning.syntax.collapse);
        assert_eq!(a.tuning.density.drop_rate, 1.3);
        assert_eq!(a.tuning.profile, MemoryProfile::Bounded);
        assert!(a.tuning.cluster);
        assert!(!a.tuning.coalesce_lines);
    }

    // --- #314 ergonomic one-step: --keep-overview + intermediate location ----

    /// `--keep-overview` parses to a path on `tiles` and defaults to off.
    #[test]
    fn tiles_keep_overview_flag_parses() {
        assert!(parse_tiles(&[]).keep_overview.is_none());
        let a = parse_tiles(&["--keep-overview", "ov.parquet"]);
        assert_eq!(a.keep_overview, Some(PathBuf::from("ov.parquet")));
    }

    /// `--temp-compression` defaults to `lz4` and reaches the tiles options,
    /// which hand it to the intermediate's writer.
    #[test]
    fn tiles_temp_compression_flag_parses() {
        use tylertoo_core::OverviewCodec;
        let codec = |flags: &[&str]| tiles_options(&parse_tiles(flags)).unwrap().temp_compression;
        assert_eq!(codec(&[]), OverviewCodec::Lz4);
        assert_eq!(codec(&["--temp-compression", "zstd"]), OverviewCodec::Zstd);
        assert_eq!(codec(&["--temp-compression", "lz4"]), OverviewCodec::Lz4);
    }

    /// #317 / #279: the representation selector and the square disposition
    /// are reachable on BOTH `overview` and the one-shot `tiles` facade, and
    /// they build the right core options.
    #[test]
    fn representation_and_collapse_square_flags() {
        use tylertoo_core::internal::overview::convert::{
            ConvertError, LevelPlan, RepresentationBand,
        };
        use tylertoo_core::internal::overview::simplify::{CollapseMode, Representation};

        let a = parse_tiles(&["--representation", "0-7:point,8-13:geom"]);
        assert_eq!(
            a.tuning.syntax.representation.as_deref(),
            Some("0-7:point,8-13:geom")
        );

        let b = parse_tiles(&["--collapse-square"]);
        assert!(b.tuning.syntax.collapse_square);

        // --collapse and --collapse-square conflict: core's rule (#779).
        let both = parse_tiles(&["--collapse", "--collapse-square"]);
        let err = both
            .tuning
            .build_convert_options(
                LevelPlan::ZoomRange {
                    min_zoom: 0,
                    max_zoom: 4,
                },
                None,
            )
            .unwrap_err();
        assert!(
            matches!(
                err,
                ConvertError::Config(config::ConfigError::CollapseConflict)
            ),
            "{err:?}"
        );

        // build_convert_options maps both through to core.
        let opts = b
            .tuning
            .build_convert_options(
                LevelPlan::ZoomRange {
                    min_zoom: 0,
                    max_zoom: 14,
                },
                None,
            )
            .unwrap();
        assert_eq!(opts.simplify.collapse, CollapseMode::Square);

        let opts = a
            .tuning
            .build_convert_options(
                LevelPlan::ZoomRange {
                    min_zoom: 0,
                    max_zoom: 14,
                },
                None,
            )
            .unwrap();
        assert_eq!(
            opts.representation,
            vec![
                RepresentationBand::new(0, 7, Representation::Point),
                RepresentationBand::new(8, 13, Representation::Geometry),
            ]
        );
        // #745: no flag is the auto disposition (squares, points under a
        // ladder).
        assert_eq!(opts.simplify.collapse, CollapseMode::Auto);

        // A malformed spec is a CLI-level error.
        let bad = parse_tiles(&["--representation", "0-7:blob"]);
        assert!(bad
            .tuning
            .build_convert_options(
                LevelPlan::ZoomRange {
                    min_zoom: 0,
                    max_zoom: 14,
                },
                None,
            )
            .is_err());
    }

    /// The same flags parse on the two-step `overview` subcommand.
    #[test]
    fn overview_accepts_representation_flags() {
        let argv = [
            "tylertoo",
            "overview",
            "in.parquet",
            "out.parquet",
            "--representation",
            "0-5:square",
            "--max-zoom",
            "12",
        ];
        let cli = Cli::try_parse_from(argv).expect("overview should accept --representation");
        match cli.command {
            Command::Overview(a) => {
                assert_eq!(
                    a.tuning.syntax.representation.as_deref(),
                    Some("0-5:square")
                );
            }
            other => panic!("expected overview subcommand, got {other:?}"),
        }
    }

    #[test]
    fn parse_partition_wave_accepts_auto_and_positive() {
        // `auto` maps to the core-sized sentinel; case-insensitive.
        assert_eq!(
            parse_partition_wave("auto").unwrap(),
            tylertoo_core::internal::overview::export::PARTITION_WAVE_AUTO
        );
        assert_eq!(parse_partition_wave("AUTO").unwrap(), 0);
        // Explicit positive integers pass through.
        assert_eq!(parse_partition_wave("6").unwrap(), 6);
        assert_eq!(parse_partition_wave("32").unwrap(), 32);
        // Explicit 0 is rejected (use `auto`); non-numeric is rejected.
        assert!(parse_partition_wave("0").is_err());
        assert!(parse_partition_wave("banana").is_err());
    }

    #[test]
    fn tiles_partition_wave_defaults_auto_and_overrides() {
        // Default is the auto sentinel (0) on the one-shot command.
        let default = parse_tiles(&[]);
        assert_eq!(
            default.export.partition_wave,
            tylertoo_core::internal::overview::export::PARTITION_WAVE_AUTO
        );
        // Explicit override is honoured verbatim.
        let overridden = parse_tiles(&["--partition-wave", "6"]);
        assert_eq!(overridden.export.partition_wave, 6);
    }

    #[test]
    fn export_pmtiles_partition_wave_defaults_auto_and_overrides() {
        assert_eq!(
            parse_export(&[]).export.partition_wave,
            tylertoo_core::internal::overview::export::PARTITION_WAVE_AUTO
        );
        assert_eq!(
            parse_export(&["--partition-wave", "12"])
                .export
                .partition_wave,
            12
        );
    }

    /// One `--max-tile-size`, with `--tile-size-limit` as its alias, on every
    /// command that writes tiles (#779: one `ExportArgs`).
    #[test]
    fn tile_size_limit_is_an_alias_of_max_tile_size_everywhere() {
        let a = parse_tiles(&["--max-tile-size", "500K"]);
        let b = parse_tiles(&["--tile-size-limit", "500K"]);
        assert_eq!(a.export.tile_size_limit, Some(500 * 1024));
        assert_eq!(a.export.tile_size_limit, b.export.tile_size_limit);
        assert_eq!(
            parse_export(&["--max-tile-size", "1M"])
                .export
                .tile_size_limit,
            parse_export(&["--tile-size-limit", "1M"])
                .export
                .tile_size_limit,
        );
        assert_eq!(
            parse_pyramid(&["--tile-size-limit", "1M"])
                .export
                .tile_size_limit,
            Some(1024 * 1024)
        );
    }

    /// #761: `auto` is the command's core default — 500K gzip and 2M raw for
    /// `tiles` and `export-pmtiles`, none under `tiles --verbatim` and for
    /// `pyramid` bands (#345/#360: verbatim means every feature reaches the
    /// tile) — `0` turns a cap off, and an explicit size always wins.
    #[test]
    fn size_caps_resolve_against_each_commands_core_default() {
        let tiles = |flags: &[&str]| tiles_options(&parse_tiles(flags)).unwrap().export;
        let caps = |e: &ExportOptions| (e.tile_size_limit, e.compressed_tile_size_limit);
        assert_eq!(caps(&tiles(&[])), (Some(2048 * 1024), Some(500 * 1024)));
        assert_eq!(caps(&tiles(&["--verbatim"])), (None, None));
        assert_eq!(
            caps(&tiles(&["--verbatim", "--max-tile-size", "1K"])),
            (Some(1024), None)
        );
        assert_eq!(
            caps(&tiles(&["--max-compressed-tile-size", "0"])),
            (Some(2048 * 1024), None)
        );
        assert_eq!(
            caps(&tiles(&["--max-tile-size", "auto"])),
            caps(&tiles(&[]))
        );

        let export = export_options(&parse_export(&[])).unwrap();
        assert_eq!(caps(&export), (Some(2048 * 1024), Some(500 * 1024)));
        let export = export_options(&parse_export(&["--max-tile-size", "0"])).unwrap();
        assert_eq!(export.tile_size_limit, None);

        let pyramid = pyramid_options(&parse_pyramid(&[])).unwrap().export;
        assert_eq!(caps(&pyramid), (None, None));
        let pyramid =
            pyramid_options(&parse_pyramid(&["--max-compressed-tile-size", "300K"])).unwrap();
        assert_eq!(pyramid.export.compressed_tile_size_limit, Some(300 * 1024));

        assert!(parse_size_cap("banana").is_err());
        assert_eq!(parse_size_cap("AUTO").unwrap(), SizeCap::Auto);
    }

    /// The flag reaches both commands that build a conversion, and switches
    /// the whole ladder off rather than one knob.
    #[test]
    fn verbatim_flag_switches_off_the_whole_ladder() {
        let tiles = parse_tiles(&["--verbatim"]);
        assert!(tiles.tuning.syntax.verbatim);
        let opts = tiles
            .tuning
            .build_convert_options(
                tylertoo_core::internal::overview::convert::LevelPlan::ZoomRange {
                    min_zoom: 0,
                    max_zoom: 6,
                },
                None,
            )
            .unwrap();
        assert!(opts.is_verbatim(), "the flag must reach ConvertOptions");

        // ...and is off by default.
        let plain = parse_tiles(&[]);
        assert!(!plain.tuning.syntax.verbatim);
        let opts = plain
            .tuning
            .build_convert_options(
                tylertoo_core::internal::overview::convert::LevelPlan::ZoomRange {
                    min_zoom: 0,
                    max_zoom: 6,
                },
                None,
            )
            .unwrap();
        assert!(!opts.is_verbatim());
    }

    /// Build convert options for `tiles` with the given flags, on a plain
    /// z0-6 plan.
    fn verbatim_opts(flags: &[&str]) -> tylertoo_core::internal::overview::convert::ConvertOptions {
        parse_tiles(flags)
            .tuning
            .build_convert_options(
                tylertoo_core::internal::overview::convert::LevelPlan::ZoomRange {
                    min_zoom: 0,
                    max_zoom: 6,
                },
                None,
            )
            .unwrap()
    }

    /// #745: the empty-zoom hint blames "too little polygon area" only when
    /// squares are actually made: not under a ladder's points, `--collapse`
    /// or `--no-collapse`.
    #[test]
    fn placeholder_squares_follow_the_resolved_disposition() {
        assert!(makes_placeholder_squares(&verbatim_opts(&[])));
        assert!(makes_placeholder_squares(&verbatim_opts(&[
            "--collapse-square"
        ])));
        assert!(!makes_placeholder_squares(&verbatim_opts(&["--collapse"])));
        assert!(!makes_placeholder_squares(&verbatim_opts(&[
            "--no-collapse"
        ])));
        assert!(!makes_placeholder_squares(&verbatim_opts(&[
            "--magnitude-ladder",
            "level"
        ])));
        assert!(makes_placeholder_squares(&verbatim_opts(&[
            "--magnitude-ladder",
            "level",
            "--collapse-square"
        ])));
        assert!(makes_placeholder_squares(&verbatim_opts(&[
            "--no-collapse",
            "--representation",
            "0-3:square,4-6:geom"
        ])));
        assert!(makes_placeholder_squares(&verbatim_opts(&[
            "--no-collapse",
            "--representation",
            "0-6:square"
        ])));
        assert!(!makes_placeholder_squares(&verbatim_opts(&[
            "--no-collapse",
            "--representation",
            "0-3:point,4-6:geom"
        ])));
    }

    /// #364: a ladder implies collapse-to-point, and that is applied in CORE so
    /// every caller gets it. `--collapse-square` still wins.
    #[test]
    fn a_ladder_implies_collapse_to_point_for_every_caller() {
        use tylertoo_core::internal::overview::simplify::CollapseMode;

        // The CLI itself leaves the mode alone...
        let cli = verbatim_opts(&["--magnitude-ladder", "level"]);
        assert_eq!(cli.simplify.collapse, CollapseMode::Auto);
        assert_eq!(
            verbatim_opts(&["--magnitude-ladder", "level", "--collapse-square"])
                .simplify
                .collapse,
            CollapseMode::Square,
            "an explicit --collapse-square is not overridden"
        );

        // Core applies the implication (covered by
        // `ladder_implies_collapse_to_point` in overview::convert), so a
        // library or Python caller that builds ConvertOptions directly gets it
        // too — which is what the CLI must NOT duplicate.
        assert!(
            cli.entry_zoom.is_some(),
            "the ladder reaches ConvertOptions"
        );
    }

    /// #364/#367: a ladder is not verbatim, and the run must not claim it is.
    ///
    /// `--verbatim` logs "every level reproduces the input" when
    /// `is_verbatim()` holds. An entry-zoom ladder deliberately holds features
    /// OUT of coarse levels, so a laddered run does not reproduce its input
    /// there — reporting it as verbatim would make that line a lie on exactly
    /// the runs that combine the two.
    #[test]
    fn a_ladder_means_the_run_is_not_verbatim() {
        let laddered = verbatim_opts(&["--verbatim", "--magnitude-ladder", "level"]);
        assert!(
            laddered.entry_zoom.is_some(),
            "precondition: the ladder must reach ConvertOptions"
        );
        assert!(
            !laddered.is_verbatim(),
            "a ladder holds features out of coarse levels, so this is not verbatim"
        );
        // The generalization knobs ARE still all off.
        assert!(laddered.simplify.factor == Some(0.0) && !laddered.density.enabled);

        // Without a ladder, --verbatim is still verbatim.
        assert!(verbatim_opts(&["--verbatim"]).is_verbatim());
    }

    /// `--verbatim` is a set of DEFAULTS, not an override.
    ///
    /// The whole documented point of the flag is that it composes — "apply it
    /// and override afterwards for nearly-verbatim". If it is applied last and
    /// wholesale, `--verbatim --simplify-factor 0.5` silently means
    /// `--simplify-factor 0`, which is the opposite of what the docs promise
    /// and gives no sign it ignored you.
    #[test]
    fn explicit_tuning_flags_win_over_verbatim() {
        let opts = verbatim_opts(&[
            "--verbatim",
            "--simplify-factor",
            "0.5",
            "--polygon-thinning",
            "2.0",
            "--line-visibility",
            "3.0",
        ]);
        assert_eq!(
            opts.simplify.factor,
            Some(0.5),
            "explicit --simplify-factor"
        );
        assert_eq!(
            opts.assign.polygon_thinning, 2.0,
            "explicit --polygon-thinning"
        );
        assert_eq!(
            opts.assign.line_visibility, 3.0,
            "explicit --line-visibility"
        );

        // Everything NOT named still goes to the verbatim default.
        assert_eq!(opts.assign.point_thinning, 0.0);
        assert_eq!(opts.assign.line_thinning, 0.0);
        assert_eq!(opts.assign.polygon_visibility, 0.0);
        assert!(!opts.density.enabled);

        // And bare --verbatim still zeroes the lot.
        let bare = verbatim_opts(&["--verbatim"]);
        assert_eq!(bare.simplify.factor, Some(0.0));
        assert_eq!(bare.assign.polygon_thinning, 0.0);
        assert_eq!(bare.assign.line_visibility, 0.0);

        // A default run is unchanged.
        let plain = verbatim_opts(&[]);
        assert_eq!(plain.simplify.factor, None);
        assert_eq!(plain.assign.polygon_thinning, 0.0);
        assert_eq!(plain.assign.line_visibility, 12.0);
        assert_eq!(plain.assign.polygon_visibility, 2.0);
        assert_eq!(plain.assign.line_thinning, 0.0);
        assert_eq!(plain.assign.point_thinning, 2.0);
    }

    #[test]
    fn tiles_build_convert_options_threads_tuning() {
        use tylertoo_core::internal::overview::convert::LevelPlan;
        use tylertoo_core::internal::overview::level::MemoryProfile;

        let a = parse_tiles(&[
            "--polygon-visibility",
            "2.0",
            "--collapse",
            "--drop-rate",
            "1.3",
            "--profile",
            "bounded",
        ]);
        let opts = a
            .tuning
            .build_convert_options(
                LevelPlan::ZoomRange {
                    min_zoom: 0,
                    max_zoom: 9,
                },
                None,
            )
            .expect("valid tuning should build options");

        assert_eq!(opts.assign.polygon_visibility, 2.0);
        assert_eq!(
            opts.simplify.collapse,
            tylertoo_core::internal::overview::simplify::CollapseMode::Point
        );
        assert_eq!(opts.density.drop_rate, 1.3);
        assert!(matches!(opts.profile, MemoryProfile::Bounded));
    }

    #[test]
    fn build_convert_options_leaves_the_shared_rules_to_core() {
        use tylertoo_core::internal::overview::convert::{ConvertError, LevelPlan};

        let levels = || LevelPlan::ZoomRange {
            min_zoom: 0,
            max_zoom: 6,
        };
        // #779: the builder translates; core's `validate` refuses. These
        // were `bail!`s here, copied in Python, "also enforced in core".
        let refused = |flags: &[&str]| -> ConvertError {
            parse_tiles(flags)
                .tuning
                .build_convert_options(levels(), None)
                .expect("the builder only translates")
                .validate()
                .expect_err("core refuses")
        };
        assert!(matches!(
            refused(&["--class-rank", "k:a=1", "--sort-key", "height"]),
            ConvertError::RankingConflict
        ));
        assert!(matches!(
            refused(&["--accumulate-attribute", "pop:sum"]),
            ConvertError::AccumulateWithoutCluster
        ));
        parse_tiles(&["--cluster"])
            .tuning
            .build_convert_options(levels(), None)
            .unwrap()
            .validate()
            .unwrap();
        // Rules that hold for the flags themselves fire while building.
        // A NaN class rank: refused by core's parser.
        let err = parse_tiles(&["--class-rank", "k:a=nan"])
            .tuning
            .build_convert_options(levels(), None)
            .unwrap_err();
        assert!(err.to_string().contains("finite"), "{err}");
    }

    #[test]
    fn option_values_keep_leading_hyphens() {
        let args = parse_tiles(&["--sort-key=-height", "--feature-id=-id"]);
        let options = tiles_options(&args).unwrap();
        assert_eq!(options.convert.sort_key.as_deref(), Some("-height"));
        assert_eq!(options.export.feature_id.as_deref(), Some("-id"));
    }

    // APFS refuses non-UTF-8 names (EILSEQ), so macOS cannot hold such a path.
    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    fn native_spill_paths_do_not_round_trip_through_json() {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;
        let directory = tempfile::tempdir().unwrap();
        let spill = directory
            .path()
            .join(OsString::from_vec(b"spill-\xff".to_vec()));
        std::fs::create_dir(&spill).unwrap();
        let mut argv: Vec<_> = [
            "tylertoo",
            "tiles",
            "in.parquet",
            "out.pmtiles",
            "--spill-dir",
        ]
        .into_iter()
        .map(OsString::from)
        .collect();
        argv.push(spill.as_os_str().to_owned());
        let Command::Tiles(args) = Cli::try_parse_from(argv).unwrap().command else {
            panic!("tiles")
        };
        let options = tiles_options(&args).unwrap();
        options.validate().unwrap();
        assert_eq!(options.convert.spill_dir.as_deref(), Some(spill.as_path()));
    }

    // --- #316: tuning parity between `tiles` and the two-step chain ----------

    /// `--max-zoom` parses through core's `MaxZoom` (numbers and `auto`,
    /// any case); clap surfaces a bad value as a usage error.
    #[test]
    fn max_zoom_flag_parses_numbers_and_auto() {
        assert_eq!(
            parse_tiles(&["--max-zoom", "9"]).max_zoom,
            Some(MaxZoom::Fixed(9))
        );
        assert_eq!(
            parse_tiles(&["--max-zoom", "AUTO"]).max_zoom,
            Some(MaxZoom::Auto)
        );
        assert_eq!(parse_tiles(&[]).max_zoom, None);
    }

    /// #444/#788: `--max-zoom` becomes the options' level plan and auto flag
    /// with zero I/O; the conversion resolves `auto` over its own source.
    #[test]
    fn max_zoom_sets_the_plan_and_the_auto_flag_without_reading() {
        use tylertoo_core::internal::overview::convert::LevelPlan;
        let fixed = tiles_options(&parse_tiles(&["--max-zoom", "9"])).unwrap();
        assert!(!fixed.convert.auto_max_zoom);
        assert!(matches!(
            fixed.convert.levels,
            LevelPlan::ZoomRange { max_zoom: 9, .. }
        ));
        let auto = tiles_options(&parse_tiles(&["--max-zoom", "auto"])).unwrap();
        assert!(auto.convert.auto_max_zoom);
        assert!(matches!(
            auto.convert.levels,
            LevelPlan::ZoomRange { max_zoom, .. }
                if max_zoom == MaxZoom::Auto.plan_zoom()
        ));
    }

    /// #964: no `--max-zoom` is `auto`, but a sharded job keeps z14: every job
    /// would sample the whole input, and could pick a zoom above the pivot.
    #[test]
    fn no_max_zoom_is_auto_except_where_a_fixed_zoom_is_needed() {
        use tylertoo_core::internal::overview::convert::LevelPlan;
        for (flags, auto) in [
            (&[][..], true),
            (&["--tile-range", "1365..1366"], false),
            (&["--entry-zoom", "v:0=4,1=12"], false),
            (&["--magnitude-ladder", "v"], false),
            (&["--gsd", "1000,500"], false),
            (&["--representation", "0-13:point"], false),
            (&["--preset", "tippecanoe"], false),
            (&["--band", "0-9:geom"], false),
            (&["--shard", "coarse", "--shard-plan", "s.json"], false),
        ] {
            let options = tiles_options(&parse_tiles(flags)).unwrap().convert;
            assert_eq!(options.auto_max_zoom, auto, "{flags:?}");
            match options.levels {
                LevelPlan::ZoomRange { max_zoom, .. } => {
                    let want = if flags == ["--band", "0-9:geom"] {
                        9
                    } else if auto {
                        MaxZoom::Auto.plan_zoom()
                    } else {
                        14
                    };
                    assert_eq!(max_zoom, want, "{flags:?}");
                }
                _ => assert_eq!(flags[0], "--gsd"),
            }
        }
    }

    #[test]
    fn resolve_level_plan_gsd_overrides_zoom_range() {
        use tylertoo_core::internal::overview::convert::LevelPlan;

        // No --gsd → the zoom range is used verbatim.
        match resolve_level_plan(None, 2, 11).unwrap() {
            LevelPlan::ZoomRange { min_zoom, max_zoom } => {
                assert_eq!((min_zoom, max_zoom), (2, 11));
            }
            other => panic!("expected ZoomRange, got {other:?}"),
        }

        // An explicit list wins, is parsed in order, and tolerates whitespace.
        match resolve_level_plan(Some("1000, 500 ,250"), 0, 14).unwrap() {
            LevelPlan::Gsds(gsds) => assert_eq!(gsds, vec![1000.0, 500.0, 250.0]),
            other => panic!("expected Gsds, got {other:?}"),
        }

        // A malformed list errors, naming the flag.
        let err = resolve_level_plan(Some("1000,banana"), 0, 14).unwrap_err();
        assert!(err.to_string().contains("--gsd"), "names the flag: {err}");
    }

    #[test]
    fn tiles_gsd_and_report_flags_thread_through() {
        use tylertoo_core::internal::overview::convert::LevelPlan;

        // --gsd on `tiles` reaches the same absolute-GSD ladder as `overview`.
        let a = parse_tiles(&["--gsd", "800,400,200"]);
        match resolve_level_plan(
            a.gsd.as_deref(),
            a.min_zoom,
            a.max_zoom.unwrap_or(MaxZoom::Auto).plan_zoom(),
        )
        .unwrap()
        {
            LevelPlan::Gsds(gsds) => assert_eq!(gsds, vec![800.0, 400.0, 200.0]),
            other => panic!("expected Gsds, got {other:?}"),
        }

        // Without --gsd the min/max zoom range still drives the plan.
        let a = parse_tiles(&["--min-zoom", "3", "--max-zoom", "10"]);
        assert!(a.gsd.is_none());

        // --report is accepted and captured as a path.
        let a = parse_tiles(&["--report", "out/report.json"]);
        assert_eq!(a.report, Some(PathBuf::from("out/report.json")));
    }

    /// #371: the CLI is deliberately not where the zoom ceiling lives — clap
    /// parses `--max-zoom 33` and `--gsd 0.000005` fine, and the level plan
    /// carries them verbatim. Core rejects both at options validation, so the
    /// library, the Python bindings and the CLI all get the same guarantee
    /// from one place. This pins the hand-off: what the CLI hands core is the
    /// out-of-range value, unclamped.
    #[test]
    fn tiles_passes_an_out_of_range_zoom_through_to_core_unclamped() {
        use tylertoo_core::internal::overview::convert::LevelPlan;

        let a = parse_tiles(&["--min-zoom", "30", "--max-zoom", "33"]);
        assert_eq!(
            a.max_zoom,
            Some(MaxZoom::Fixed(33)),
            "the CLI must not silently clamp"
        );
        match resolve_level_plan(
            a.gsd.as_deref(),
            a.min_zoom,
            a.max_zoom.unwrap_or(MaxZoom::Auto).plan_zoom(),
        )
        .unwrap()
        {
            LevelPlan::ZoomRange { max_zoom, .. } => assert_eq!(max_zoom, 33),
            other => panic!("expected ZoomRange, got {other:?}"),
        }

        let a = parse_tiles(&["--gsd", "0.000005"]);
        match resolve_level_plan(
            a.gsd.as_deref(),
            a.min_zoom,
            a.max_zoom.unwrap_or(MaxZoom::Auto).plan_zoom(),
        )
        .unwrap()
        {
            LevelPlan::Gsds(gsds) => assert_eq!(gsds, vec![0.000_005]),
            other => panic!("expected Gsds, got {other:?}"),
        }
    }

    /// Guards against future drift: every non-hidden long flag on `overview`
    /// or `export-pmtiles` must be reachable on the one-step `tiles` command,
    /// or be an explicitly allow-listed structural exception. `--spill-dir`,
    /// `--gsd`, and `--report` are covered here by virtue of being present.
    #[test]
    fn tiles_has_parity_with_two_step_flags() {
        use clap::CommandFactory;
        use std::collections::BTreeSet;

        /// Non-hidden long spellings a command accepts (primary + visible aliases).
        fn longs(cmd: &clap::Command) -> BTreeSet<String> {
            let mut set = BTreeSet::new();
            for arg in cmd.get_arguments() {
                if arg.is_hide_set() {
                    continue;
                }
                if let Some(long) = arg.get_long() {
                    set.insert(long.to_string());
                }
                if let Some(aliases) = arg.get_visible_aliases() {
                    set.extend(aliases.into_iter().map(str::to_string));
                }
            }
            set
        }

        let tiles_longs = longs(&TilesArgs::command());

        // Flags on `overview`/`export-pmtiles` intentionally NOT mirrored on
        // `tiles`, each for a structural reason:
        //   mode / cogp-compat -> removed (#840); `overview` keeps them to say
        //                         so.
        //   tile-size-limit    -> reachable on `tiles` as --max-tile-size (the
        //                         two are hidden aliases of each other), so the
        //                         cap IS present, just under the other spelling.
        //   zoom-ceiling       -> the coarse half of a sharded build (#498).
        //                         `tiles` already owns --max-zoom, which means
        //                         "build this deep", and derives the export
        //                         ceiling from `--shard coarse` against the
        //                         shard plan's pivot. A second flag carrying a
        //                         zoom number with the OPPOSITE meaning is the
        //                         exact footgun the rename off --max-zoom was
        //                         meant to remove. The mechanism is reachable
        //                         on `tiles`; only this spelling of it is not.
        let allow: BTreeSet<&str> = ["mode", "cogp-compat", "tile-size-limit", "zoom-ceiling"]
            .into_iter()
            .collect();

        let mut missing: Vec<String> = longs(&OverviewArgs::command())
            .into_iter()
            .chain(longs(&ExportPmtilesArgs::command()))
            .filter(|long| !tiles_longs.contains(long) && !allow.contains(long.as_str()))
            .collect();
        missing.sort();
        missing.dedup();

        assert!(
            missing.is_empty(),
            "flags on overview/export-pmtiles not surfaced on `tiles` — add each \
             to TilesArgs, or to the allow-list with a documented reason: {missing:?}"
        );
    }

    /// #510 review, S3-7: `merge`'s "input is also the output" guard compared
    /// raw `PathBuf`s, so `./out.pmtiles` walked straight past it and the run
    /// overwrote the input it had just read. Spellings of one path must key
    /// the same.
    #[test]
    fn canonical_key_collapses_spellings_of_one_path() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("out.pmtiles");
        std::fs::write(&out, b"x").unwrap();

        let dotted = dir.path().join(".").join("out.pmtiles");
        let round_trip = dir.path().join("sub").join("..").join("out.pmtiles");
        std::fs::create_dir(dir.path().join("sub")).unwrap();
        assert_eq!(canonical_key(&out), canonical_key(&dotted));
        assert_eq!(canonical_key(&out), canonical_key(&round_trip));

        // A path that does not exist yet still keys by its canonical parent —
        // the output usually does not exist when the guard runs.
        let missing = dir.path().join("new.pmtiles");
        let missing_dotted = dir.path().join(".").join("new.pmtiles");
        assert_eq!(canonical_key(&missing), canonical_key(&missing_dotted));
        assert_ne!(canonical_key(&missing), canonical_key(&out));
    }

    /// #510 review, S3-6: an output path in a directory that does not exist is
    /// refused up front by core's output preflight, like `--work-dir`.
    #[test]
    fn output_preflight_rejects_a_missing_directory_and_keeps_existing_files() {
        let dir = tempfile::tempdir().unwrap();
        let check = |p: &Path| config::check_output(p, OutputKind::Pmtiles, true);
        let err = check(&dir.path().join("nope").join("out.pmtiles"))
            .unwrap_err()
            .to_string();
        assert!(err.contains("does not exist"), "{err}");

        // A writable directory passes and leaves nothing behind.
        let fresh = dir.path().join("out.pmtiles");
        check(&fresh).unwrap();
        assert!(!fresh.exists(), "the probe must not leave a file behind");

        // An existing file is not touched — `--force` owns that decision.
        let existing = dir.path().join("kept.pmtiles");
        std::fs::write(&existing, b"keep me").unwrap();
        check(&existing).unwrap();
        assert_eq!(std::fs::read(&existing).unwrap(), b"keep me");
    }

    // --- Publication metadata (--name / --description / --attribution) ----

    const PUBLICATION_FLAGS: [&str; 3] = ["name", "description", "attribution"];

    /// Which of the three flags `cmd` shows, in `PUBLICATION_FLAGS` order.
    fn publication_flags_of(cmd: &clap::Command) -> Vec<bool> {
        PUBLICATION_FLAGS
            .iter()
            .map(|flag| {
                cmd.get_arguments()
                    .any(|a| a.get_long() == Some(flag) && !a.is_hide_set())
            })
            .collect()
    }

    /// The flags are on every command that writes a PMTiles archive, as one
    /// optional single string each, and on no command that does not.
    #[test]
    fn publication_flags_are_on_every_producer_and_no_other_command() {
        use clap::CommandFactory;
        for (label, cmd) in [
            ("tiles", TilesArgs::command()),
            ("export-pmtiles", ExportPmtilesArgs::command()),
            ("pyramid", PyramidArgs::command()),
            ("merge", MergeArgs::command()),
        ] {
            assert_eq!(publication_flags_of(&cmd), [true; 3], "{label}");
            for arg in cmd
                .get_arguments()
                .filter(|a| a.get_long().is_some_and(|l| PUBLICATION_FLAGS.contains(&l)))
            {
                assert!(!arg.is_required_set(), "{label} {arg:?}");
                assert!(matches!(arg.get_action(), clap::ArgAction::Set), "{label}");
            }
        }
        for (label, cmd) in [
            ("overview", OverviewArgs::command()),
            ("validate", ValidateArgs::command()),
            ("decode", DecodeArgs::command()),
            ("stats", StatsArgs::command()),
            ("shard-plan", ShardPlanArgs::command()),
            ("serve", ServeArgs::command()),
        ] {
            assert_eq!(publication_flags_of(&cmd), [false; 3], "{label}");
        }
    }

    /// `stats` and `tylertoo.stats()` take the same options with the same
    /// defaults: core's keyword table, which the Python signature is built
    /// from. `--json` is the CLI's output switch; Python always returns data.
    #[test]
    fn stats_flags_match_python_keywords() {
        use clap::CommandFactory;
        use tylertoo_core::internal::overview::config::keywords::command_defaults;
        let cmd = StatsArgs::command();
        let cli: std::collections::BTreeMap<String, serde_json::Value> = cmd
            .get_arguments()
            .filter_map(|a| Some((a.get_long()?, a)))
            .filter(|(long, _)| *long != "json")
            .map(|(long, a)| {
                let default = match a.get_default_values() {
                    [v] => serde_json::from_str(v.to_str().unwrap()).unwrap(),
                    _ => serde_json::Value::Bool(false),
                };
                (long.replace('-', "_"), default)
            })
            .collect();
        let python: std::collections::BTreeMap<String, serde_json::Value> =
            command_defaults("stats").into_iter().collect();
        assert_eq!(cli, python);
    }

    /// `serve` and `tylertoo.serve()` take the same options with the same
    /// defaults (#825), loopback by default in both.
    #[test]
    fn serve_flags_match_python_keywords() {
        use clap::CommandFactory;
        use tylertoo_core::internal::overview::config::keywords::command_defaults;
        let cli: std::collections::BTreeMap<String, serde_json::Value> = ServeArgs::command()
            .get_arguments()
            .filter_map(|a| Some((a.get_long()?.to_owned(), a.get_default_values())))
            .map(|(long, d)| {
                // A repeatable flag with no default (`--cors`) is an empty list.
                let v = d.first().map_or(serde_json::json!([]), |d| {
                    let d = d.to_str().unwrap();
                    serde_json::from_str(d).unwrap_or_else(|_| d.into())
                });
                (long, v)
            })
            .collect();
        let python: std::collections::BTreeMap<String, serde_json::Value> =
            command_defaults("serve").into_iter().collect();
        assert_eq!(cli, python);
        assert_eq!(python["host"], "127.0.0.1");
    }

    #[test]
    fn publication_flags_keep_values_exactly() {
        use tylertoo_core::TilesetMetadata;
        let html = "<a href=\"https://www.nps.gov/\">\u{a9} NPS</a>\nline";
        let a = parse_tiles(&[
            "--name",
            "tiles",
            "--description",
            "",
            "--attribution",
            html,
        ]);
        assert_eq!(
            a.publication.clone(),
            TilesetMetadata::new()
                .with_name("tiles")
                .with_description("")
                .with_attribution(html)
        );
        assert_eq!(parse_tiles(&[]).publication.clone(), TilesetMetadata::new());
        // A value that looks like a flag needs the `=` form.
        assert_eq!(
            parse_tiles(&["--name=--help"]).publication.name.as_deref(),
            Some("--help")
        );
        // One value per flag: clap's ordinary refusal, no appending.
        assert!(Cli::try_parse_from([
            "tylertoo",
            "tiles",
            "in.parquet",
            "out.pmtiles",
            "--name",
            "a",
            "--name",
            "b"
        ])
        .is_err());
        // The bare form with the flags after INPUT OUTPUT, even with a value
        // that names a subcommand.
        let argv = rewrite_bare_args(
            ["tylertoo", "in.parquet", "out.pmtiles", "--name", "tiles"].map(Into::into),
        );
        match Cli::try_parse_from(argv).unwrap().command {
            Command::Tiles(a) => assert_eq!(a.publication.name.as_deref(), Some("tiles")),
            other => panic!("expected tiles, got {other:?}"),
        }
        // ...and before them: the value is not taken for the subcommand.
        for value in ["overview", "merge", "help"] {
            let argv = rewrite_bare_args(
                ["tylertoo", "--name", value, "in.parquet", "out.pmtiles"].map(Into::into),
            );
            match Cli::try_parse_from(argv).unwrap().command {
                Command::Tiles(a) => {
                    assert_eq!(a.publication.name.as_deref(), Some(value));
                    assert_eq!(a.input.as_deref(), Some(Path::new("in.parquet")));
                }
                other => panic!("--name {value}: expected tiles, got {other:?}"),
            }
        }
        // A subcommand after the global `-q` is still a subcommand.
        let argv: Vec<std::ffi::OsString> = ["tylertoo", "-q", "merge", "a.pmtiles", "out.pmtiles"]
            .map(Into::into)
            .to_vec();
        assert_eq!(rewrite_bare_args(argv.clone()), argv);
    }

    /// `--plan-only` writes no archive, so the three flags are reported as
    /// ignored, in `--help` order, and change nothing about the plan.
    #[test]
    fn plan_only_names_publication_flags_as_ignored() {
        for (argv, name) in [
            (&["--name", ""][..], "--name"),
            (&["--description", "d"][..], "--description"),
            (&["--attribution", ""][..], "--attribution"),
        ] {
            let a = parse_plan_only(argv).unwrap();
            assert_eq!(ignored_export_options(&a), vec![name], "{argv:?}");
        }
        let a = parse_plan_only(&[
            "--attribution",
            "a",
            "--force",
            "--layer-name",
            "x",
            "--name",
            "n",
        ])
        .unwrap();
        assert_eq!(
            ignored_export_options(&a),
            vec!["--layer-name", "--name", "--attribution", "--force"]
        );
        // #822: a preset's export values are defaults, not ignored flags.
        let a = parse_plan_only(&["--preset", "tippecanoe"]).unwrap();
        assert!(ignored_export_options(&a).is_empty());
    }

    /// Too large for any archive's metadata: refused by the preflight, on a
    /// full run and on `--plan-only` alike, before anything is converted.
    #[test]
    fn oversized_publication_values_fail_the_export_preflight() {
        let huge =
            "\"".repeat(tylertoo_core::internal::compression::MAX_INTERNAL_BYTES as usize / 2);
        let err = tiles_options(&parse_tiles(&["--attribution", &huge]))
            .unwrap()
            .validate()
            .unwrap_err()
            .to_string();
        assert!(err.contains("attribution"), "{err}");
        let a = parse_plan_only(&["--description", &huge]).unwrap();
        let err = tiles_options(&a)
            .unwrap()
            .validate_plan_only()
            .unwrap_err()
            .to_string();
        assert!(err.contains("description"), "{err}");
    }
}
