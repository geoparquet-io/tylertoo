//! `tiles --shards N` (#548): one command that builds an archive as a coarse
//! job, N data shards and a merge.
//!
//! A build directory holds everything the jobs share: the options and the
//! input's identity (`build.json`), the cut (`shards.json`), the convert plan,
//! and one archive per job. [`Prepared::run_job`] runs one job from it, wherever the
//! directory is mounted; [`build`] runs them all on this machine. An archive
//! is published by a rename, so one that exists is finished, and a rerun
//! goes on from there.

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Instant;

use serde::{Deserialize, Serialize};

use super::{
    convert_to_pmtiles_observed, resolve_on_source, with_first_names, ConfigError, ConvertError,
    LevelPlan, Run, ShardBinding, TilesError, TilesInput, TilesObserver, TilesOptions,
    TilesOutcome, TilesShard,
};
use crate::archive_index::ArchiveIndex;
use crate::diagnostics::{Diagnostic, Diagnostics, USER_WARNING_LOG_TARGET};
use crate::merge::{merge_shards, MergeOptions, MergeReport};
use crate::overview::cells::CellBand;
use crate::overview::plan_state::{Fingerprint, SelectionRule};
use crate::shard::{ShardPlan, ShardRole};

const BUILD: &str = "build.json";
const SHARDS: &str = "shards.json";
const PLAN: &str = "plan";
const FORMAT_VERSION: u32 = 1;
/// The pivot where none is given.
pub const DEFAULT_PIVOT: u8 = 6;
/// Shards run at once on one machine. Each reads and decodes its own input,
/// which one process alone does not spread over every core.
const MAX_AT_ONCE: usize = 4;
/// The memory a shard is given at least, by running fewer at once.
const MIN_SHARE_BYTES: u64 = 2 << 30;

/// How to split a build ([`build`], [`prepare`]).
#[derive(Debug, Clone)]
pub struct ShardedOptions {
    /// Data shards.
    pub shards: usize,
    /// The coarsest zoom of the data shards.
    pub pivot_zoom: u8,
    /// The build directory. `None`: the output path plus `.build`.
    pub dir: Option<PathBuf>,
}

/// Why a sharded build did not finish.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum ShardedError {
    /// The build directory cannot be used.
    #[error("build directory {}: {what}", dir.display())]
    #[non_exhaustive]
    Directory {
        /// The directory.
        dir: PathBuf,
        /// Why not.
        what: String,
    },
    /// Some data shards failed; the others are finished and kept.
    #[error(
        "{} of {shards} data shard(s) failed. The finished ones are kept: run the same command \
         again to build only the rest.{}",
        failed.len(),
        failed.iter().map(|f| format!("\n  {f}")).collect::<String>()
    )]
    #[non_exhaustive]
    Shards {
        /// The failures.
        failed: Vec<ShardFailure>,
        /// Data shards of the build.
        shards: usize,
    },
    /// A job came before another that it needs.
    #[error("this job comes too early: {} is missing", missing.join(", "))]
    #[non_exhaustive]
    NotReady {
        /// The jobs without an archive.
        missing: Vec<String>,
    },
}

impl crate::error::Classify for ShardedError {
    fn kind(&self) -> crate::error::ErrorKind {
        match self {
            Self::Directory { .. } => crate::error::ErrorKind::Usage,
            Self::Shards { .. } | Self::NotReady { .. } => crate::error::ErrorKind::Runtime,
        }
    }
}

/// One failed data shard of [`ShardedError::Shards`].
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct ShardFailure {
    /// The shard's index.
    pub shard: usize,
    /// Its last words, or how it ended.
    pub why: String,
    /// Its log.
    pub log: PathBuf,
}

impl std::fmt::Display for ShardFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self { shard, why, log } = self;
        write!(f, "shard {shard}: {why} (log: {})", log.display())
    }
}

/// One job of a sharded build.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Job {
    /// The zooms below the pivot, and the convert plan.
    Coarse,
    /// A data shard.
    Shard(usize),
    /// Joining the archives into the output.
    Merge,
}

impl std::str::FromStr for Job {
    type Err = ConfigError;
    fn from_str(s: &str) -> Result<Self, ConfigError> {
        match s {
            "coarse" => Ok(Self::Coarse),
            "merge" => Ok(Self::Merge),
            _ => s
                .strip_prefix("shard-")
                .unwrap_or(s)
                .parse()
                .map(Self::Shard)
                .map_err(|_| ConfigError::InvalidSpec {
                    option: "JOB",
                    message: format!("{s:?} is not a job: give coarse, a shard's index, or merge"),
                }),
        }
    }
}

impl std::fmt::Display for Job {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Coarse => f.write_str("coarse"),
            Self::Shard(i) => write!(f, "shard-{i:04}"),
            Self::Merge => f.write_str("merge"),
        }
    }
}

/// What one coarse job or data shard did.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct JobReport {
    /// `coarse`, or `shard-` and the shard's index.
    pub job: String,
    /// Tiles in its archive.
    pub tiles: usize,
    /// Wall seconds it took, in the run that built it.
    pub duration_secs: f64,
    /// Its warnings and counters.
    pub diagnostics: Vec<Diagnostic>,
}

/// What [`build`] did.
#[derive(Debug, Clone, Serialize)]
#[non_exhaustive]
pub struct ShardedReport {
    /// The coarse job, then the data shards.
    pub jobs: Vec<JobReport>,
    /// The merge, whose counts are the output's.
    pub merge: MergeReport,
    /// The jobs' diagnostics, added up.
    pub diagnostics: Vec<Diagnostic>,
    /// Wall seconds of this run.
    pub duration_secs: f64,
}

/// The diagnostics of `jobs` as one run's: the shards repeat what the coarse
/// job's plan says, and any advice.
fn added_up(jobs: &[JobReport]) -> Vec<Diagnostic> {
    let all = Diagnostics::silent();
    let events = |(i, job): (usize, &JobReport)| -> Vec<_> {
        job.diagnostics.iter().map(|e| (i, e.clone())).collect()
    };
    for (i, event) in jobs.iter().enumerate().flat_map(events) {
        match event {
            Diagnostic::SavedPlan { .. } => {}
            Diagnostic::EmptyLevels { .. } if i > 0 => {}
            _ if event.is_fact() => all.once(event),
            _ => all.record(event),
        }
    }
    all.snapshot()
}

/// `build.json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Build {
    format_version: u32,
    input: PathBuf,
    /// `input` lists the inputs, and its relative paths start here.
    manifest: Option<PathBuf>,
    output: PathBuf,
    /// What the jobs run. The finest zoom is settled.
    options: TilesOptions,
    // The option fields that `options` does not serialize.
    thinning_base_zoom: Option<u8>,
    cell_bands: Vec<CellBand>,
    /// The input and options as this build found them, the cut included.
    fingerprint: Fingerprint,
}

/// A prepared build directory.
#[derive(Debug)]
pub struct Prepared {
    dir: PathBuf,
    build: Build,
    cut: ShardPlan,
    /// Held by the run that prepared the build, so that it is the only one.
    lock: Option<std::fs::File>,
}

fn refused(dir: &Path, what: impl std::fmt::Display) -> TilesError {
    TilesError::Sharded(ShardedError::Directory {
        dir: dir.to_path_buf(),
        what: what.to_string(),
    })
}

/// Write `text` to `dir`/`name`, whole or not at all.
fn publish(dir: &Path, name: &str, text: &str) -> Result<(), TilesError> {
    let io = |e: std::io::Error| refused(dir, format!("cannot write {name}: {e}"));
    let temp = crate::atomic_output::reserve_path(".tylertoo-build-", ".json", Some(dir));
    let temp = temp.map_err(io)?;
    std::fs::write(&temp, text).map_err(io)?;
    std::fs::rename(&temp, dir.join(name)).map_err(io)
}

/// Whether a build wrote the entry `name` of its directory.
fn is_ours(name: &str) -> bool {
    let job = name.split_once('.').map_or(name, |(job, _)| job);
    let shard = job.strip_prefix("shard-");
    [BUILD, SHARDS, PLAN].contains(&name)
        || name.starts_with(".tylertoo-")
        // The merge's, if it was stopped.
        || name.starts_with("tylertoo-spool-")
        || (job == "coarse" || shard.is_some_and(|i| i.bytes().all(|b| b.is_ascii_digit())))
            && ["pmtiles", "pmtiles.partial", "json", "log"]
                .iter()
                .any(|end| name.strip_prefix(job) == Some(&format!(".{end}")))
}

impl Build {
    fn input(&self) -> TilesInput {
        match &self.manifest {
            Some(dir) => TilesInput::ManifestIn {
                manifest: self.input.clone(),
                dir: dir.clone(),
            },
            None => TilesInput::Path(self.input.clone()),
        }
    }

    /// The options, with the fields serde leaves out.
    fn options(&self) -> TilesOptions {
        let mut options = self.options.clone();
        options.convert.auto_max_zoom = false;
        options.convert.max_zoom_unset = false;
        options.convert.thinning_base_zoom = self.thinning_base_zoom;
        options.cell_bands.clone_from(&self.cell_bands);
        options
    }

    fn load(dir: &Path) -> Result<Self, TilesError> {
        let text = std::fs::read_to_string(dir.join(BUILD))
            .map_err(|e| refused(dir, format!("cannot read {BUILD}: {e}")))?;
        let damaged = |e: serde_json::Error| refused(dir, format!("{BUILD} is damaged: {e}"));
        let version = serde_json::from_str::<serde_json::Value>(&text).map_err(damaged)?;
        let version = version["format_version"].as_u64();
        if version != Some(FORMAT_VERSION.into()) {
            return Err(refused(
                dir,
                "another version of tylertoo made it; use that one, or remove the directory",
            ));
        }
        let build: Self = serde_json::from_str(&text).map_err(damaged)?;
        let now = env!("CARGO_PKG_VERSION");
        if build.fingerprint.tylertoo_version != now {
            return Err(refused(
                dir,
                format!(
                    "tylertoo {} made it, and this is {now}; use that one, or remove the directory",
                    build.fingerprint.tylertoo_version
                ),
            ));
        }
        Ok(build)
    }

    /// What must not change between two runs of one build: all but how much
    /// of the machine a run may use.
    fn identity(&self) -> serde_json::Value {
        let mut same = self.clone();
        let free = crate::ConvertOptions::default();
        let convert = &mut same.options.convert;
        convert.profile = free.profile;
        convert.workers = free.workers;
        convert.memory_limit = free.memory_limit;
        convert.spill_dir = free.spill_dir;
        let mut same = serde_json::to_value(&same).expect("it was read from JSON");
        // The fingerprint names the inputs that a manifest comes to.
        same["fingerprint"].take();
        same["manifest"] = self.manifest.is_some().into();
        same
    }
}

/// The first field in which `a` and `b` differ, as a dotted path.
fn first_difference(a: &serde_json::Value, b: &serde_json::Value) -> Option<String> {
    use serde_json::Value;
    if a == b {
        return None;
    }
    if let (Value::Object(a), Value::Object(b)) = (a, b) {
        for key in a.keys().chain(b.keys()) {
            let of = |map: &serde_json::Map<String, Value>| map.get(key).cloned();
            let found =
                first_difference(&of(a).unwrap_or(Value::Null), &of(b).unwrap_or(Value::Null));
            if let Some(rest) = found {
                return Some(if rest.is_empty() {
                    key.clone()
                } else {
                    format!("{key}.{rest}")
                });
            }
        }
    }
    Some(String::new())
}

/// The options a sharded build cannot honour.
fn check_conflicts(options: &TilesOptions, input: &TilesInput) -> Result<(), ConfigError> {
    let one_job = "it is for one job of a build, and --shards runs them all";
    let conflicts = [
        ("--shard", options.shard.is_some(), one_job),
        ("--save-plan", options.convert.save_plan.is_some(), one_job),
        ("--plan", options.convert.plan.is_some(), one_job),
        ("--tile-range", options.export.tile_range.is_some(), one_job),
        (
            "--keep-overview",
            options.keep_overview.is_some(),
            "each job has an overview of its own",
        ),
        (
            "--generate-variable-depth-tile-pyramid",
            options.export.variable_depth,
            "no job sees the whole pyramid",
        ),
        (
            "--gsd",
            matches!(options.convert.levels, LevelPlan::Gsds(_)),
            "the shards split a range of zooms",
        ),
        (
            "an INPUT URL with a query",
            matches!(input, TilesInput::Path(p) if {
                let input = p.to_string_lossy();
                crate::input::url_scheme(&input).is_some() && input.contains('?')
            }),
            "the build directory would hold its signature; list the URL in a --files-from \
             manifest",
        ),
    ];
    match conflicts.into_iter().find(|(_, given, _)| *given) {
        Some((option, _, reason)) => Err(ConfigError::ShardsConflict { option, reason }),
        None => Ok(()),
    }
}

fn absolute(path: &Path) -> PathBuf {
    if crate::input::url_scheme(&path.to_string_lossy()).is_some() {
        return path.to_path_buf();
    }
    std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf())
}

/// Make the build directory of `input` to `output`, or go on with the one
/// that is there, which must be of the same build.
///
/// # Errors
///
/// [`ConfigError`] for options that some job of the build would refuse,
/// [`ShardedError::Directory`] for a directory of another build, and the
/// input's own errors.
pub fn prepare(
    input: &TilesInput,
    output: &Path,
    options: &TilesOptions,
    sharded: &ShardedOptions,
) -> Result<Prepared, TilesError> {
    check_conflicts(options, input)?;
    crate::atomic_output::check_writable(output)?;
    let mut options = options.settled().into_owned();
    options.validate()?;
    if options.layer_column.is_none() && options.layer_name.is_none() {
        options.layer_name = Some(input.derive_layer_name());
    }
    let input = match input {
        TilesInput::Path(p) => TilesInput::Path(absolute(p)),
        TilesInput::Manifest(p) => TilesInput::ManifestIn {
            manifest: absolute(p),
            dir: absolute(Path::new(".")),
        },
        TilesInput::ManifestIn { manifest, dir } => TilesInput::ManifestIn {
            manifest: absolute(manifest),
            dir: absolute(dir),
        },
    };
    for path in [&mut options.convert.spill_dir].into_iter().flatten() {
        *path = absolute(path);
    }
    if let Some(crate::MaskSource::Path(path)) = &mut options.convert.mask {
        *path = absolute(path);
    }

    // `--max-zoom auto` is settled once, for every job.
    let source = input.source().map_err(TilesError::Convert)?;
    let named = with_first_names(&source, &options)?;
    let auto = std::borrow::Cow::Borrowed(&named.convert);
    let settled = resolve_on_source(&source, None, auto)?.into_owned();
    options.convert.levels = settled.levels.clone();
    options.convert.auto_max_zoom = false;
    options.convert.thinning_base_zoom = settled.thinning_base_zoom;

    let dir = sharded.dir.clone().unwrap_or_else(|| {
        let mut dir = output.as_os_str().to_owned();
        dir.push(".build");
        dir.into()
    });
    let dir = absolute(&dir);
    let cut = ShardPlan::compute(&source, sharded.pivot_zoom, sharded.shards)
        .map_err(TilesError::Shard)?;
    if let LevelPlan::ZoomRange { max_zoom, .. } = options.convert.levels {
        cut.check_max_zoom(max_zoom, &dir.join(SHARDS))
            .map_err(TilesError::Shard)?;
    }
    let (path, manifest) = match input {
        TilesInput::Path(p) | TilesInput::Manifest(p) => (p, None),
        TilesInput::ManifestIn { manifest, dir } => (manifest, Some(dir)),
    };
    let mut run = settled;
    run.shard_plan_digest = Some(cut.cut_digest_hex());
    let build = Build {
        format_version: FORMAT_VERSION,
        manifest,
        input: path,
        output: absolute(output),
        thinning_base_zoom: options.convert.thinning_base_zoom,
        cell_bands: options.cell_bands.clone(),
        fingerprint: Fingerprint::capture(&source, None, &run, "shards")
            .map_err(TilesError::Convert)?,
        options,
    };
    drop(source);
    let mut prepared = Prepared {
        dir,
        build,
        cut,
        lock: None,
    };
    prepared.check_jobs()?;
    if prepared.build.options.export.coverage_fill {
        log::warn!(
            target: USER_WARNING_LOG_TARGET,
            "--coverage-fill fills only the zooms below --pivot {} in a sharded build",
            sharded.pivot_zoom
        );
    }
    prepared.write()?;
    Ok(prepared)
}

impl Prepared {
    /// The build directory.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// The cut.
    pub fn cut(&self) -> &ShardPlan {
        &self.cut
    }

    fn archive(&self, job: Job) -> PathBuf {
        self.dir.join(format!("{job}.pmtiles"))
    }

    /// Whether `job` published an archive.
    fn is_done(&self, job: Job) -> bool {
        ArchiveIndex::open(&self.archive(job)).is_ok()
    }

    /// The coarse job, then the data shards.
    fn jobs(&self) -> impl Iterator<Item = Job> {
        std::iter::once(Job::Coarse).chain((0..self.cut.shards()).map(Job::Shard))
    }

    /// The options of the coarse job or of a data shard.
    fn options(&self, job: Job) -> Result<TilesOptions, TilesError> {
        let mut options = self.build.options();
        let cut = self.dir.join(SHARDS);
        let plan = Some(self.dir.join(PLAN));
        let role = match job {
            Job::Shard(index) => {
                options.convert.plan = plan;
                ShardRole::Shard {
                    index,
                    shards: self.cut.shards(),
                }
            }
            _ => {
                options.convert.save_plan = plan;
                ShardRole::Coarse
            }
        };
        options.shard = Some(TilesShard::new(
            role,
            self.cut.range_for(role, &cut).map_err(TilesError::Shard)?,
            self.cut.pivot_zoom,
            self.cut.cut_digest_hex(),
            Some(ShardBinding::new(self.cut.clone(), cut)),
        ));
        Ok(options)
    }

    /// Refuse now what a job of the build would refuse later.
    fn check_jobs(&self) -> Result<(), TilesError> {
        let LevelPlan::ZoomRange { min_zoom, .. } = self.build.options.convert.levels else {
            return Ok(());
        };
        if self.cut.pivot_zoom <= min_zoom {
            return Err(ConfigError::PivotAtMinZoom {
                pivot: self.cut.pivot_zoom,
                min_zoom,
            }
            .into());
        }
        for job in [Job::Coarse, Job::Shard(0)] {
            let mut options = self.options(job)?;
            if options.layer_column.is_none() {
                // The check looks for the files, which are not there yet.
                (options.convert.plan, options.convert.save_plan) = (None, None);
            }
            options.validate_for(Run::Tiles)?;
        }
        // A field this build could not pass on would change its tiles.
        let text = serde_json::to_string(&self.build)
            .map_err(|e| refused(&self.dir, format!("cannot write {BUILD}: {e}")))?;
        let read = serde_json::from_str::<Build>(&text)
            .map_err(|e| refused(&self.dir, format!("cannot read {BUILD} back: {e}")))?;
        if format!("{:?}", read.options()) != format!("{:?}", self.build.options()) {
            return Err(refused(
                &self.dir,
                format!("{BUILD} cannot hold these options"),
            ));
        }
        Ok(())
    }

    fn write(&mut self) -> Result<(), TilesError> {
        let dir = &self.dir;
        let io = |e: std::io::Error| refused(dir, e);
        match std::fs::create_dir(dir) {
            Err(e) if e.kind() != std::io::ErrorKind::AlreadyExists => {
                return Err(refused(dir, format!("cannot create it: {e}")));
            }
            _ => {}
        }
        if dir.join(BUILD).exists() {
            let there = Build::load(dir)?;
            let run = &self.build.fingerprint;
            let same = there.fingerprint.verify_with(run, SelectionRule::Identical);
            let differs = match same {
                Err(e) => Some(e.to_string()),
                Ok(()) => first_difference(&there.identity(), &self.build.identity())
                    .map(|field| format!("{field} is not what it was")),
            };
            if let Some(differs) = differs {
                return Err(refused(
                    dir,
                    format!(
                        "it holds a build of other input or options: {differs}. Remove the \
                         directory to start over, or name another with --shard-dir"
                    ),
                ));
            }
        } else {
            for entry in std::fs::read_dir(dir).map_err(io)? {
                let name = entry.map_err(io)?.file_name();
                if !name.to_string_lossy().starts_with(".tylertoo-") {
                    let what = format!("it is not a build directory, and it holds {name:?}");
                    return Err(refused(dir, what));
                }
            }
        }
        self.lock = Some(lock(dir, ".tylertoo-lock", "another run is building it")?);
        let text = serde_json::to_string_pretty(&self.build)
            .map_err(|e| refused(dir, format!("cannot write {BUILD}: {e}")))?;
        publish(dir, BUILD, &text)?;
        let cut = serde_json::to_string_pretty(&self.cut)
            .map_err(|e| refused(dir, format!("cannot write {SHARDS}: {e}")))?;
        publish(dir, SHARDS, &cut)
    }

    /// The build that [`prepare`] left in `dir`.
    ///
    /// # Errors
    ///
    /// [`ShardedError::Directory`] if `dir` holds none that this tylertoo made.
    pub fn open(dir: &Path) -> Result<Self, TilesError> {
        let dir = absolute(dir);
        let build = Build::load(&dir)?;
        let cut = ShardPlan::load(&dir.join(SHARDS)).map_err(TilesError::Shard)?;
        Ok(Self {
            dir,
            build,
            cut,
            lock: None,
        })
    }

    /// The names of the jobs, in an order that builds the output.
    pub fn job_names(&self) -> Vec<String> {
        let jobs = self.jobs().chain([Job::Merge]);
        jobs.map(|job| job.to_string()).collect()
    }

    /// The memory profile and limit of the build's options.
    pub fn memory(&self) -> (crate::MemoryProfile, Option<usize>) {
        let convert = &self.build.options.convert;
        (convert.profile, convert.memory_limit)
    }

    /// Run one job of the build (`tylertoo shard-job`). A job whose archive is
    /// there does nothing.
    ///
    /// # Errors
    ///
    /// The job's own, and [`ShardedError::NotReady`] for one that comes
    /// too early.
    pub fn run_job(mut self, job: Job, resources: JobResources) -> Result<JobOutcome, TilesError> {
        if resources.supervised {
            exit_with_supervisor();
            crate::overview::memory_limit::set_memory_share();
        }
        let convert = &mut self.build.options.convert;
        convert.workers = resources.workers.or(convert.workers);
        convert.memory_limit = resources.memory_limit.or(convert.memory_limit);
        match job {
            Job::Merge => Ok(JobOutcome::Merged(self.merge()?, self.build.output)),
            job => Ok(JobOutcome::Tiled(self.tile(job, &mut ())?)),
        }
    }

    /// Hold `job`, whose files have fixed names, for this process.
    fn hold(&self, job: Job) -> Result<std::fs::File, TilesError> {
        let busy = format!("another process is running {job}");
        lock(&self.dir, &format!(".tylertoo-{job}.lock"), &busy)
    }

    /// Run the coarse job or a data shard, unless its archive is there.
    fn tile(&self, job: Job, observer: &mut dyn TilesObserver) -> Result<JobReport, TilesError> {
        let _held = self.hold(job)?;
        if self.is_done(job) {
            log::info!("[tiles] {job} is already built");
            return Ok(self.report(job));
        }
        let options = self.options(job)?;
        if job != Job::Coarse && !self.is_done(Job::Coarse) {
            let missing = vec![Job::Coarse.to_string()];
            return Err(ShardedError::NotReady { missing }.into());
        }
        let start = Instant::now();
        let archive = self.archive(job);
        let outcome =
            convert_to_pmtiles_observed(&self.build.input(), &archive, &options, observer)?;
        let (tiles, diagnostics) = match outcome {
            TilesOutcome::Converted(r) => {
                let mut all = r.convert.diagnostics;
                all.extend(r.export.diagnostics);
                (r.export.total_tiles, all)
            }
            TilesOutcome::EmptyShard(e) | TilesOutcome::EmptyCoarse(e) => {
                (e.total_tiles, e.diagnostics)
            }
            TilesOutcome::Layered(r) => {
                let mut all = r.diagnostics;
                for layer in r.layers {
                    all.extend(layer.report.convert.diagnostics);
                    all.extend(layer.report.export.diagnostics);
                }
                (r.total_tiles, all)
            }
        };
        let report = JobReport {
            job: job.to_string(),
            tiles,
            duration_secs: start.elapsed().as_secs_f64(),
            diagnostics,
        };
        let text = serde_json::to_string(&report)
            .map_err(|e| refused(&self.dir, format!("cannot write {job}.json: {e}")))?;
        publish(&self.dir, &format!("{job}.json"), &text)?;
        Ok(report)
    }

    /// The report `job` left. The archive is what counts: a job that was
    /// stopped between the two has no more to say.
    fn report(&self, job: Job) -> JobReport {
        std::fs::read_to_string(self.dir.join(format!("{job}.json")))
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or(JobReport {
                job: job.to_string(),
                tiles: 0,
                duration_secs: 0.0,
                diagnostics: Vec::new(),
            })
    }

    /// Join the archives into the output, then remove the build.
    fn merge(&self) -> Result<MergeReport, TilesError> {
        let _held = self.hold(Job::Merge)?;
        let missing: Vec<_> = (self.jobs())
            .filter(|job| !self.is_done(*job))
            .map(|job| job.to_string())
            .collect();
        if !missing.is_empty() {
            return Err(ShardedError::NotReady { missing }.into());
        }
        let parts: Vec<_> = self.jobs().map(|job| self.archive(job)).collect();
        let merged = merge_shards(
            &parts,
            &self.build.output,
            &MergeOptions {
                work_dir: Some(self.dir.clone()),
                metadata: self.build.options.export.metadata.clone(),
            },
        )
        .map_err(|e| TilesError::MergeShards(Box::new(e)))?;
        self.remove();
        Ok(merged)
    }

    /// Remove what the build wrote, and its directory if that empties it.
    fn remove(&self) {
        let remove = || -> std::io::Result<()> {
            for entry in std::fs::read_dir(&self.dir)? {
                let entry = entry?;
                if !is_ours(&entry.file_name().to_string_lossy()) {
                    continue;
                }
                if entry.file_type()?.is_dir() {
                    std::fs::remove_dir_all(entry.path())?;
                } else {
                    std::fs::remove_file(entry.path())?;
                }
            }
            std::fs::remove_dir(&self.dir)
        };
        if let Err(e) = remove() {
            log::warn!(
                "[tiles] the archive is finished, but {} was not removed: {e}",
                self.dir.display()
            );
        }
    }
}

/// What [`Prepared::run_job`] did.
#[derive(Debug)]
pub enum JobOutcome {
    /// The coarse job or a data shard.
    Tiled(JobReport),
    /// The merge, and the output it wrote.
    Merged(MergeReport, PathBuf),
}

/// What a job may use of its machine, in place of the build's own settings.
#[derive(Debug, Clone, Copy, Default)]
pub struct JobResources {
    /// Worker threads.
    pub workers: Option<usize>,
    /// Memory in bytes.
    pub memory_limit: Option<usize>,
    /// [`build`] runs the job beside others: `memory_limit` is its share, and
    /// it ends when `build` does.
    pub supervised: bool,
}

/// Build `prepared` on this machine: the coarse job, the data shards, several
/// at once, and the merge. `program` runs `tylertoo`; each shard is a process
/// of its own, `program shard-job DIR I`.
///
/// # Errors
///
/// The coarse job's and the merge's own, and [`ShardedError::Shards`] once
/// every shard has run.
pub fn build(
    prepared: &Prepared,
    program: &[OsString],
    observer: &mut dyn TilesObserver,
) -> Result<ShardedReport, TilesError> {
    let start = Instant::now();
    let coarse = prepared.tile(Job::Coarse, observer)?;
    observer.job_finished(&coarse);
    let warned = coarse.diagnostics.iter().map(ToString::to_string).collect();
    run_shards(prepared, program, warned, observer)?;
    let mut jobs = vec![coarse];
    jobs.extend((0..prepared.cut.shards()).map(|i| prepared.report(Job::Shard(i))));
    Ok(ShardedReport {
        diagnostics: added_up(&jobs),
        jobs,
        merge: prepared.merge()?,
        duration_secs: start.elapsed().as_secs_f64(),
    })
}

/// Hold `dir`/`name` for this process, where the filesystem has locks. `busy`
/// says who else holds it.
fn lock(dir: &Path, name: &str, busy: &str) -> Result<std::fs::File, TilesError> {
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join(name))
        .map_err(|e| refused(dir, e))?;
    match file.try_lock() {
        Err(std::fs::TryLockError::WouldBlock) => Err(refused(dir, busy)),
        _ => Ok(file),
    }
}

/// A running shard. Dropping it stops the process.
struct Running {
    index: usize,
    child: Child,
}

impl Drop for Running {
    fn drop(&mut self) {
        // Already gone unless the supervisor is leaving early.
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn run_shards(
    prepared: &Prepared,
    program: &[OsString],
    mut warned: BTreeSet<String>,
    observer: &mut dyn TilesObserver,
) -> Result<(), TilesError> {
    let mut waiting: Vec<usize> = (0..prepared.cut.shards())
        .rev()
        .filter(|&i| !prepared.is_done(Job::Shard(i)))
        .collect();
    if waiting.is_empty() {
        return Ok(());
    }
    let memory = crate::overview::memory_limit::probe_preflight_memory_limit().map(|m| m.bytes);
    let fit = memory.map_or(MAX_AT_ONCE, |m| {
        usize::try_from(m / MIN_SHARE_BYTES).unwrap_or(MAX_AT_ONCE)
    });
    let at_once = waiting.len().min(MAX_AT_ONCE).min(fit).max(1);
    let cores = crate::overview::convert::run_cores().unwrap_or(1);
    let workers = (cores / at_once).max(1).to_string();
    let mut job_args = vec!["--supervised".to_owned(), "--workers".to_owned(), workers];
    if let Some(memory) = memory {
        job_args.extend([
            "--memory-limit".to_owned(),
            (memory / at_once as u64).to_string(),
        ]);
    }
    log::info!(
        "[tiles] {} data shard(s), {at_once} at once, each with {}",
        waiting.len(),
        job_args[1..].join(" ")
    );
    let mut running: Vec<Running> = Vec::new();
    let mut failed = Vec::new();
    loop {
        while running.len() < at_once {
            let Some(index) = waiting.pop() else { break };
            running.push(start_shard(prepared, index, &job_args, program)?);
        }
        if running.is_empty() {
            break;
        }
        let mut finished = Vec::new();
        for (at, shard) in running.iter_mut().enumerate() {
            let status = shard.child.try_wait().map_err(ConvertError::Io);
            if let Some(status) = status.map_err(TilesError::Convert)? {
                finished.push((at, status));
            }
        }
        for (at, status) in finished.into_iter().rev() {
            let index = running.swap_remove(at).index;
            if status.success() && prepared.is_done(Job::Shard(index)) {
                let report = prepared.report(Job::Shard(index));
                // The shard warned in its own log.
                for event in report.diagnostics.iter().filter(|d| d.is_user_warning()) {
                    if warned.insert(event.to_string()) {
                        log::warn!(target: USER_WARNING_LOG_TARGET, "{event}");
                    }
                }
                observer.job_finished(&report);
                continue;
            }
            let log = log_path(prepared, index);
            let why = last_line(&log).unwrap_or_else(|| status.to_string());
            log::error!("[tiles] shard {index} failed: {why}");
            failed.push(ShardFailure {
                shard: index,
                why,
                log,
            });
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    if failed.is_empty() {
        return Ok(());
    }
    failed.sort_by_key(|f| f.shard);
    let shards = prepared.cut.shards();
    Err(ShardedError::Shards { failed, shards }.into())
}

fn log_path(prepared: &Prepared, index: usize) -> PathBuf {
    prepared.dir.join(format!("{}.log", Job::Shard(index)))
}

fn start_shard(
    prepared: &Prepared,
    index: usize,
    job_args: &[String],
    program: &[OsString],
) -> Result<Running, TilesError> {
    let cannot =
        |e: std::io::Error| refused(&prepared.dir, format!("cannot start shard {index}: {e}"));
    let log = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(log_path(prepared, index))
        .map_err(cannot)?;
    let (name, before) = (program.split_first())
        .ok_or_else(|| cannot(std::io::Error::other("no program to run it")))?;
    let child = Command::new(name)
        .args(before)
        .arg("shard-job")
        .arg(&prepared.dir)
        .arg(index.to_string())
        .args(job_args)
        // The pipe closes when this process ends, however it does.
        .stdin(Stdio::piped())
        .stdout(log.try_clone().map_err(cannot)?)
        .stderr(log)
        .spawn()
        .map_err(cannot)?;
    Ok(Running { index, child })
}

/// End this process when standard input closes: the supervisor is gone.
fn exit_with_supervisor() {
    std::thread::spawn(|| {
        let _ = std::io::stdin().read_to_end(&mut Vec::new());
        std::process::exit(1);
    });
}

/// The last line of a log that says anything.
fn last_line(log: &Path) -> Option<String> {
    let bytes = std::fs::read(log).ok()?;
    let tail = String::from_utf8_lossy(&bytes[bytes.len().saturating_sub(4096)..]).into_owned();
    let line = tail.lines().rev().find(|line| !line.trim().is_empty())?;
    Some(line.trim().to_owned())
}

#[cfg(test)]
mod tests;
