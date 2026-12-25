//! Shared conversion stages for Parquet and cached in-memory batch sources.
//!
//! `run_stages` and the plan-only entry point share preflight, the immutable
//! `Pass1Ctx` scan, assignment and carrier construction. Writer setup and the
//! final report have one owner here. Storage differences are implementations
//! of `super::source::BatchSource`; they do not select a second algorithm.
//!
//! Pass 1 keeps the columnar `FeatureTable`, ranking/ladder/cluster scratch,
//! and bounded coalescing geometry. Pass 2 consumes the row-indexed winner
//! table and streams or spills generalized batches using `super::pipeline`.
//! The per-run `MemoryBudget` supplies every phase's memory snapshot.

use super::pipeline::BufferOptions;
use std::cell::Cell;
use std::collections::HashSet;
use std::fs::File;
use std::path::Path;
use std::sync::atomic::{self, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, Sender};

use arrow_array::{Array, RecordBatch, UInt32Array};
use arrow_schema::{DataType, Field, Schema};
use arrow_select::take::take;
use geo::{Area, Geometry};
use geo_traits::to_geo::ToGeoGeometry;
use geoarrow::array::from_arrow_array;
use geoarrow_array::GeoArrowArrayAccessor;
use rayon::prelude::*;

use crate::batch_processor::{
    extract_geometries_from_array, visit_geoarrow_array, GeoArrowVisitor,
};
use crate::input_set::{ConvertSource, RowGroupSelection};

use super::accumulate::{level_accumulates, tiny_polygon_carriers, AccumulateLevel, CarrierRows};
use super::assign::{
    apply_density_budget, assign_levels_bounded, AssignFeature, FeatureKind, FeatureTable,
    NO_ENTRY_LEVEL,
};
use super::assign_stream::{AssignPath, ChunkRef, StreamAssigned, StreamAssigner};
use super::cluster::{ClusterEntry, ClusterTables};
use super::coalesce::{
    chain_stage_resident_bytes, collected_line_bytes, CoalesceInput, ExactChains,
    CHAIN_STAGE_TRANSIENT_FACTOR,
};
use super::config::ValidatedConfig;
use super::convert::{
    apply_cluster_columns, apply_coalesced_count, build_generalization, build_geometry_column,
    build_level_batch, class_ranking_provenance, cluster_category_column, coalesce_effective,
    coalesce_table_merged, coalesced_count_column, count_vertices, extract_class_ranks,
    extract_numeric_values, extract_sort_keys, fill_level_bytes, mixed_geometry_field,
    overture_road_ranking, record_coalesce_merged, record_level_outcome, resolve_pass_read_workers,
    resolve_reserved_column_collisions, scan_feature_traits, take_chain_geometry,
    validate_cluster_schema, validate_coalesce_schema, warn_plan_skipped_levels, BboxQuery,
    BboxTallies, ClassRanking, CoalesceTable, ConvertError, ConvertOptions, ConvertReport,
    GroupInterner, LevelReport, PlanLevelReport, PlanReport, SkippedLevelReport,
    KNOWN_ROAD_CLASSES, ROAD_VOCAB_MIN_DISTINCT,
};
use super::entry::RowLevels;
use super::junction::{JunctionNodes, Occurrence};
use super::level::{ClusterCategories, Crs, EntryZoomProvenance, Mode, RankingProvenance};
use super::levels::writer::{GroupCap, Layout, LevelsWriter, LevelsWriterOptions};
use super::levels::FileLevel;
use super::memory::{Grant, MemoryBudget, MemoryPhase, Price, PriceBasis};
use super::pass2::{ClusterColumns, RowLevel, RowPass};
use super::pipe::{for_each_window_on_pool, scoped_pipe, split_in_flight, WindowStats};
use super::pipeline;
use super::plan_state::{ConvertPlan, Fingerprint, PlanTotals, SelectionRule};
use super::procmem::{
    cgroup_json, proc_status_json, read_cgroup_mem, read_proc_status, CgroupMem, ProcStatusMem,
};
use super::procstat::{cpu_times, read_proc_io, ProcIo};
#[cfg(test)]
use super::read::read_in_order;
use super::read::{
    footer_price, grant_read_ahead, read_batch_price, FooterPrice, ReadFlow, ReadPass, ReadTuning,
};
#[cfg(test)]
use super::simplify::CollapseMode;
use super::simplify::{
    carrier_square, simplify_cascade_pinned, CascadeFold, CascadeStep, FoldStep, Representation,
    Simplified, SimplifyOptions,
};
use super::source::BatchSource;
#[cfg(test)]
use super::source::MemorySource;
use super::writer::{
    recv_in_pool, LevelSpec, LevelWriteOutcome, OverviewWriter, OverviewWriterOptions,
};
use crate::resolved_schema::ResolvedSchema;

struct ScanCollection {
    collect_lines: LineCollect,
    want_areas: bool,
    /// #802: collect polygon vertex occurrences for the junction pins (only
    /// when polygons simplify: duplicating mode, `--simplify-factor` > 0).
    junctions: bool,
}

struct Pass1Keys<'a> {
    explicit_keys: &'a mut Vec<Option<f64>>,
    confidence_keys: &'a mut Vec<Option<f64>>,
    explicit_interner: &'a mut GroupInterner,
    explicit_groups: &'a mut Vec<u32>,
    acc_cols: &'a [usize],
    acc_values: &'a mut [Vec<Option<f64>>],
    ladder_values: &'a mut Vec<Option<f64>>,
    /// `--cluster-categories` (#827).
    category: Option<&'a mut RowCategories>,
    /// The budget the category interner is charged to, and the feature
    /// table's bytes already resident.
    budget: (&'a MemoryBudget, u64),
    /// Whether the row-indexed ranking keys and class groups are kept. A
    /// streamed assignment (#928) never reads them: its lines run only under
    /// the size fallback, and its polygons never contest a cell. The vocab
    /// scan still runs, so the ranking provenance is unchanged.
    retain_keys: bool,
}

struct Pass1Accum<'a> {
    features: &'a mut FeatureTable,
    tally: &'a mut super::convert::BboxTally,
    areas: &'a mut Vec<f32>,
    lines: &'a mut LineScratch,
    point_count: &'a mut usize,
    skipped_rows: &'a mut usize,
    /// #802: each chunk's polygon vertex occurrences, for the junction pins.
    junctions: &'a mut Vec<Vec<Occurrence>>,
    /// #928: the batch's chunks held for the streamed assignment, in place
    /// of `features`.
    stream: Option<&'a mut Vec<StreamChunk>>,
}

/// #928: one scan chunk held for [`StreamAssigner::push_batch`]: its
/// features, areas, first row and row count.
type StreamChunk = (FeatureTable, Vec<f32>, usize, usize);

/// #928: run `scan` over this batch's chunk `ranges` while the held batch
/// is assigned, then empty `held` for this batch's chunks. Batches assign
/// one after another; overlapping each with the next scan hides most of it.
///
/// # Errors
///
/// The held batch's assignment error, which comes first in row order.
fn scan_and_assign<T: Send>(
    ctx: &Pass1Ctx<'_>,
    stream: Option<&mut StreamAssigner>,
    held: &mut Vec<StreamChunk>,
    ranges: &[(usize, usize)],
    scan: impl Fn(&(usize, usize)) -> T + Sync + Send,
) -> Result<Vec<T>, ConvertError> {
    let (scanned, assigned) = rayon::join(
        || ranges.par_iter().map(scan).collect(),
        || push_held(stream, held, ctx),
    );
    assigned?;
    held.clear();
    Ok(scanned)
}

/// #928: assign the held batch, if the streamed path is on, record the
/// warning that its maps outgrew the preflight's prediction, and stop once
/// they outgrow the memory budget.
fn push_held(
    stream: Option<&mut StreamAssigner>,
    held: &[StreamChunk],
    ctx: &Pass1Ctx<'_>,
) -> Result<(), ConvertError> {
    let Some(stream) = stream else {
        return Ok(());
    };
    let refs: Vec<ChunkRef<'_>> = held
        .iter()
        .map(|(f, a, b, r)| (f, a.as_slice(), *b, *r))
        .collect();
    let pushed = stream.push_batch(&refs, ctx.budget);
    if let Some(warning) = stream.take_warning() {
        ctx.diagnostics.once(warning);
    }
    pushed
}

struct WriterProvenance<'a> {
    ranking_provenance: RankingProvenance,
    renames: &'a [(String, String)],
}

struct Pass2Inputs<'a> {
    source: &'a dyn BatchSource,
    options: &'a ConvertOptions,
    selected_row_groups: Option<&'a RowGroupSelection>,
    in_flight_batches: usize,
    out_schema: &'a Schema,
    num_rows: usize,
    geom_bytes: u64,
    /// What the footers say pass 2 decodes ([`footer_price`]).
    footer: Option<FooterPrice>,
    /// The writer's row-group encode grant (#817 B1: the drain widens it).
    encode: Grant,
    /// What one more drain encode holds ([`encode_price`] at a WKB chunk).
    drain_slot_bytes: u64,
    /// Where the buffered levels go, decided once before pass 2.
    backing: pipeline::SinkBacking,
}

struct AssignmentInputs<'a> {
    features: &'a mut FeatureTable,
    acc_values: Vec<Vec<Option<f64>>>,
    categories: Option<RowCategories>,
    areas: Vec<f32>,
    coalesce_scratch: Option<CoalesceScratch>,
    line_tally: (usize, u64),
    num_rows: usize,
}

struct CoalescePlan<'a> {
    planned: &'a [EmitLevel],
    kept: usize,
    finest: usize,
    options: &'a ConvertOptions,
}

struct CoalesceCountPlan<'a> {
    level_specs: &'a [(f64, Option<u8>)],
    finest: usize,
    options: &'a ConvertOptions,
    wave: usize,
}

pub(super) struct StreamRead<'a> {
    pub(super) source: &'a dyn BatchSource,
    pub(super) read_tuning: ReadTuning,
    pub(super) in_flight: usize,
    /// The compute window granted from the run's budget ([`grant_pass2_read`]).
    pub(super) window: usize,
    pub(super) row_groups: Option<&'a RowGroupSelection>,
}

/// Row-indexed winner-table sentinel for rows with no feature (null, empty,
/// or non-finite geometry — skipped in pass 1). It matches no level in either
/// mode: [`super::convert::MAX_LEVELS`] caps the plan at 255 levels, so the
/// finest level index is at most 254.
pub(super) const UNASSIGNED_LEVEL: u8 = u8::MAX;

/// A level actually emitted to the output (levels with zero winners are
/// omitted and renumbered, spec §7.3, matching the in-memory path).
#[cfg_attr(test, derive(Clone, Debug))]
struct EmitLevel {
    /// Index in the *resolved* level plan (drives winner-table membership).
    orig: u8,
    gsd: f64,
    zoom: Option<u8>,
    /// Winner count — the writer's `level_row_hint` for row-group sizing.
    hint: usize,
}

/// Pass-2 execution strategy. Both produce byte-identical output; `Serial` is
/// the pre-#213 per-level-re-read reference, retained for differential testing.
#[derive(Clone, Copy)]
pub(crate) enum Pass2Strategy {
    /// One in-order re-read per level (the reference path).
    #[cfg(test)]
    Serial,
    /// Single-read pipelined engine ([`super::pipeline`]); the production path.
    Pipelined,
    /// Each row once, with what it draws at every level
    /// ([`super::pass2`], #840), for tiles of `extent` units.
    RowsOnce { layout: Layout, extent: u32 },
}

impl Pass2Strategy {
    /// How a run writes its overview: once a row, for tiles of `extent`
    /// units, and sorted for other readers if the file is `kept`.
    pub(crate) fn of(options: &ConvertOptions, kept: bool, extent: u32) -> Self {
        // Partitioning goes, with the engine it needs, once feature-once has
        // replaced both (#840).
        if options.mode == Mode::Partitioning {
            return Self::Pipelined;
        }
        let layout = if kept {
            Layout::Product
        } else {
            Layout::Working
        };
        Self::RowsOnce { layout, extent }
    }

    /// An overview written for its own sake, whatever will tile it.
    pub(crate) fn product(options: &ConvertOptions) -> Self {
        Self::of(options, true, super::export::DEFAULT_EXTENT)
    }
}

/// Streaming counterpart of [`super::convert::convert_to_overviews`], with an
/// explicit pass-2 [`Pass2Strategy`] (production uses `Pipelined`; tests pin
/// `Serial` to assert the pipelined engine is equivalent).
/// Pass 0 (#286/#287): stage the selected row groups to local disk up front so
/// the two passes below read from the spill, not the network.
///
/// One plan (#788) covers every part: the selected row groups' chunks of the
/// columns the conversion reads, fetched as range requests that are in
/// flight across parts at once, and sliced into the spill. This removes the
/// per-column-chunk serial re-fetch (#287) and the cold pass-2 re-fetch of
/// the property columns pass 1's projection skips (#286), and fetches no
/// excluded column (#400). Best-effort and no-op for local input: a failed
/// request is retried as its row groups, and what still fails is read by the
/// passes over the reader's lazy network path (the same bytes, uncoalesced),
/// so staging never regresses correctness.
///
/// The requests in flight hold their bytes in memory until they land, so
/// they are granted from the run's `budget` ([`stage_granted`]).
///
/// Returns the `pass0` record of the profile dump: `None` for local input,
/// or when staging stopped on an error (the warning says which).
fn stage_input_pass0(
    source: &ConvertSource,
    selected_row_groups: Option<&RowGroupSelection>,
    row_groups_read: usize,
    (budget, profile): (&mut MemoryBudget, super::level::MemoryProfile),
    diagnostics: &crate::diagnostics::Diagnostics,
) -> Option<Pass0Record> {
    if !source.is_remote() {
        return None;
    }
    // Rolling staging stages each read's windows as it goes
    // (`read::read_in_order`), never the whole input up front.
    if source.rolling_stage_window().is_some() {
        if let Err(e) = reserve_rolling_stage(source, selected_row_groups, None, budget, profile) {
            log::debug!("[convert] rolling staging could not be priced ({e})");
        }
        return None;
    }
    let t_stage = Instant::now();
    let staged = source.staging_plan(selected_row_groups).and_then(|plan| {
        let report = stage_granted(source, &plan, budget, profile)?;
        Ok((plan.bytes_to_stage(), report))
    });
    match staged {
        Ok((bytes_to_stage, report)) => {
            let stage_secs = t_stage.elapsed().as_secs_f64();
            log::info!(
                "[convert] staged {row_groups_read} selected row group(s) to local \
                 disk in {stage_secs:.1}s ({} request(s), {} B, up to {} in flight)",
                report.requests,
                report.bytes_fetched,
                report.max_in_flight
            );
            if report.failed_requests > 0 {
                diagnostics.warn(format!(
                    "[convert] input staging left {} B in {} request(s) unstaged ({}); \
                     the passes read those chunks over the network",
                    report.unstaged_bytes,
                    report.failed_requests,
                    report.first_error.as_deref().unwrap_or("unknown error")
                ));
            }
            Some(Pass0Record {
                stage_secs,
                bytes_to_stage,
                report,
            })
        }
        Err(e) => {
            diagnostics.warn(format!(
                "[convert] input staging failed ({e}); passes will read over the \
                 network (uncoalesced)"
            ));
            None
        }
    }
}

/// Fetch `plan` with its requests in flight granted from `budget` (#788,
/// [`MemoryBudget::stage_requests`]). The grant is released when staging
/// ends. Pass 0 and the `--max-zoom auto` sample both stage through it.
pub(super) fn stage_granted(
    source: &ConvertSource,
    plan: &crate::input_set::StagingPlan,
    budget: &mut MemoryBudget,
    profile: super::level::MemoryProfile,
) -> Result<crate::input::StagingReport, crate::input::InputError> {
    let grant = budget.stage_requests(profile, plan.largest_request());
    let report = source.stage_within(plan, grant.bytes());
    budget.release(grant);
    report
}

/// Under rolling staging, charge `budget` for the requests its windows keep
/// in flight, before anything else is granted: windows stage while the reads
/// decode and compute, so those are sized against what this leaves. The
/// charge stays for the run ([`MemoryBudget::staging_bytes`] is what each
/// window stages within). Nothing for a source that does not roll.
pub(super) fn reserve_rolling_stage(
    source: &ConvertSource,
    row_groups: Option<&RowGroupSelection>,
    projection: Option<&[usize]>,
    budget: &mut MemoryBudget,
    profile: super::level::MemoryProfile,
) -> Result<(), crate::input::InputError> {
    if source.rolling_stage_window().is_some() {
        let plan = source.staging_plan_for(row_groups, projection)?;
        let _held = budget.stage_requests(profile, plan.largest_request());
    }
    Ok(())
}

/// Before a read of `plan` opens: stage the chunks it will touch of a
/// remote source, concurrently, which the read would otherwise fetch one at
/// a time (#788: 52 serial requests for moldova's covering). Granted from a
/// memory budget like pass 0's, and best-effort, since the read fetches
/// whatever staging missed. Nothing for a local source; `what` names the
/// read in the log.
pub(super) fn stage_for_read(
    source: &ConvertSource,
    plan: &crate::input_set::ReadPlan<'_>,
    profile: super::level::MemoryProfile,
    what: &str,
) {
    // Under rolling staging the read stages its own windows.
    if !source.is_remote() || source.rolling_stage_window().is_some() {
        return;
    }
    let staged = source
        .staging_plan_for(plan.row_groups, plan.projection)
        .and_then(|staging| stage_granted(source, &staging, &mut MemoryBudget::probe(), profile));
    match staged {
        Ok(r) => log::debug!(
            "[{what}] staged {} request(s), {} B",
            r.requests,
            r.bytes_fetched
        ),
        Err(e) => log::debug!("[{what}] staging failed ({e})"),
    }
}

/// What pass 0 did (#788): the `pass0` record of the `TYLERTOO_PROFILE_JSON`
/// dump.
#[derive(Debug, Clone)]
struct Pass0Record {
    /// Wall seconds from planning to the last landed request.
    stage_secs: f64,
    /// The plan's projected footprint ([`ConvertSource::bytes_to_stage`]).
    bytes_to_stage: u64,
    report: crate::input::StagingReport,
}

/// The `pass0` object of the dump; `null` for local input, or when staging
/// stopped on an error.
fn pass0_json(record: Option<&Pass0Record>) -> serde_json::Value {
    record.map_or(serde_json::Value::Null, |r| {
        serde_json::json!({
            "stage_secs": r.stage_secs,
            "requests": r.report.requests,
            "bytes_to_stage": r.bytes_to_stage,
            "bytes_fetched": r.report.bytes_fetched,
            "max_in_flight": r.report.max_in_flight,
            "failed_requests": r.report.failed_requests,
            "unstaged_bytes": r.report.unstaged_bytes,
        })
    })
}

/// Resolve an in-flight depth (auto-sizing from available cores when the
/// caller left it at [`super::convert::IN_FLIGHT_BATCHES_AUTO`]) and log the
/// chosen depth alongside the detected core count, so core utilization is
/// observable rather than a mystery (#264; shared by pass 1 and pass 2 as of
/// #460, since both now run a dedicated reader thread ahead of a bounded
/// channel — `phase` names which one in the log line, e.g. `"pass 1"`). `cap`
/// is the owner's ceiling (`MemoryBudget`), applied before the log so the
/// logged depth is the one used.
fn resolve_and_log_in_flight_batches(
    phase: &str,
    requested: usize,
    cap: impl FnOnce(usize) -> usize,
) -> usize {
    let in_flight = cap(super::convert::resolve_in_flight_batches(requested));
    log::info!(
        "[convert] {phase} parallelism: {in_flight} read batch(es) in flight ({} core(s) detected)",
        super::convert::run_cores().unwrap_or(0)
    );
    in_flight
}

/// Current process resident-set size (RSS) in MiB, if the platform exposes it.
fn current_rss_mib() -> Option<f64> {
    memory_stats::memory_stats().map(|m| m.physical_mem as f64 / (1024.0 * 1024.0))
}

/// Log the process RSS at a convert-phase boundary (#295 instrumentation) and
/// fold it into the running peak. Silent when the platform can't report RSS.
///
/// These `[rss] <phase>` lines pinpoint which phase dominates peak memory —
/// pass-1 winner tables (O(dataset)) vs the pass-2 output sink (bounded by the
/// #294 auto profile) — and validate the auto backing choice on real runs.
///
/// Returns the sample, so a caller can also hand it to the #571 sampler.
fn log_phase_rss(phase: &str, peak_mib: &mut Option<f64>) -> Option<f64> {
    let rss = sample_rss_peak(peak_mib)?;
    log::info!("[rss] {phase}: {rss:.0} MiB");
    Some(rss)
}

/// Sample the current RSS and fold it into the running `peak_mib`, silently;
/// returns the sample. The shared core of [`log_phase_rss`], also used by the
/// export profile (#535), which samples at its phase boundaries without adding
/// `[rss]` log lines of its own.
pub(super) fn sample_rss_peak(peak_mib: &mut Option<f64>) -> Option<f64> {
    let rss = current_rss_mib()?;
    if peak_mib.is_none_or(|p| rss > p) {
        *peak_mib = Some(rss);
    }
    Some(rss)
}

/// How often the background RSS sampler (#571) polls process RSS while
/// profiling is on. An internal constant, not a tunable — this is our own
/// diagnostics cadence, not tiling behavior with a tippecanoe/planetiler
/// reference to match.
const RSS_SAMPLE_INTERVAL: Duration = Duration::from_millis(250);

/// Continuous background RSS sampler (#571).
///
/// The `[rss] <phase>` boundary logs above ([`log_phase_rss`]) only ever
/// sample AT phase boundaries. A peak that lives and dies entirely inside one
/// phase is invisible to them — on a 1.5M-line fixture, the pass-1
/// line-coalescing buffer (#449) reached 3.8 GiB and released it again 74s
/// later, all inside the "pass1 scan" phase, and `[rss] convert peak`
/// reported a number ~3 GiB below the true peak. This sampler polls RSS on
/// its own thread every [`RSS_SAMPLE_INTERVAL`] and keeps two numbers
/// boundary sampling cannot produce:
///
/// - the TRUE peak RSS across the whole run ([`RssSamplerReport::true_peak_mib`]);
/// - the max RSS observed while each named phase was current
///   ([`RssSamplerReport::phase_peaks_mib`], attributed via [`Self::mark_phase`]).
///
/// Since #627 each tick also reads the process's anonymous memory from
/// `/proc/self/status` (the kernel's `RssAnon` counter, so the read costs the
/// same at any process size), so the report carries a sampled anonymous peak per phase
/// ([`RssSamplerReport::phase_anon_peaks_mib`]) next to the RSS one. At each
/// phase boundary it also snapshots the exact anon/file/shmem split of the
/// resident set ([`RssSamplerReport::phase_rss_breakdown`]) and the cgroup's
/// own accounting ([`RssSamplerReport::phase_cgroup`]) — the figures that say
/// whether a ceiling-riding `MaxRSS` is this process's memory or page cache
/// charged to its cgroup. See [`super::procmem`].
///
/// This promotes the polling loop `peak_rss_during` (in `tests` below, #449)
/// used to verify the pass-1 line-buffer memory model to 1% — same approach,
/// generalized with phase attribution so the profiling path can use it too,
/// not just that one test.
///
/// Besides the background ticks, the sampler also records a sample at every
/// [`Self::mark_phase`] (credited to the phase that is ending), at
/// [`Self::finish`], and every boundary sample its owner hands it through
/// [`Self::record`]. So every phase the run entered has an entry however
/// short it was, and `true_peak_mib` is never below the boundary-sampled
/// `peak_rss_mib` reported next to it.
///
/// Spawned only when profiling is on ([`Self::start_if`]): `None` means no
/// thread, no channel, no allocation beyond the `bool` check — zero cost when
/// `TYLERTOO_PROFILE_JSON` is unset, per #571.
pub(super) struct RssSampler {
    /// Dropping this sender wakes the thread out of its interval wait at
    /// once, so stopping never waits out a full [`RSS_SAMPLE_INTERVAL`].
    stop: Option<std::sync::mpsc::Sender<()>>,
    handle: Option<JoinHandle<()>>,
    state: Arc<Mutex<RssSamplerState>>,
    interval: Duration,
}

struct RssSamplerState {
    /// The phase every sample is attributed to until the next
    /// [`RssSampler::mark_phase`] call.
    current_phase: String,
    /// The absolute peak RSS seen by ANY sample, regardless of phase.
    true_peak_mib: f64,
    /// Per-phase peak, in first-seen (execution) order. A run has a handful
    /// of phases, so a linear scan per sample is simpler than a `HashMap`.
    /// (The JSON object built from it is key-sorted by `serde_json`.)
    phase_peaks_mib: Vec<(String, f64)>,
    /// #627: the highest `RssAnon` seen by any sample, in MiB. `None` until
    /// the first sample that could read it (always `None` off Linux).
    true_anon_peak_mib: Option<f64>,
    /// #627: per-phase peak of `RssAnon`, sampled on the same tick as
    /// `phase_peaks_mib` — the figure to size a job from.
    phase_anon_peaks_mib: Vec<(String, f64)>,
    /// #627: the `/proc/self/status` split of the resident set AT the moment
    /// each phase ended. Boundary *snapshots*, not maxima: a composition is a
    /// moment, and field-wise maxima across samples would stop adding up.
    phase_rss_breakdown: Vec<(String, ProcStatusMem)>,
    /// #627: the cgroup v2 accounting AT the moment each phase ended. Taken
    /// only at boundaries: `memory.stat` makes the kernel flush per-CPU
    /// statistics, which is cheap once per phase but not worth paying every
    /// tick.
    phase_cgroup: Vec<(String, CgroupMem)>,
    /// #810: the CPU and I/O counters when the current phase began.
    phase_start: ProcSnapshot,
    /// #810: what each phase used, between its boundaries, in run order.
    phase_usage: Vec<(String, PhaseUsage)>,
    /// #810: the per-tick CPU / RSS / I/O series.
    timeline: Timeline,
}

/// #810: the process counters at one instant.
#[derive(Debug, Clone, Copy)]
struct ProcSnapshot {
    at: Instant,
    /// `(user, system)` CPU seconds, all threads; `None` off Unix.
    cpu: Option<(f64, f64)>,
    /// `None` off Linux.
    io: Option<ProcIo>,
}

impl ProcSnapshot {
    fn now() -> Self {
        Self {
            at: Instant::now(),
            cpu: cpu_times(),
            io: read_proc_io(),
        }
    }
}

/// #810: what one phase used between its boundaries. Summed when a phase
/// is entered more than once.
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct PhaseUsage {
    pub(super) wall_secs: f64,
    /// `(user, system)` CPU seconds; `None` off Unix.
    pub(super) cpu: Option<(f64, f64)>,
    /// Bytes read and written through the block layer; `None` off Linux.
    pub(super) io: Option<ProcIo>,
    /// Core-seconds the phase's stage timers account for, credited by the
    /// owner of those timers ([`RssSamplerReport::credit_stage_secs`]).
    pub(super) stage_secs: f64,
}

impl PhaseUsage {
    fn add(&mut self, from: &ProcSnapshot, to: &ProcSnapshot) {
        self.wall_secs += to.at.duration_since(from.at).as_secs_f64();
        self.cpu = match (self.cpu, from.cpu, to.cpu) {
            (acc, Some((u0, s0)), Some((u1, s1))) => {
                let (u, s) = acc.unwrap_or_default();
                Some((u + (u1 - u0).max(0.0), s + (s1 - s0).max(0.0)))
            }
            _ => None,
        };
        self.io = match (self.io, from.io, to.io) {
            (acc, Some(a), Some(b)) => {
                let acc = acc.unwrap_or_default();
                Some(ProcIo {
                    rchar: acc.rchar + b.rchar.saturating_sub(a.rchar),
                    read_bytes: acc.read_bytes + b.read_bytes.saturating_sub(a.read_bytes),
                    write_bytes: acc.write_bytes + b.write_bytes.saturating_sub(a.write_bytes),
                })
            }
            _ => None,
        };
    }

    pub(super) fn cpu_secs(&self) -> Option<f64> {
        self.cpu.map(|(u, s)| u + s)
    }

    /// CPU seconds per wall second: how many cores the phase kept busy.
    pub(super) fn effective_cores(&self) -> Option<f64> {
        Some(self.cpu_secs()? / self.wall_secs.max(1e-9))
    }
}

/// #810: one tick of the timeline.
#[derive(Debug, Clone, Copy)]
struct TimelineSample {
    /// Seconds since the sampler started.
    t_secs: f64,
    cpu_secs: Option<f64>,
    rss_bytes: Option<u64>,
    io: Option<ProcIo>,
    /// #876: threads doing traced tile work, when `TYLERTOO_TILE_TRACE` is on.
    busy: Option<u32>,
}

/// Samples a timeline keeps before it halves itself.
const TIMELINE_CAP: usize = 8192;

/// #810: the per-tick series, bounded at [`TIMELINE_CAP`] samples: when it
/// fills, every other sample is dropped and only every `stride`-th tick is
/// kept from then on, so a 10-hour run costs the same memory as a
/// 30-minute one at half the resolution.
#[derive(Debug, Default)]
struct Timeline {
    samples: Vec<TimelineSample>,
    stride: usize,
    ticks: usize,
}

impl Timeline {
    fn push(&mut self, sample: TimelineSample) {
        let stride = self.stride.max(1);
        self.ticks += 1;
        if !(self.ticks - 1).is_multiple_of(stride) {
            return;
        }
        if self.samples.len() == TIMELINE_CAP {
            let mut i = 0;
            self.samples.retain(|_| {
                i += 1;
                i % 2 == 1
            });
            self.stride = stride * 2;
            if !(self.ticks - 1).is_multiple_of(self.stride) {
                return;
            }
        }
        self.samples.push(sample);
    }
}

/// Replace `current`'s entry in a per-phase list, or append one — a phase
/// can be closed more than once (`log_phase` then `enter_phase`), and the
/// last snapshot is the one that describes its end.
fn upsert_phase<T>(list: &mut Vec<(String, T)>, current: &str, value: T) {
    match list.iter_mut().find(|(p, _)| p == current) {
        Some((_, slot)) => *slot = value,
        None => list.push((current.to_string(), value)),
    }
}

/// Fold `mib` into `current`'s entry of a per-phase max list.
fn max_phase(list: &mut Vec<(String, f64)>, current: &str, mib: f64) {
    match list.iter_mut().find(|(p, _)| p == current) {
        Some((_, peak)) => {
            if mib > *peak {
                *peak = mib;
            }
        }
        None => list.push((current.to_string(), mib)),
    }
}

/// `RssAnon` in MiB, when the status read produced it.
fn anon_mib(status: Option<&ProcStatusMem>) -> Option<f64> {
    status?.anon_kib.map(|kib| kib as f64 / 1024.0)
}

impl RssSamplerState {
    /// Fold one RSS sample into the true peak and the current phase's max.
    fn record(&mut self, mib: f64) {
        if mib > self.true_peak_mib {
            self.true_peak_mib = mib;
        }
        max_phase(&mut self.phase_peaks_mib, &self.current_phase, mib);
    }

    /// Fold one `RssAnon` sample (#627) into the anonymous peaks.
    fn record_anon(&mut self, mib: f64) {
        if self.true_anon_peak_mib.is_none_or(|p| mib > p) {
            self.true_anon_peak_mib = Some(mib);
        }
        max_phase(&mut self.phase_anon_peaks_mib, &self.current_phase, mib);
    }

    /// Record the current phase's closing snapshots (#627). The status
    /// snapshot's `RssAnon` is also folded into the anonymous peak, so a
    /// phase's peak is never below its own closing snapshot.
    fn record_boundary(&mut self, status: Option<ProcStatusMem>, cgroup: Option<CgroupMem>) {
        if let Some(mib) = anon_mib(status.as_ref()) {
            self.record_anon(mib);
        }
        if let Some(status) = status {
            upsert_phase(&mut self.phase_rss_breakdown, &self.current_phase, status);
        }
        if let Some(cgroup) = cgroup {
            upsert_phase(&mut self.phase_cgroup, &self.current_phase, cgroup);
        }
    }

    /// #810: credit the current phase with the counters' movement since it
    /// began, and start the next phase's window at `now`.
    fn close_usage(&mut self, now: ProcSnapshot) {
        let start = self.phase_start;
        match self
            .phase_usage
            .iter_mut()
            .find(|(p, _)| *p == self.current_phase)
        {
            Some((_, u)) => u.add(&start, &now),
            None => {
                let mut u = PhaseUsage::default();
                u.add(&start, &now);
                self.phase_usage.push((self.current_phase.clone(), u));
            }
        }
        self.phase_start = now;
    }
}

/// What [`RssSampler::finish`] reports: the whole-run true peak plus the max
/// RSS seen during each phase, in execution order.
pub(super) struct RssSamplerReport {
    pub(super) interval_ms: u64,
    pub(super) true_peak_mib: f64,
    pub(super) phase_peaks_mib: Vec<(String, f64)>,
    /// #627: whole-run sampled peak of `RssAnon`; `None` off Linux.
    pub(super) true_anon_peak_mib: Option<f64>,
    /// #627: per-phase sampled peak of `RssAnon`. Empty off Linux.
    pub(super) phase_anon_peaks_mib: Vec<(String, f64)>,
    /// #627: per-phase-boundary anon/file/shmem split of the resident set.
    /// Empty off Linux or where `/proc/self/status` is unreadable.
    pub(super) phase_rss_breakdown: Vec<(String, ProcStatusMem)>,
    /// #627: per-phase-boundary cgroup v2 accounting. Empty off Linux, on
    /// cgroup v1, or where the cgroup's memory files are not visible.
    pub(super) phase_cgroup: Vec<(String, CgroupMem)>,
    /// #810: CPU, wall and I/O per phase, in run order.
    pub(super) phase_usage: Vec<(String, PhaseUsage)>,
    /// #810: the per-tick series (see [`Timeline`]).
    timeline: Vec<TimelineSample>,
}

impl RssSamplerReport {
    /// #810: add stage-timer core-seconds to `phase`'s account, so its
    /// `unattributed_core_secs` is its CPU minus what the stages explain.
    /// A phase the run never entered is ignored.
    pub(super) fn credit_stage_secs(&mut self, phase: &str, secs: f64) {
        if let Some((_, u)) = self.phase_usage.iter_mut().find(|(p, _)| p == phase) {
            u.stage_secs += secs;
        }
    }
}

impl RssSampler {
    /// Start the sampler iff `profiling_on`; otherwise spawn nothing. Samples
    /// taken before the first [`Self::mark_phase`] call are attributed to
    /// `initial_phase`.
    pub(super) fn start_if(profiling_on: bool, initial_phase: &str) -> Option<Self> {
        profiling_on.then(|| Self::start(initial_phase, RSS_SAMPLE_INTERVAL))
    }

    /// Test seam: like [`Self::start_if`] but with an explicit poll interval,
    /// so tests observe a deliberate allocation without waiting out the
    /// production 250 ms cadence.
    #[cfg(test)]
    fn start_if_with_interval(
        profiling_on: bool,
        initial_phase: &str,
        interval: Duration,
    ) -> Option<Self> {
        profiling_on.then(|| Self::start(initial_phase, interval))
    }

    fn start(initial_phase: &str, interval: Duration) -> Self {
        use std::sync::mpsc::RecvTimeoutError;
        let (stop, stop_rx) = std::sync::mpsc::channel::<()>();
        let state = Arc::new(Mutex::new(RssSamplerState {
            current_phase: initial_phase.to_string(),
            true_peak_mib: 0.0,
            phase_peaks_mib: Vec::new(),
            true_anon_peak_mib: None,
            phase_anon_peaks_mib: Vec::new(),
            phase_rss_breakdown: Vec::new(),
            phase_cgroup: Vec::new(),
            phase_start: ProcSnapshot::now(),
            phase_usage: Vec::new(),
            timeline: Timeline::default(),
        }));
        let state_bg = Arc::clone(&state);
        let t0 = Instant::now();
        let handle = std::thread::spawn(move || loop {
            let mib = current_rss_mib();
            let anon = anon_mib(read_proc_status().as_ref());
            let tick = ProcSnapshot::now();
            if let Ok(mut s) = state_bg.lock() {
                if let Some(mib) = mib {
                    s.record(mib);
                }
                if let Some(anon) = anon {
                    s.record_anon(anon);
                }
                s.timeline.push(TimelineSample {
                    t_secs: tick.at.duration_since(t0).as_secs_f64(),
                    cpu_secs: tick.cpu.map(|(u, s)| u + s),
                    rss_bytes: mib.map(|m| (m * 1024.0 * 1024.0) as u64),
                    io: tick.io,
                    busy: crate::tile_trace::occupancy(),
                });
            }
            // A timeout is the next tick; a message or a dropped sender
            // (`stop_thread`, or `Drop` on an early return) is the stop.
            match stop_rx.recv_timeout(interval) {
                Err(RecvTimeoutError::Timeout) => {}
                Ok(()) | Err(RecvTimeoutError::Disconnected) => break,
            }
        });
        Self {
            stop: Some(stop),
            handle: Some(handle),
            state,
            interval,
        }
    }

    /// Fold a sample taken elsewhere (a boundary sample) into the current
    /// phase and the true peak.
    pub(super) fn record(&self, mib: f64) {
        if let Ok(mut s) = self.state.lock() {
            s.record(mib);
        }
    }

    /// Close the current phase with one sample credited to it, then
    /// attribute every sample from now on to `phase`, until the next call.
    /// The closing sample is what gives a phase shorter than the poll
    /// interval an entry at all. Cheap (one RSS read, one
    /// `/proc/self/status` read, `/proc/self/cgroup` plus three small cgroup
    /// files, one mutex lock, a short-string clone); called only at phase
    /// boundaries, never per-row.
    ///
    /// #627: the boundary snapshots are taken here, credited to the phase
    /// that is *ending* — so `phase_rss_breakdown["pass1 scan"]` describes
    /// the resident set as pass 1 handed off.
    pub(super) fn mark_phase(&self, phase: &str) {
        let mib = current_rss_mib();
        let status = read_proc_status();
        let cgroup = read_cgroup_mem();
        let now = ProcSnapshot::now();
        if let Ok(mut s) = self.state.lock() {
            if let Some(mib) = mib {
                s.record(mib);
            }
            s.record_boundary(status, cgroup);
            s.close_usage(now);
            if s.current_phase != phase {
                s.current_phase = phase.to_string();
            }
        }
    }

    fn stop_thread(&mut self) {
        drop(self.stop.take());
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }

    /// Stop the sampler thread, take one closing sample for the current
    /// phase, and return the findings.
    pub(super) fn finish(mut self) -> RssSamplerReport {
        self.stop_thread();
        if let Some(mib) = current_rss_mib() {
            self.record(mib);
        }
        // #627: the last phase's closing snapshots. Without these the final
        // phase (`writer.finish` for convert, `finalize` for export) — the
        // one an operator's MaxRSS most often lands in — would be the only
        // phase with no breakdown.
        let status = read_proc_status();
        let cgroup = read_cgroup_mem();
        let now = ProcSnapshot::now();
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.record_boundary(status, cgroup);
        state.close_usage(now);
        RssSamplerReport {
            interval_ms: self.interval.as_millis() as u64,
            true_peak_mib: state.true_peak_mib,
            phase_peaks_mib: state.phase_peaks_mib.clone(),
            true_anon_peak_mib: state.true_anon_peak_mib,
            phase_anon_peaks_mib: state.phase_anon_peaks_mib.clone(),
            phase_rss_breakdown: state.phase_rss_breakdown.clone(),
            phase_cgroup: state.phase_cgroup.clone(),
            phase_usage: state.phase_usage.clone(),
            timeline: std::mem::take(&mut state.timeline.samples),
        }
    }
}

impl Drop for RssSampler {
    fn drop(&mut self) {
        // Best-effort: normal shutdown goes through `finish`, but an early
        // return (`?`) before that must still stop the thread rather than
        // leak it running forever.
        self.stop_thread();
    }
}

/// Convert's RSS tracking: the pre-existing #295 boundary peak plus the #571
/// continuous sampler, threaded through pass 1 / assignment the same way the
/// bare `peak_rss_mib: &mut Option<f64>` always was — promoting the sampler
/// cost no new plumbing beyond widening this one type.
pub(super) struct RssTracker {
    /// `[rss] <phase>` boundary peak (#295), unchanged semantics: feeds
    /// `peak_rss_mib` in the profile JSON exactly as before.
    pub(super) boundary_peak_mib: Option<f64>,
    sampler: Option<RssSampler>,
    /// Whether this run restarted the kernel's peak-RSS mark (VmHWM): only
    /// then is it this run's peak rather than the process's.
    hwm_reset: bool,
}

impl RssTracker {
    pub(super) fn new(profiling_on: bool, initial_phase: &str) -> Self {
        // Restart the kernel's peak-RSS mark (VmHWM) for this run, so the
        // profile's `peak_rss_mib` is the run's true peak, not a phase
        // boundary's. Best effort: off Linux the boundary peak stands.
        let hwm_reset = profiling_on && std::fs::write("/proc/self/clear_refs", "5").is_ok();
        Self {
            hwm_reset,
            boundary_peak_mib: None,
            sampler: RssSampler::start_if(profiling_on, initial_phase),
        }
    }

    /// Test seam: a tracker around an explicit (e.g. long-interval) sampler.
    #[cfg(test)]
    fn with_sampler(sampler: Option<RssSampler>) -> Self {
        Self {
            boundary_peak_mib: None,
            sampler,
            hwm_reset: false,
        }
    }

    /// Enter `phase`: everything the background sampler observes from now on
    /// is attributed to it, until the next call. A no-op when profiling is
    /// off (the sampler never started).
    pub(super) fn enter_phase(&self, phase: &str) {
        if let Some(sampler) = &self.sampler {
            sampler.mark_phase(phase);
        }
    }

    /// The pre-existing #295 boundary sample + `[rss] <phase>` log line.
    ///
    /// The sample also goes to the background sampler, credited to the
    /// current phase, so `true_peak_mib` is never below `peak_rss_mib`.
    pub(super) fn log_phase(&mut self, phase: &str) {
        let sample = log_phase_rss(phase, &mut self.boundary_peak_mib);
        if let (Some(sampler), Some(mib)) = (&self.sampler, sample) {
            sampler.record(mib);
        }
    }

    /// [`Self::log_phase`] for `ended` immediately followed by
    /// [`Self::enter_phase`] for `next` — the common "one phase's boundary IS
    /// the next phase's start" shape every convert transition uses.
    pub(super) fn log_phase_then_enter(&mut self, ended: &str, next: &str) {
        self.log_phase(ended);
        self.enter_phase(next);
    }

    /// Stop the sampler (a no-op if profiling was off) and take its report.
    pub(super) fn finish_sampler(&mut self) -> Option<RssSamplerReport> {
        self.sampler.take().map(RssSampler::finish)
    }
}

/// Split the resolved level plan into emitted levels (have winners) and skipped
/// levels (no winners → omitted per §7.3 / #211 auto-clamp). `counts[l]` is the
/// winner count for planned level `l`.
fn partition_emitted_levels(
    level_specs: &[(f64, Option<u8>)],
    counts: &[usize],
) -> (Vec<EmitLevel>, Vec<SkippedLevelReport>) {
    let skipped = level_specs
        .iter()
        .enumerate()
        .filter(|&(l, _)| counts[l] == 0)
        .map(|(l, &(gsd, zoom))| SkippedLevelReport {
            planned_level: l,
            gsd,
            zoom,
        })
        .collect();
    let emitted = level_specs
        .iter()
        .enumerate()
        .filter(|&(l, _)| counts[l] > 0)
        .map(|(l, &(gsd, zoom))| EmitLevel {
            orig: l as u8,
            gsd,
            zoom,
            hint: counts[l],
        })
        .collect();
    (emitted, skipped)
}

/// How many of `planned` a convert-side zoom ceiling (#541) materializes.
///
/// Levels run coarse→fine with strictly ascending zooms, so a ceiling always
/// keeps a **prefix** — which is what lets pass 2 take `&planned[..kept]` and
/// leave every index (cluster tables, carriers, cascade chains) alone. `None`
/// keeps everything; a level with no zoom (an explicit GSD ladder) is kept
/// too, since nothing proves it is above the ceiling — `validate_options`
/// refuses that pairing up front, so this is belt-and-braces.
fn levels_at_or_above_ceiling(planned: &[EmitLevel], ceiling: Option<u8>) -> usize {
    let Some(ceiling) = ceiling else {
        return planned.len();
    };
    planned
        .iter()
        .take_while(|e| e.zoom.is_none_or(|z| z <= ceiling))
        .count()
}

/// Build the three writer schemas (identical to the in-memory path):
/// `source` (base), `cluster` (+ `point_count` when clustering, Q4), and `out`
/// (+ `coalesced_count` when coalescing, Q3). All three are needed downstream,
/// so they are returned together.
pub(super) fn build_level_schemas(
    descriptor: &ResolvedSchema,
    options: &ConvertOptions,
    categories: Option<&ClusterCategories>,
) -> (Schema, Schema, Schema) {
    let input_schema = descriptor.schema();
    let geom_name = descriptor
        .geometry_name()
        .expect("preflight checked geometry");
    let geom_idx = input_schema
        .index_of(geom_name)
        .expect("projection retains geometry");
    // The overview stores what convert computes in, Web Mercator meters
    // (#870), and must say so: without a CRS the file claims the GeoParquet
    // default, OGC:CRS84 (#519).
    let geom_out_field = mixed_geometry_field(
        geom_name,
        super::convert::geometry_field_metadata(input_schema, geom_idx),
    );
    super::convert::level_schemas(descriptor, geom_out_field, options, categories)
}

/// Build the writer options both convert paths use: the shared knobs plus the
/// generalization provenance recorded in the footer (§3.5), and the #507
/// row-group-ceiling preflight — computed from `level_row_counts` (the same
/// per-level winner hints the writer sizes row groups from) BEFORE pass 2
/// ever opens the output file, so a projected overflow is caught (and the
/// cap auto-scaled) in milliseconds instead of after hours of writing.
pub(super) fn build_writer_options(
    writer_levels: Vec<LevelSpec>,
    emitted_gsds: &[f64],
    level_row_counts: &[usize],
    descriptor: &ResolvedSchema,
    ranking_provenance: RankingProvenance,
    options: &ConvertOptions,
    diagnostics: &crate::diagnostics::Diagnostics,
) -> Result<OverviewWriterOptions, ConvertError> {
    build_writer_options_with_ceiling(
        writer_levels,
        emitted_gsds,
        level_row_counts,
        WriterProvenance {
            ranking_provenance,
            renames: &source_renames(descriptor),
        },
        options,
        super::writer::SAFE_ROW_GROUP_CEILING,
        diagnostics,
    )
}

/// The input's names of the columns convert renamed, with their new ones.
fn source_renames(descriptor: &ResolvedSchema) -> Vec<(String, String)> {
    let renames = descriptor.renames().iter();
    renames
        .map(|(to, from)| (from.clone(), to.clone()))
        .collect()
}

/// [`build_writer_options`] with the row groups the row cap may end (#507):
/// the feature-once writer leaves half of Parquet's to its byte cap
/// ([`ROWS_CEILING`]), and tests pass a tiny ceiling to exercise the
/// auto-scale / unreachable-error paths without constructing tens of
/// thousands of row groups.
fn build_writer_options_with_ceiling(
    writer_levels: Vec<LevelSpec>,
    emitted_gsds: &[f64],
    level_row_counts: &[usize],
    inputs: WriterProvenance<'_>,
    options: &ConvertOptions,
    ceiling: usize,
    diagnostics: &crate::diagnostics::Diagnostics,
) -> Result<OverviewWriterOptions, ConvertError> {
    let WriterProvenance {
        ranking_provenance,
        renames,
    } = inputs;
    let mut writer_opts = OverviewWriterOptions::new(options.mode, writer_levels);
    writer_opts.max_row_group_size = options.max_row_group_size;
    writer_opts.row_group_size_policy = options.row_group_size_policy;
    writer_opts.full_column_stats = options.full_column_stats;
    writer_opts.source_is_subset = options.shard.is_some();
    writer_opts.cogp_compat_key = options.cogp_compat_key;
    writer_opts.codec = options.overview_codec;
    writer_opts.generalization = Some(build_generalization(
        emitted_gsds,
        options,
        ranking_provenance,
        renames,
    ));

    // #507: preflight parquet's per-file row-group ceiling. Mirrors the
    // writer's own per-level split arithmetic (`projected_row_groups`) exactly,
    // but is fed `level_row_counts` — pass 1's PRE-simplification winner hints
    // — so the result is a conservative UPPER BOUND on the row-group count
    // `write_level` will actually produce, not a prediction of it. (Measured:
    // 807 projected vs 776 written on a fixture where simplification collapsed
    // winners. Over-estimating is the safe direction: it can only auto-scale
    // the cap sooner than strictly needed, never later.)
    let level_zooms: Vec<Option<u8>> = writer_opts.levels.iter().map(|l| l.zoom).collect();
    let finest_zoom = writer_opts.levels.last().and_then(|l| l.zoom);
    match super::writer::autoscale_cap(
        level_row_counts,
        writer_opts.max_row_group_size,
        writer_opts.row_group_size_policy,
        &level_zooms,
        finest_zoom,
        ceiling,
    ) {
        Some(cap) if cap > writer_opts.max_row_group_size => {
            let projected = super::writer::projected_row_groups(
                level_row_counts,
                writer_opts.max_row_group_size,
                writer_opts.row_group_size_policy,
                &level_zooms,
                finest_zoom,
            );
            diagnostics.warn(format!(
                "[convert] projected output needs up to {projected} row groups at \
                 --row-group-size {old} — over the {ceiling}-row-group preflight ceiling \
                 (parquet's hard limit is 32,768 row groups per file); auto-scaling \
                 --row-group-size to {cap} to fit. Larger row groups mean proportionally \
                 more memory held per row group while writing. Pass --row-group-size {cap} \
                 explicitly to silence this warning.",
                old = writer_opts.max_row_group_size,
            ));
            writer_opts.max_row_group_size = cap;
        }
        Some(_) => {}
        None => {
            return Err(ConvertError::RowGroupCeilingUnreachable {
                // PLANNED levels: `level_row_counts` are pre-simplification
                // hints, so a level whose winners all collapse still counts
                // here. An upper bound is the right side to err on for a
                // preflight, and the message says "planned" rather than
                // claiming these are the levels that get written.
                levels: level_row_counts.iter().filter(|&&n| n > 0).count(),
                ceiling,
            });
        }
    }

    Ok(writer_opts)
}

/// A shard's read window as a query: its tile range plus
/// the read margin, with the wrapped copies.
fn shard_read_query(read: &crate::shard::ShardRead) -> BboxQuery {
    let b = read.range.read_bounds_within(read.margin_tiles);
    BboxQuery::new(&[b.lng_min, b.lat_min, b.lng_max, b.lat_max])
}

/// #546: the reps a data shard must read for the coalesce chains that reach
/// it.
///
/// A chain merges rows from anywhere in the input and carries its rep row's
/// attributes, so a shard cannot build it from the rows it reads. The plan
/// carries every level's chains, as the coarse job built them; the shard
/// keeps the levels it exports (zoom ≥ pivot) and reads the row group of
/// every rep whose chain reaches its read window. No chain of a group the
/// shard reads is dropped afterwards: its overview then holds what a
/// monolithic one holds for that group, which the size valve's per-row-group
/// gaps depend on.
fn shard_chain_reps(
    plan: &mut super::plan_state::ConvertPlan,
    read: &crate::shard::ShardRead,
) -> Result<std::collections::BTreeSet<usize>, ConvertError> {
    let range = &read.range;
    let Some(chains) = &mut plan.chains else {
        return Ok(std::collections::BTreeSet::new());
    };
    let level_specs = &plan.level_specs;
    chains.entries.retain(|c| {
        level_specs
            .get(c.level)
            .and_then(|&(_, zoom)| zoom)
            .is_none_or(|z| z >= range.pivot_zoom())
    });
    let window = shard_read_query(read);
    let chains = &*chains;
    chains
        .entries
        .par_iter()
        .filter_map(|c| match chains.geometry(c) {
            Ok(geom) => window
                .intersects(&super::convert::geometry_bbox(&geom))
                .then_some(Ok(c.rep)),
            Err(e) => Some(Err(e)),
        })
        .collect()
}

/// Combined per-part footer-statistics row-group selection for the streaming
/// path: bbox covering pruning (#102) intersected with attribute-filter
/// statistics pushdown (#315) and, on a data shard, with the shard's own tile
/// range (#498). `None` when none of the three is active.
///
/// The shard term is the one that is *not* fingerprinted: `--bbox` and
/// `--filter` change which features exist and so change the assignment, but a
/// shard reads a subset of the same dataset under the same assignment. That
/// asymmetry is why the plan's fingerprint compares the selection as a subset
/// relation in shard mode instead of an equality, and why the plan's
/// row-indexed tables are then re-addressed onto the subset rather than
/// re-derived over it.
pub(super) fn select_row_groups_streaming(
    source: &ConvertSource,
    bbox_query: Option<&BboxQuery>,
    mask_query: Option<&BboxQuery>,
    filter: Option<&super::filter::BoundFilter>,
    shard: Option<crate::shard::ShardRead>,
) -> Result<Option<RowGroupSelection>, ConvertError> {
    let bbox_selection: Option<RowGroupSelection> = match bbox_query {
        Some(q) => Some(source.select_row_groups_any(q)?),
        None => None,
    };
    // `--mask` (#826): its own query, so `--bbox` and the mask each keep
    // their wrapped copies (#643).
    let mask_selection: Option<RowGroupSelection> = match mask_query {
        Some(q) => Some(source.select_row_groups_any(q)?),
        None => None,
    };
    // The shard's read bounds stop at ±180, but export draws a feature one
    // world width away at its wrapped position (#342), so a 0..360 row group
    // at lng 200 belongs to the shard covering -160: test the wrapped copies
    // too, as `--bbox` does (#643).
    let shard_selection: Option<RowGroupSelection> = match shard {
        Some(read) => Some(source.select_row_groups_any(&shard_read_query(&read))?),
        None => None,
    };
    let spatial = [bbox_selection, mask_selection, shard_selection]
        .into_iter()
        .flatten()
        .reduce(|a, b| a.intersect(&b));
    // The filter reads column statistics from footers: only over the parts
    // the spatial prunings left (#815), which the intersection keeps anyway.
    let filter_selection: Option<RowGroupSelection> = match filter {
        Some(f) => Some(source.select_row_groups_matching_within(f, spatial.as_ref())?),
        None => None,
    };
    Ok([spatial, filter_selection]
        .into_iter()
        .flatten()
        .reduce(|a, b| a.intersect(&b)))
}

/// Unsigned area of a polygonal geometry in square meters, 0 for anything else
/// (the accumulator's per-feature input, #384).
fn polygon_area_f32(g: &Geometry<f64>) -> f32 {
    match g {
        Geometry::Polygon(p) => p.unsigned_area() as f32,
        Geometry::MultiPolygon(mp) => mp.unsigned_area() as f32,
        _ => 0.0,
    }
}

/// The accumulator's per-level settings: enabled on every planned level that
/// thins ([`ConvertOptions::thinning_level`]) where the collapse mode and the
/// level's representation draw placeholder squares.
pub(super) fn accumulate_levels(
    options: &ConvertOptions,
    level_specs: &[(f64, Option<u8>)],
    level_reprs: &[Representation],
) -> Vec<AccumulateLevel> {
    let base = options.thinning_level(level_specs);
    level_specs
        .iter()
        .enumerate()
        .map(|(l, &(gsd, zoom))| {
            AccumulateLevel::new(
                gsd,
                zoom,
                l < base
                    && accumulator_requested(options)
                    && level_accumulates(options.simplify.collapse, level_reprs[l]),
            )
        })
        .collect()
}

/// Run the tiny-polygon accumulator (#384) for the streaming path: per
/// planned level, the sorted row indices of its carriers; empty per level
/// unless the accumulator applies there. `cell_winner_levels` are the levels
/// before the density budget: only gate/thinning losers contribute, never
/// polygons the rate dropped (#875).
fn build_carriers(
    options: &ConvertOptions,
    features: &FeatureTable,
    cell_winner_levels: &[u8],
    areas: Vec<f32>,
    level_specs: &[(f64, Option<u8>)],
    level_reprs: &[Representation],
) -> Vec<CarrierRows> {
    let acc_levels = accumulate_levels(options, level_specs, level_reprs);
    if !acc_levels.iter().any(|l| l.enabled) {
        return vec![CarrierRows::default(); level_specs.len()];
    }
    let t = Instant::now();
    let carriers = tiny_polygon_carriers(
        features,
        cell_winner_levels,
        &areas,
        &acc_levels,
        options.profile,
    );
    let total: usize = carriers.iter().map(Vec::len).sum();
    log::info!(
        "[convert] tiny-polygon accumulator: {total} placeholder square(s) across {} \
         level(s) stand in for gate/thinning losers ({:.2}s)",
        acc_levels.iter().filter(|l| l.enabled).count(),
        t.elapsed().as_secs_f64()
    );
    carriers.into_iter().map(CarrierRows::from).collect()
}

/// Whether the tiny-polygon accumulator (#384) is in play for this run:
/// duplicating mode (a carrier is a second appearance of a feature, which
/// partitioning's feature-once contract cannot represent) with the square
/// disposition somewhere — globally via `--collapse-square`, or in a
/// `--representation` square band. The simplify factor plays no part: the
/// placeholder is one GSD wide whatever it is (#745).
fn accumulator_requested(options: &ConvertOptions) -> bool {
    matches!(options.mode, Mode::Duplicating)
        && (options.simplify.collapse.is_square()
            || options
                .representation
                .iter()
                .any(|b| b.repr == Representation::Square))
}

/// Cascading (#218): per level, the fine→coarse GSD chain from the finest
/// non-canonical level down to (and including) that level.
///
/// Chains are built from the emitted plan, so the Serial fold, the pipelined
/// incremental fold, and the in-memory path all step through the same GSD
/// sequence. The chain is empty when cascading does not apply to the level.
/// Zoom-band representation selector (#317 / #279): steps carry each
/// contributing level's representation so the fold pointifies / squarifies at
/// the right band level (see `simplify_cascade`).
/// With the cascade off, a chain is the level's own step. Levels from `base`
/// ([`ConvertOptions::thinning_level`]) down lose vertices only.
fn build_cascade_chains(
    emitted: &[EmitLevel],
    (base, finest): (usize, usize),
    duplicating: bool,
    options: &ConvertOptions,
) -> Vec<Vec<CascadeStep>> {
    let repr_of =
        |zoom: Option<u8>| super::convert::representation_for_zoom(&options.representation, zoom);
    emitted
        .iter()
        .map(|e| {
            let verbatim = matches!(options.mode, Mode::Partitioning) || e.orig as usize == finest;
            if !duplicating || verbatim {
                return Vec::new();
            }
            let mut chain: Vec<CascadeStep> = emitted
                .iter()
                .filter(|f| (f.orig as usize) < finest && f.orig >= e.orig)
                .filter(|f| options.simplify.cascade || f.orig == e.orig)
                .map(|f| CascadeStep {
                    gsd_meters: f.gsd,
                    repr: repr_of(f.zoom),
                    zoom: f.zoom,
                    keep_all: f.orig as usize >= base,
                })
                .collect();
            chain.reverse();
            chain
        })
        .collect()
}

/// Everything the per-level pass-2 contexts borrow from the convert driver.
///
/// `LevelStreamCtx` holds a dozen borrows into pass-1 state. Threading them
/// through as separate parameters made the builder's signature longer than its
/// body, so they travel together.
struct LevelCtxInputs<'a> {
    diagnostics: &'a crate::diagnostics::Diagnostics,
    source_schema: &'a Schema,
    cluster_schema: &'a Schema,
    out_schema: &'a Schema,
    non_geom_cols: &'a [usize],
    geom_idx: usize,
    min_levels: &'a [u8],
    acc_cols: &'a [usize],
    kinds: Option<&'a [FeatureKind]>,
    cluster_tables: Option<&'a ClusterTables>,
    coalesce_tables: &'a [Option<CoalesceTable>],
    cascade_chains: &'a [Vec<CascadeStep>],
    /// Per planned level, the tiny-polygon accumulator's carrier rows (#384).
    carriers: &'a [CarrierRows],
    crs: Crs,
    finest: usize,
    duplicating: bool,
    /// #802: the dataset's junction pins.
    pins: Option<&'a JunctionNodes>,
}

/// Build one `LevelStreamCtx` per emitted level, in level order.
fn build_level_ctxs<'a>(
    emitted: &[EmitLevel],
    options: &'a ConvertOptions,
    inputs: &LevelCtxInputs<'a>,
) -> Vec<LevelStreamCtx<'a>> {
    let repr_of =
        |zoom: Option<u8>| super::convert::representation_for_zoom(&options.representation, zoom);
    emitted
        .iter()
        .enumerate()
        .map(|(i, e)| {
            let verbatim =
                matches!(options.mode, Mode::Partitioning) || e.orig as usize == inputs.finest;
            LevelStreamCtx {
                diagnostics: inputs.diagnostics,
                source_schema: inputs.source_schema,
                cluster_schema: inputs.cluster_schema,
                out_schema: inputs.out_schema,
                non_geom_cols: inputs.non_geom_cols,
                geom_idx: inputs.geom_idx,
                min_levels: inputs.min_levels,
                orig_level: e.orig,
                duplicating: inputs.duplicating,
                verbatim,
                gsd_m: e.gsd,
                zoom: e.zoom,
                repr: repr_of(e.zoom),
                crs: inputs.crs,
                simplify: &options.simplify,
                cluster_enabled: options.cluster,
                // Canonical level: singleton clusters, columns verbatim (§2.4).
                cluster_table: inputs
                    .cluster_tables
                    .filter(|_| e.orig as usize != inputs.finest)
                    .map(|t| &t[e.orig as usize]),
                acc_cols: inputs.acc_cols,
                category_col: cluster_category_column(inputs.source_schema, options),
                coalesce_enabled: options.coalesce_lines,
                kinds: inputs.kinds,
                coalesce_table: inputs.coalesce_tables[i].as_ref(),
                cascade_chain: &inputs.cascade_chains[i],
                carriers: &inputs.carriers[e.orig as usize],
                pins: inputs.pins,
            }
        })
        .collect()
}

/// Per-level `(outcome, rows, vertices, spill_bytes_written)`. `spill_bytes`
/// is 0 for every level under the `Serial` strategy (a reference/test path
/// that never spills) and for the streamed finest level (verbatim, written
/// directly — never buffered or spilled).
type LevelStat = (LevelWriteOutcome, usize, usize, u64);

/// Rows pass 2 buffers: every emitted level but a finest level it streams
/// (verbatim: partitioning, or the canonical finest level). The same rule
/// `run_pass2_levels` reads off the level contexts.
fn buffered_rows(emitted: &[EmitLevel], finest: usize, options: &ConvertOptions) -> usize {
    buffered_levels(emitted, finest, options)
        .iter()
        .map(|e| e.hint)
        .sum()
}

/// The emitted levels pass 2 buffers ([`buffered_rows`]).
fn buffered_levels<'a>(
    emitted: &'a [EmitLevel],
    finest: usize,
    options: &ConvertOptions,
) -> &'a [EmitLevel] {
    let streams_last = matches!(options.mode, Mode::Partitioning)
        || emitted.last().is_some_and(|e| e.orig as usize == finest);
    let buffered = if streams_last {
        emitted.len().saturating_sub(1)
    } else {
        emitted.len()
    };
    &emitted[..buffered]
}

/// The input rows a RAM sink's levels share their properties from (#852):
/// the cascade's levels do when there are two or more of them, unless
/// clustering rewrites columns per level. The same rule the engine's
/// `share` applies.
fn shared_sink_rows(
    options: &ConvertOptions,
    buffered: &[EmitLevel],
    input_rows: usize,
) -> Option<usize> {
    (matches!(options.mode, Mode::Duplicating)
        && options.simplify.cascade
        && !options.cluster
        && buffered.len() > 1)
        .then_some(input_rows)
}

/// What [`reserve_spill_cache`] sizes the spill from.
struct SpillPlan<'a> {
    emitted: &'a [EmitLevel],
    finest: usize,
    input_rows: usize,
    row_bytes: Option<u64>,
    avg_geom_bytes: Option<u64>,
    /// Shared with the post-pass-1 disk footprint.
    output_row_bytes: u64,
}

/// What [`reserve_spill_cache`] reserved, and why (`TYLERTOO_PROFILE_JSON`
/// `pass2.spill_reservation`).
#[derive(Clone, Copy, Debug, Default)]
struct SpillReservation {
    /// The spill's footer-priced size; 0 when it was not priced.
    estimate_bytes: u64,
    reserved_bytes: u64,
    reason: &'static str,
}

/// Reserve the spill's page cache before any pass-2 grant (#716), when that
/// can help.
///
/// Under a cgroup limit the kernel charges page cache to the same limit as
/// the heap, and a spilling pass 2 writes every buffered level to disk and
/// reads it all back in the drain. When the spill fits the allowance, it is
/// reserved first, priced per buffered row at the footers' decoded row (an
/// Arrow IPC row is its Arrow bytes) times the codec's ratio, and the
/// read-ahead, window and encodes size against what is left.
///
/// When it does not fit, nothing is reserved: the cache cannot hold it
/// anyway, and reserving it all only starves the grants. Measured
/// (`.788/PROFILE-LOG.md`): Mato Grosso `tiles --profile bounded` under a 4
/// GiB `MemoryMax`, 5.3 GB of spill, priced 23.4 GB. Reserving it dropped
/// every grant to its floor (window 1), and pass 2 took 101.6-111.3 s
/// against 64-126 s on main. Without a cgroup limit page cache is not
/// charged to the budget, and a run that keeps its levels in RAM has no
/// spill.
fn reserve_spill_cache(
    budget: &mut MemoryBudget,
    options: &ConvertOptions,
    plan: SpillPlan<'_>,
) -> SpillReservation {
    let skip = |reason| SpillReservation {
        reason,
        ..SpillReservation::default()
    };
    let Some(limit) = budget.limit else {
        return skip("no memory limit");
    };
    if !matches!(
        limit.source,
        pipeline::MemoryLimitSource::CgroupMax | pipeline::MemoryLimitSource::CgroupHigh
    ) {
        return skip("page cache is not charged to this limit");
    }
    let SpillPlan {
        emitted,
        finest,
        input_rows,
        row_bytes,
        avg_geom_bytes,
        output_row_bytes,
    } = plan;
    let buffered_rows = buffered_rows(emitted, finest, options);
    let spills = matches!(
        pipeline::sink_backing(
            budget,
            options.profile,
            options.mode,
            buffered_rows,
            shared_sink_rows(
                options,
                buffered_levels(emitted, finest, options),
                input_rows
            ),
            avg_geom_bytes,
            row_bytes,
        ),
        pipeline::SinkBacking::Spill
    );
    if !spills || buffered_rows == 0 {
        return skip("nothing spills");
    }
    let arrow_bytes = (buffered_rows as u64).saturating_mul(output_row_bytes);
    let codec = pipeline::spill_codec(options.profile);
    let estimate_bytes = (arrow_bytes as f64 * pipeline::spill_bytes_per_arrow_byte(codec)) as u64;
    let reservation = if estimate_bytes <= budget.remaining() {
        SpillReservation {
            estimate_bytes,
            reserved_bytes: budget.reserve_up_to(MemoryPhase::Spill, estimate_bytes),
            reason: "fits the allowance",
        }
    } else {
        SpillReservation {
            estimate_bytes,
            reserved_bytes: 0,
            reason: "exceeds the allowance",
        }
    };
    log::info!(
        "[convert] spill page cache: {} of {estimate_bytes} B reserved under the {} ({buffered_rows} buffered row(s)): {}",
        reservation.reserved_bytes,
        limit.source.describe(),
        reservation.reason,
    );
    reservation
}

/// What one pass-2 read holds from the run's budget (#716): its read-ahead
/// and its compute window, granted in that order so the window sizes against
/// what the read-ahead left. Released once the read is done, so the next
/// read (the streamed finest level) is sized against the same budget.
struct Pass2Grants {
    read: Grant,
    window: Grant,
}

impl Pass2Grants {
    fn release(self, budget: &mut MemoryBudget) {
        budget.release(self.window);
        budget.release(self.read);
    }
}

/// Grant one pass-2 read (#716): the read-ahead `read_tuning` resolves
/// (every reader's queue plus the channel to the consumer), then a window of
/// up to `in_flight`'s compute half, each batch priced as the input batch
/// plus the `fanout` output rows per input row it builds across `levels`.
/// `read_tuning.budget` must be `budget` as it stands; the read layer
/// re-resolves the same shape from it.
fn grant_pass2_read(
    budget: &mut MemoryBudget,
    read_tuning: ReadTuning,
    in_flight: usize,
    fanout: f64,
    levels: usize,
) -> Pass2Grants {
    let (channel, want) = split_in_flight(in_flight);
    let read = grant_read_ahead(budget, read_tuning, channel);
    let price = budget.window_price(
        read_tuning.batch_size.max(1),
        read_tuning
            .footer
            .map(|_| read_batch_price(read_tuning).bytes),
        fanout,
        levels,
        read_tuning.avg_geom_bytes,
    );
    let window = budget.compute_window(read_tuning.profile, want, price);
    log::info!(
        "[convert] pass 2 grants: read-ahead {} batch(es) x {} B ({:?}), window {} x {} B ({:?}), {} B left",
        read.units,
        read.unit_bytes,
        read.phase,
        window.units,
        window.unit_bytes,
        price.basis,
        budget.remaining(),
    );
    Pass2Grants { read, window }
}

/// Run pass 2 over every emitted level and return each level's [`LevelStat`],
/// in level order, plus the pipelined engine's aggregated
/// [`pipeline::Pass2EngineResult::timers`] stage split ([profile] /
/// `TYLERTOO_PROFILE_JSON` instrumentation).
///
/// The outcome distinguishes a written level from one the writer skipped
/// because every candidate collapsed during simplification (#211).
fn run_pass2_levels(
    mut budget: MemoryBudget,
    writer: &mut OverviewWriter<File>,
    ctxs: &[LevelStreamCtx<'_>],
    hints: &[usize],
    inputs: Pass2Inputs<'_>,
    strategy: Pass2Strategy,
    disk_check: &mut super::disk::DiskCheck<'_>,
) -> Result<
    (
        Vec<LevelStat>,
        Pass2Timers,
        pipeline::SinkMeasurement,
        MemoryBudget,
    ),
    ConvertError,
> {
    let Pass2Inputs {
        source,
        options,
        selected_row_groups,
        in_flight_batches,
        out_schema,
        num_rows,
        geom_bytes,
        footer,
        encode,
        drain_slot_bytes,
        backing,
    } = inputs;
    let n = ctxs.len();
    // #626: filled in by the buffered engine. Stays at its default for the
    // Serial reference path and for a ladder with nothing to buffer — neither
    // holds a sink, so there is nothing to have measured.
    let mut sink_measurement = pipeline::SinkMeasurement::default();
    // The budget while pass 2's first read holds its grants: the ledger the
    // profile JSON records.
    let mut ledger = budget;
    // How pass 2 reads the input: the batch chunking (identical for every
    // worker count), the resolved reader-thread count (#494), and the footer
    // geometry weight pass 1 reports (#717), which is what sizes the
    // read-ahead against the memory budget.
    let mut read_tuning = ReadTuning {
        budget,
        // #938: no batch holds more rows than the read delivers, so none is
        // priced at more. The batches themselves stay the same.
        batch_size: options.read_batch_size.min(num_rows).max(1),
        workers: resolve_pass_read_workers(ReadPass::Build, options.read_workers),
        avg_geom_bytes: (num_rows > 0).then(|| geom_bytes / num_rows as u64),
        footer,
        // #815: once `auto` spills, its read and window are sized as
        // `bounded`'s; more of them would not make the spill faster.
        profile: pipeline::sizing_profile(options.profile, backing),
    };
    // Output rows per input row across `levels`, from the plan's per-level
    // winner counts: what one window batch fans out to (#716).
    let fanout = |levels: &[usize]| levels.iter().sum::<usize>() as f64 / num_rows.max(1) as f64;
    let (level_stats, engine_timers): (Vec<LevelStat>, Pass2Timers) = match strategy {
        Pass2Strategy::RowsOnce { .. } => unreachable!("run_stages sent it to run_rows_once"),
        // Reference: one in-order re-read per level (pre-#213 behavior).
        #[cfg(test)]
        Pass2Strategy::Serial => (
            ctxs.iter()
                .enumerate()
                .map(|(i, ctx)| {
                    let grants = grant_pass2_read(
                        &mut budget,
                        read_tuning,
                        in_flight_batches,
                        fanout(&hints[i..=i]),
                        1,
                    );
                    let level = write_level_streaming(
                        writer,
                        i,
                        hints[i],
                        StreamRead {
                            source,
                            read_tuning,
                            in_flight: in_flight_batches,
                            window: grants.window.units,
                            row_groups: selected_row_groups,
                        },
                        ctx,
                    );
                    grants.release(&mut budget);
                    level
                        // Serial is a reference/test path (pre-#213 behavior, no
                        // buffered engine); it never feeds `TYLERTOO_PROFILE_JSON`
                        // in production, so its per-level timers are discarded
                        // rather than accumulated.
                        .map(|(o, r, v, _timers)| (o, r, v, 0u64))
                })
                .collect::<Result<_, _>>()?,
            Pass2Timers::default(),
        ),
        // Production: buffer levels 0..n-1 from a single read, then stream the
        // finest (verbatim, largest) level last straight into the writer.
        Pass2Strategy::Pipelined => {
            // Streaming the last level separately exists for ONE reason: it is
            // the verbatim canonical level, far too large to buffer. Under a
            // convert-side zoom ceiling (#541) the coarse job's finest level
            // is an ordinary simplified one, so it joins the buffered set and
            // the whole job costs a single read instead of two.
            let stream_last = ctxs[n - 1].verbatim;
            let buffered = if stream_last { n - 1 } else { n };
            log::info!(
                "[convert] pass 2: building {n} overview level(s) from a single read{}",
                if stream_last {
                    " (finest level streamed last)"
                } else {
                    ""
                }
            );
            let (mut stats, engine_timers) = if buffered > 0 {
                let grants = grant_pass2_read(
                    &mut budget,
                    read_tuning,
                    in_flight_batches,
                    fanout(&hints[..buffered]),
                    buffered,
                );
                ledger = budget;
                let result = pipeline::run_pass2_buffered(
                    writer,
                    &ctxs[..buffered],
                    &hints[..buffered],
                    StreamRead {
                        source,
                        read_tuning,
                        row_groups: selected_row_groups,
                        in_flight: in_flight_batches,
                        window: grants.window.units,
                    },
                    BufferOptions {
                        // The run's own profile: it picks the spill codec,
                        // which an `auto` spill keeps raw (#815).
                        profile: options.profile,
                        backing,
                        out_schema,
                        spill_dir: options.spill_dir.as_deref(),
                        drain: (
                            encode,
                            drain_slot_bytes,
                            grants.read.bytes().saturating_add(grants.window.bytes()),
                        ),
                        budget,
                    },
                    disk_check,
                );
                grants.release(&mut budget);
                let result = result?;
                sink_measurement = result.sink;
                if sink_measurement.downgraded {
                    // #815: a downgraded `auto` reads its finest level as
                    // `bounded` does.
                    read_tuning.profile = super::level::MemoryProfile::Bounded;
                }
                (result.levels, result.timers)
            } else {
                (Vec::new(), Pass2Timers::default())
            };
            if stream_last {
                let grants = grant_pass2_read(
                    &mut budget,
                    read_tuning,
                    in_flight_batches,
                    fanout(&hints[n - 1..]),
                    1,
                );
                if buffered == 0 {
                    ledger = budget;
                }
                let finest = write_level_streaming(
                    writer,
                    n - 1,
                    hints[n - 1],
                    StreamRead {
                        source,
                        read_tuning,
                        in_flight: in_flight_batches,
                        window: grants.window.units,
                        row_groups: selected_row_groups,
                    },
                    &ctxs[n - 1],
                );
                grants.release(&mut budget);
                let (o, r, v, finest_timers) = finest?;
                // #517 S1: the finest level's own stage timers never otherwise
                // reach `engine_timers` (`run_pass2_buffered` only covers
                // levels `0..n-1`) — fold them in so `pass2.stage_secs` in the
                // `TYLERTOO_PROFILE_JSON` dump accounts for every level,
                // matching `pass2.rows` and `phase_walls.pass2`, which already
                // do.
                finest_timers.fold_into(&engine_timers);
                stats.push((o, r, v, 0u64));
            }
            (stats, engine_timers)
        }
    };
    Ok((level_stats, engine_timers, sink_measurement, ledger))
}

/// Fold every emitted level's [`LevelStat`] into the shared bookkeeping
/// (#211): `record_level_outcome` appends a renumbered [`LevelReport`] for a
/// written level, or — for a level the writer omitted because every candidate
/// collapsed during simplification — warns and records the plan in `skipped`,
/// exactly like a plan-time omission. Returns the level reports alongside a
/// parallel `spill_bytes` vector (same push/skip pattern, so the two stay the
/// same length — the `TYLERTOO_PROFILE_JSON` per-level dump).
fn build_level_reports(
    (emitted, floor): (&[EmitLevel], Option<u8>),
    level_stats: Vec<LevelStat>,
    skipped: &mut Vec<SkippedLevelReport>,
    diagnostics: &crate::diagnostics::Diagnostics,
) -> (Vec<LevelReport>, Vec<u64>) {
    let mut level_reports = Vec::with_capacity(emitted.len());
    let mut level_spill_bytes: Vec<u64> = Vec::with_capacity(emitted.len());
    for (e, (outcome, rows, vertices, spill_bytes)) in emitted.iter().zip(level_stats) {
        let reports_before = level_reports.len();
        record_level_outcome(
            outcome,
            (
                SkippedLevelReport {
                    planned_level: e.orig as usize,
                    gsd: e.gsd,
                    zoom: e.zoom,
                },
                floor,
            ),
            (e.hint, rows, vertices),
            &mut level_reports,
            skipped,
            diagnostics,
        );
        if level_reports.len() > reports_before {
            level_spill_bytes.push(spill_bytes);
        }
    }
    (level_reports, level_spill_bytes)
}

/// The resolved ranking tier: the per-row sort keys (absent for the size
/// fallback), the provenance record, and the per-row class groups that line
/// coalescing needs (present only for the class-based tiers).
type ResolvedRanking = (
    Option<Vec<Option<f64>>>,
    RankingProvenance,
    Option<Vec<u32>>,
);

/// Pick the ranking tier, in the same order and with the same logging as the
/// in-memory path.
fn resolve_ranking_tier(
    plan: RankPlan,
    explicit_keys: Vec<Option<f64>>,
    confidence_keys: Vec<Option<f64>>,
    explicit_groups: Vec<u32>,
    collect_lines: bool,
    feature_count: usize,
    point_count: usize,
) -> ResolvedRanking {
    let n = feature_count;
    let size_fallback = || {
        log::info!(
            "overview ranking: no sort key specified or auto-detected; using size + \
             deterministic-hash fallback"
        );
        RankingProvenance {
            mode: "size-fallback".to_string(),
            column: None,
            ranks: None,
            unknown_rank: None,
        }
    };

    // Resolve the tier (same order + logging as the in-memory path). The
    // third element is the all-row class-group vector for coalescing, present
    // only for the class-based tiers (matches `coalesce_group_column`).
    match plan {
        RankPlan::ExplicitSort { name, .. } => {
            log::info!("overview ranking: explicit numeric sort-key column {name:?}");
            (
                Some(explicit_keys),
                RankingProvenance {
                    mode: "explicit-sort-key".to_string(),
                    column: Some(name),
                    ranks: None,
                    unknown_rank: None,
                },
                None,
            )
        }
        RankPlan::ExplicitClass { ranking, .. } => {
            log::info!(
                "overview ranking: explicit class-ranking on column {:?} ({} named classes, unknown_rank={})",
                ranking.column,
                ranking.ranks.len(),
                ranking.unknown_rank
            );
            (
                Some(explicit_keys),
                class_ranking_provenance("class-ranking", &ranking),
                collect_lines.then_some(explicit_groups),
            )
        }
        RankPlan::Auto { roads, confidence } => {
            if let Some(cand) = roads
                .into_iter()
                .find(|c| c.found.len() >= ROAD_VOCAB_MIN_DISTINCT)
            {
                log::info!(
                    "overview ranking: auto-detected Overture road classes in column {:?}; \
                     applying built-in ranking (motorway > … > service > tail)",
                    cand.ranking.column
                );
                let prov = class_ranking_provenance("auto-overture-roads", &cand.ranking);
                (Some(cand.keys), prov, collect_lines.then_some(cand.groups))
            } else if let Some((_, col_name)) = confidence.filter(|_| n > 0 && point_count * 2 >= n)
            {
                log::info!(
                    "overview ranking: auto-detected Overture places confidence column {col_name:?} \
                     (numeric point ranking)"
                );
                (
                    Some(confidence_keys),
                    RankingProvenance {
                        mode: "auto-confidence".to_string(),
                        column: Some(col_name),
                        ranks: None,
                        unknown_rank: None,
                    },
                    None,
                )
            } else {
                (None, size_fallback(), None)
            }
        }
        RankPlan::SizeFallback => (None, size_fallback(), None),
    }
}

/// The writer and the three schemas pass 2 encodes against.
struct LevelWriter {
    writer: OverviewWriter<File>,
    source_schema: Schema,
    cluster_schema: Schema,
    out_schema: Schema,
    /// Input-schema indices of every column except the geometry column.
    non_geom_cols: Vec<usize>,
    /// `Some(cap)` when the #507 preflight raised `--row-group-size` to fit
    /// parquet's row-group ceiling — see
    /// [`ConvertReport::effective_max_row_group_size`].
    effective_max_row_group_size: Option<usize>,
    /// What `writer`'s encode concurrency was granted.
    encode: Grant,
    /// What one more pass-2 drain encode holds ([`encode_price`] at a WKB chunk).
    drain_slot_bytes: u64,
}

/// #541: apply a convert-side zoom ceiling to the planned levels. Returns how
/// many of `planned` are materialized, and the ceiling when it actually
/// truncated the plan (only then is the output a partial overview). Levels
/// above the ceiling leave the #211 skipped report, and their pass-1 tables
/// are released in place.
fn apply_level_ceiling(
    planned: &[EmitLevel],
    ceiling_opt: Option<u8>,
    skipped: &mut Vec<SkippedLevelReport>,
    cluster_tables: &mut Option<ClusterTables>,
    carriers: &mut [CarrierRows],
) -> Result<(usize, Option<u8>), ConvertError> {
    let kept = levels_at_or_above_ceiling(planned, ceiling_opt);
    // Whether the ceiling actually truncated the plan: only then is the file
    // a partial overview (and only then may an empty result be the coarse
    // job's legal "nothing here" rather than a real NoData).
    let truncated_at =
        (kept < planned.len()).then(|| ceiling_opt.expect("only a ceiling drops planned levels"));
    if kept == 0 {
        // Every planned level is finer than the ceiling (#211 auto-clamp took
        // the coarse ones). Pass 1, the assignment and any `--save-plan` are
        // done and valid; there is just nothing for THIS job to write.
        return Err(ConvertError::NothingAtOrBelowCeiling {
            ceiling: truncated_at.expect("kept == 0 < planned.len()"),
        });
    }
    if let Some(ceiling) = truncated_at {
        log::info!(
            "[convert] level ceiling z{ceiling}: materializing {kept} of {} planned \
             overview level(s) — pass 1, the level assignment and any saved plan \
             stay full-range",
            planned.len()
        );
        // A level above the ceiling was never going to be written, so it is
        // not an omission the #211 auto-clamp should report.
        skipped.retain(|s| s.zoom.is_none_or(|z| z <= ceiling));
        // #541 review: the per-level pass-1 tables are indexed by PLANNED
        // level. The levels finer than the deepest kept one are never
        // materialized, so their cluster tables and carrier lists would only
        // sit resident through pass 2. Emptied in place (not truncated) so
        // every `orig`-indexed lookup stays valid.
        let deepest = planned[kept - 1].orig as usize;
        if let Some(tables) = cluster_tables.as_mut() {
            for t in tables.iter_mut().skip(deepest + 1) {
                *t = Default::default();
            }
        }
        for c in carriers.iter_mut().skip(deepest + 1) {
            *c = CarrierRows::default();
        }
    }
    Ok((kept, truncated_at))
}

/// Footer provenance only pass 2's setup knows, recorded when the writer is
/// created (#541 review).
struct FooterFacts {
    /// How the ranking was chosen (`Generalization::ranking`).
    ranking_provenance: RankingProvenance,
    /// Whether any chain at any planned non-canonical level joined two or
    /// more segments (`CoalescingProvenance::merged`).
    coalesce_merged: bool,
    /// The zoom ceiling, when it truncated the level plan
    /// (`Generalization::zoom_ceiling`).
    zoom_ceiling: Option<u8>,
    /// The resolved entry-zoom ladder (`Generalization::entry_zoom`, #446).
    entry_zoom: Option<EntryZoomProvenance>,
    /// The `--cluster-categories` slots (`ClusteringProvenance::categories`,
    /// #827).
    cluster_categories: Option<ClusterCategories>,
}

/// The materialized levels' chain tables (`planned[..kept]`), taken from
/// the tables pass 1 built or the plan saved (#570, #546), and whether any
/// planned level's chains merged (#379 / #541 review).
///
/// Levels from `finest`, the one thinning counts from, down have none: every
/// line is its own row there. A coarser level without a table is an error,
/// never a rebuild: no line scratch survives pass 1, and a replay never had
/// one. Pass 1 keeps every level `kept` covers and a plan supplies every
/// level, so only a damaged plan gets here.
fn pass2_coalesce(
    prebuilt: Option<CoalesceBuild>,
    inputs: CoalescePlan<'_>,
) -> Result<(Vec<Option<CoalesceTable>>, bool), ConvertError> {
    let CoalescePlan {
        planned,
        kept,
        finest,
        options,
    } = inputs;
    let Some(build) = prebuilt else {
        return Ok(((0..kept).map(|_| None).collect(), false));
    };
    let mut by_level = build.tables;
    let tables = planned[..kept]
        .iter()
        .map(|e| {
            let level = e.orig as usize;
            if matches!(options.mode, Mode::Partitioning) || level >= finest {
                return Ok(None);
            }
            by_level
                .get_mut(level)
                .and_then(Option::take)
                .map(Some)
                .ok_or_else(|| {
                    super::convert::InvalidOption::plan(format!(
                        "--plan: holds no coalesce chain table for level {level}"
                    ))
                })
        })
        .collect::<Result<_, _>>()?;
    Ok((tables, build.merged))
}

fn create_level_writer(
    output_path: &Path,
    descriptor: &ResolvedSchema,
    emitted: &[EmitLevel],
    options: &ConvertOptions,
    (budget, row_bytes): (&mut MemoryBudget, Option<u64>),
    facts: FooterFacts,
    diagnostics: &crate::diagnostics::Diagnostics,
) -> Result<LevelWriter, ConvertError> {
    let input_schema = descriptor.schema();
    // --- Writer setup (identical to the in-memory path). ---------------------
    // Writer schemas: base + point_count when clustering (Q4) + coalesced_count
    // when coalescing (Q3).
    let geom_name = descriptor
        .geometry_name()
        .expect("preflight checked geometry")
        .to_owned();
    let geom_idx = input_schema.index_of(&geom_name)?;
    let (source_schema, cluster_schema, out_schema) =
        build_level_schemas(descriptor, options, facts.cluster_categories.as_ref());

    let writer_levels: Vec<LevelSpec> = emitted
        .iter()
        .map(|e| LevelSpec::new(e.gsd, e.zoom))
        .collect();
    let emitted_gsds: Vec<f64> = emitted.iter().map(|e| e.gsd).collect();
    let level_row_counts: Vec<usize> = emitted.iter().map(|e| e.hint).collect();
    let mut writer_opts = build_writer_options(
        writer_levels,
        &emitted_gsds,
        &level_row_counts,
        descriptor,
        facts.ranking_provenance,
        options,
        diagnostics,
    )?;
    writer_opts.primary_column = Some(geom_name.clone());
    record_coalesce_merged(writer_opts.generalization.as_mut(), facts.coalesce_merged);
    if let Some(g) = writer_opts.generalization.as_mut() {
        g.zoom_ceiling = facts.zoom_ceiling;
        g.entry_zoom = facts.entry_zoom;
        if let Some(c) = g.clustering.as_mut() {
            c.categories = facts.cluster_categories;
        }
    }
    // #507: `build_writer_options` may have raised the cap to fit parquet's
    // row-group ceiling. Record it before the options move into the writer.
    let effective_max_row_group_size = (writer_opts.max_row_group_size
        != options.max_row_group_size)
        .then_some(writer_opts.max_row_group_size);
    let encodes = budget.encode_concurrency(
        options.profile,
        rayon::current_num_threads(),
        encode_price(&writer_opts, &level_row_counts, options.mode, row_bytes, 1),
    );
    let drain_slot_bytes = encode_price(
        &writer_opts,
        &level_row_counts,
        options.mode,
        row_bytes,
        super::writer::WKB_ENCODE_CHUNK_ROWS as u64,
    )
    .bytes;
    log::info!(
        "[convert] writer: {} concurrent row-group encode(s) x {} B, {} B left",
        encodes.units,
        encodes.unit_bytes,
        budget.remaining(),
    );
    writer_opts.encode_concurrency = encodes.units;
    // #817 W1: a level's encodes run on under the next, holding up to two
    // levels' row groups; `bounded` keeps its one-level envelope.
    writer_opts.overlap_levels = !matches!(options.profile, super::level::MemoryProfile::Bounded);

    let writer = OverviewWriter::create(output_path, &out_schema, writer_opts)?;

    // Over pass 2's batches: the input's columns and its `input_row`.
    let non_geom_cols: Vec<usize> = (0..source_schema.fields().len())
        .filter(|&c| c != geom_idx)
        .collect();

    Ok(LevelWriter {
        writer,
        source_schema,
        cluster_schema,
        out_schema,
        non_geom_cols,
        effective_max_row_group_size,
        encode: encodes,
        drain_slot_bytes,
    })
}

/// Decoded copies of its row group one in-flight writer encode holds (#545):
/// the Arrow rows the writer slices off, the WKB chunks it builds from them,
/// the column writers' pages and the encoded chunks waiting to be appended.
/// Measured (`.788/PROFILE-LOG.md`, dhat, `bounded` under a 2 GiB budget, 4
/// encodes): NZ parcels' writer held 54.8 MiB per encode at its peak, 4.8×
/// a 10,000-row group of [`footer_price`]; Moldova's 17 MiB, 0.84×.
/// Priced at the worse one.
const ENCODE_COPIES: u64 = 5;

/// What one in-flight row-group encode holds (#545): [`ENCODE_COPIES`] of
/// the level's largest row group. Row-group sizes follow
/// the writer's own per-level split ([`super::writer::projected_row_groups`]);
/// a row is priced as the sink prices it ([`MemoryBudget::output_row_bytes`]). A group is priced at `min_rows` at least: a pass-2 drain slot (#817
/// B1) also admits one WKB chunk of up to
/// [`WKB_ENCODE_CHUNK_ROWS`](super::writer::WKB_ENCODE_CHUNK_ROWS) rows.
fn encode_price(
    writer_opts: &OverviewWriterOptions,
    level_row_counts: &[usize],
    mode: Mode,
    row_bytes: Option<u64>,
    min_rows: u64,
) -> Price {
    let finest_zoom = writer_opts.levels.last().and_then(|l| l.zoom);
    let largest = writer_opts
        .levels
        .iter()
        .zip(level_row_counts)
        .map(|(level, &rows)| {
            let groups = super::writer::projected_row_groups(
                &[rows],
                writer_opts.max_row_group_size,
                writer_opts.row_group_size_policy,
                &[level.zoom],
                finest_zoom,
            );
            rows.div_ceil(groups.max(1))
        })
        .max()
        .unwrap_or(0)
        .max(1) as u64;
    let largest = largest.max(min_rows);
    let bytes = largest
        .saturating_mul(MemoryBudget::with_available(None).output_row_bytes(mode, None, row_bytes))
        .saturating_mul(ENCODE_COPIES)
        .max(1);
    if row_bytes.is_some() {
        Price::new(bytes, PriceBasis::Footer)
    } else {
        Price::model(bytes)
    }
}

/// The winner tables: which level each row belongs to, and how many rows each
/// level gets.
///
/// Built from the pass-1 feature scratch, which this stage frees before it
/// returns. Everything here is O(dataset); pass 2 only carries the row-indexed
/// `min_levels` byte table plus the cluster and coalesce tables.
pub(super) struct WinnerTables {
    /// The resolved level plan: `(gsd, zoom)` per planned level.
    pub(super) level_specs: Vec<(f64, Option<u8>)>,
    /// Cluster tables (Q4), or `None` when clustering is off.
    pub(super) cluster_tables: Option<ClusterTables>,
    /// `--cluster-categories` slot labels, indexed by category slot (#827).
    pub(super) cluster_categories: Option<Vec<String>>,
    /// Per-row geometry kinds (Q3), or `None` when line coalescing is off.
    pub(super) kinds: Option<Vec<FeatureKind>>,
    /// The chain tables the per-level counts were computed from (#570), ready
    /// for pass 2 to consume instead of running the whole chain stage again;
    /// on the `--plan` path, the ones the plan saved. `None` when coalescing
    /// is off.
    pub(super) coalesce_build: Option<CoalesceBuild>,
    /// Coarsest level per INPUT ROW; [`UNASSIGNED_LEVEL`] for skipped rows.
    pub(super) min_levels: Vec<u8>,
    /// Per-level winner counts, cumulative in duplicating mode.
    pub(super) counts: Vec<usize>,
    /// Per planned level, the sorted row indices of the tiny-polygon
    /// accumulator's carriers (#384); empty per level unless it applies.
    pub(super) carriers: Vec<CarrierRows>,
    pub(super) finest: usize,
    /// #802: the dataset's junction pins; `None` without polygons.
    pub(super) junctions: Option<JunctionNodes>,
}

/// The per-level coalesce chain tables, built once (#570).
///
/// The streaming engine needs each non-canonical level's chain COUNT before it
/// can plan the levels at all (a level with no rows is omitted, §7.3, and the
/// count is the writer's row-group hint), and it needs that level's chain
/// TABLE in pass 2. Both come out of the same chain-stage run, so pass 1 keeps
/// what it built rather than pass 2 running the whole stage a second time.
pub(super) struct CoalesceBuild {
    /// Per PLANNED level (`level_specs` index), that level's chain table.
    /// `None` at the canonical level, and at levels a zoom ceiling will not
    /// materialize unless a plan is being saved — a table pass 2 would throw
    /// away is dropped here instead of sitting resident through pass 1.
    pub(super) tables: Vec<Option<CoalesceTable>>,
    /// Whether ANY non-canonical level's chains merged two or more segments
    /// (`CoalescingProvenance::merged`). Evaluated over every planned level,
    /// materialized or not: a level omitted for having no rows has no chains
    /// to merge.
    pub(super) merged: bool,
}

/// Whether a level with this zoom can be materialized under `ceiling`.
///
/// The per-level form of [`levels_at_or_above_ceiling`]'s predicate. That one
/// takes a prefix (levels run coarse→fine with ascending zooms); this one
/// tests a level on its own, so a hypothetical non-monotone plan could differ
/// — only ever by caching a table pass 2 does not want, which it then drops.
fn level_within_ceiling(zoom: Option<u8>, ceiling: Option<u8>) -> bool {
    match (zoom, ceiling) {
        (Some(z), Some(c)) => z <= c,
        _ => true,
    }
}

/// Per planned level, the rows the coalesced lines contribute (the level's
/// surviving chain count; every collected line at the canonical level), plus
/// the chain tables pass 2 and a saved plan consume (#570, #546).
///
/// The levels run in parallel waves of at most [`chain_stage_wave`] levels,
/// sized against the profile's pass-1 memory budget: every level runs the
/// chain stage over the WHOLE line scratch, so its transient is a multiple
/// of the scratch, and all levels at once (15 on a z0–z14 ladder) is that
/// multiple times the level count. Pass 1 now runs every planned level, even
/// ones that end up empty and that pass 2 never used to build, so without a
/// bound a run whose coarse levels are empty peaks higher than it did when
/// only pass 2 built tables (#579 review).
fn coalesce_level_counts(
    memory: MemoryBudget,
    scratch: &CoalesceScratch,
    level_specs: &[(f64, Option<u8>)],
    options: &ConvertOptions,
    diagnostics: &crate::diagnostics::Diagnostics,
) -> (Vec<usize>, CoalesceBuild) {
    let finest = options.thinning_level(level_specs);
    let line_bytes: u64 = scratch.geoms.iter().map(collected_line_bytes).sum();
    let budget = memory.allowance(options.profile);
    let wave = chain_stage_wave(level_specs.len(), scratch.rows.len(), line_bytes, budget);
    coalesce_level_counts_in_waves(
        scratch,
        CoalesceCountPlan {
            level_specs,
            finest,
            options,
            wave,
        },
        diagnostics,
    )
}

/// How many levels' chain stages [`coalesce_level_counts`] runs at once:
/// what `budget` holds beyond the stage's resident bytes
/// ([`chain_stage_resident_bytes`] of `lines` lines, `line_bytes` modelled),
/// over one level's modelled transient, clamped to `1..=levels`. No line
/// bytes (or an unbounded `speed` budget) means no bound.
fn chain_stage_wave(levels: usize, lines: usize, line_bytes: u64, budget: u64) -> usize {
    let levels = levels.max(1);
    let per_level = line_bytes.saturating_mul(CHAIN_STAGE_TRANSIENT_FACTOR);
    if per_level == 0 {
        return levels;
    }
    let free = budget.saturating_sub(chain_stage_resident_bytes(lines, line_bytes));
    usize::try_from(free / per_level)
        .unwrap_or(usize::MAX)
        .clamp(1, levels)
}

/// [`coalesce_level_counts`] with an explicit wave size. The result does not
/// depend on `wave`: each level's run is independent of every other's, and
/// results are collected in level order.
fn coalesce_level_counts_in_waves(
    scratch: &CoalesceScratch,
    inputs: CoalesceCountPlan<'_>,
    diagnostics: &crate::diagnostics::Diagnostics,
) -> (Vec<usize>, CoalesceBuild) {
    let CoalesceCountPlan {
        level_specs,
        finest,
        options,
        wave,
    } = inputs;
    let num_levels = level_specs.len();
    // Phase 1 of the chain stage, shared by every level (#817 A2); none
    // when the canonical level is the only one.
    let lines = (0..num_levels)
        .any(|l| l < finest)
        .then(|| scratch.exact_chains(options));
    let wave = wave.max(1);
    log::info!(
        "[convert] building the tables of coalesce chains for {num_levels} level(s) \
         ({} candidate line(s), {wave} level(s) at a time)",
        scratch.rows.len()
    );
    // One run per level, `wave` levels at a time, producing BOTH the count
    // the level plan needs and the table pass 2 needs.
    let levels: Vec<usize> = (0..num_levels).collect();
    let mut per_level: Vec<(usize, Option<CoalesceTable>, bool)> = Vec::with_capacity(num_levels);
    for chunk in levels.chunks(wave) {
        per_level.par_extend(chunk.par_iter().map(|&level| {
            if level >= finest {
                // Nothing is thinned here: every collected line is its own
                // row, and there is no chain table.
                return (scratch.rows.len(), None, false);
            }
            let gsd = level_specs[level].0;
            let lines = lines
                .as_ref()
                .expect("a non-canonical level implies the exact join");
            let (table, hint) = super::convert::build_level_coalesce_table_and_hint(
                lines,
                level,
                finest,
                gsd,
                options,
                diagnostics,
            );
            let merged = coalesce_table_merged(&table);
            // A saved plan carries every level's table (#546).
            let keep = options.save_plan.is_some()
                || level_within_ceiling(level_specs[level].1, options.zoom_ceiling);
            (hint, keep.then_some(table), merged)
        }));
    }
    let mut counts = Vec::with_capacity(num_levels);
    let mut tables = Vec::with_capacity(num_levels);
    let mut merged_anywhere = false;
    for (hint, table, merged) in per_level {
        counts.push(hint);
        tables.push(table);
        merged_anywhere |= merged;
    }
    let build = CoalesceBuild {
        tables,
        merged: merged_anywhere,
    };
    (counts, build)
}

fn resolve_winner_tables(
    ctx: &Pass1Ctx<'_>,
    inputs: AssignmentInputs<'_>,
    rss: &mut RssTracker,
) -> Result<WinnerTables, ConvertError> {
    let AssignmentInputs {
        features,
        acc_values,
        categories,
        areas,
        coalesce_scratch,
        line_tally,
        num_rows,
    } = inputs;
    let memory = *ctx.budget;
    let options = ctx.config.options();
    let diagnostics = ctx.diagnostics;
    // --- Winner tables (assignment + Q2 density budget). ---------------------
    let level_specs = options.levels.resolve(options.gsd_base)?;
    let level_gsds: Vec<f64> = level_specs.iter().map(|(g, _)| *g).collect();

    let t_assign = Instant::now();
    // #306: cap the transient winner-grid memory (the pass-1 peak #300's [rss]
    // logs pinned) at the profile-derived RAM budget; `speed` stays unbounded.
    // Zoom-band representation selector (#317 / #279): per-level
    // representations, parallel to the plan.
    let level_reprs = super::convert::level_representations(&level_specs, &options.representation);
    // Thinning sees the ladder down to its base level only, where every
    // feature left over lands.
    let base = options.thinning_level(&level_specs);
    let thinned_gsds = &level_gsds[..level_gsds.len().min(base + 1)];
    let mut assignment = assign_levels_bounded(
        features,
        thinned_gsds,
        &options.assign,
        memory
            .allowance(options.profile)
            .saturating_sub(memory.estimate(
                super::memory::MemoryPhase::Assign,
                features.len() as u64,
                None,
            )),
        &level_reprs,
    );
    let assign_secs = t_assign.elapsed().as_secs_f64();
    let t_budget = Instant::now();
    // #875: the accumulator reads the levels from before the budget, so a
    // polygon the rate drops never returns as a square. One byte per feature
    // instead of keeping the cell-winner table, and only when the budget can
    // move a polygon (it leaves unbudgeted kinds at their cell-winner level)
    // and the accumulator will read it.
    let snapshot = options.density.enabled
        && options.density.kinds.polygons
        && accumulate_levels(options, &level_specs, &level_reprs)
            .iter()
            .any(|l| l.enabled);
    let cell_winner_levels: Option<Vec<u8>> =
        snapshot.then(|| assignment.assignments.iter().map(|a| a.min_level).collect());
    if options.density.enabled {
        assignment = apply_density_budget(
            &assignment,
            features,
            thinned_gsds,
            &options.assign,
            &options.density,
        );
    }
    log::debug!(
        "[profile] assignment+budget: {:.2}s (assign {:.2}s + budget {:.2}s)",
        t_assign.elapsed().as_secs_f64(),
        assign_secs,
        t_budget.elapsed().as_secs_f64()
    );
    log::info!(
        "[convert] level assignment complete: {} level(s) in {:.1}s",
        level_gsds.len(),
        t_assign.elapsed().as_secs_f64()
    );
    // Pass-1 winner tables (bboxes/kinds/sort-keys for every feature across all
    // levels) are the O(dataset) peak candidate flagged in #295.
    rss.log_phase("assignment+budget (winner tables)");

    // The feature-parallel winner table (coarsest level per FEATURE, in
    // `features` order) feeds the cluster stage and the per-level counts.
    let mut feat_min_levels: Vec<u8> = assignment.assignments.iter().map(|a| a.min_level).collect();
    drop(assignment);
    // An entry-zoom ladder is authoritative past the base level too.
    if base + 1 < level_gsds.len() {
        for (level, &entry) in feat_min_levels.iter_mut().zip(features.entry_levels()) {
            if entry != NO_ENTRY_LEVEL && usize::from(entry) > base {
                *level = entry.min((level_gsds.len() - 1) as u8);
            }
        }
    }

    // #384: tiny-polygon accumulator — per level, the carriers that stand in
    // for the sub-visible polygons the level dropped. Row-indexed like the
    // winner table; empty per level unless the accumulator applies there.
    let carriers = build_carriers(
        options,
        features,
        cell_winner_levels.as_deref().unwrap_or(&feat_min_levels),
        areas,
        &level_specs,
        &level_reprs,
    );
    drop(cell_winner_levels);

    // Cluster tables (Q4): built from the pass-1 features + final winner
    // table, before the O(N) scratch is freed. Memory afterwards is
    // O(non-singleton clusters), carried into pass 2 alongside `min_levels`.
    // Accumulate values are extracted per ROW; the cluster stage indexes them
    // by feature position, so remap through each feature's row index.
    // #827: each feature's category slot, ranked over the features.
    let (category_slots, cluster_categories) = categories
        .map(|c| {
            let ids: Vec<u32> = features.indices().iter().map(|&i| c.rows[i]).collect();
            super::cluster::category_slots(
                &ids,
                &c.values.into_values(),
                super::cluster::MAX_CLUSTER_CATEGORIES,
                GroupInterner::NULL_GROUP,
            )
        })
        .unzip();
    let cluster_tables: Option<ClusterTables> = if options.cluster {
        let acc_feat: Vec<Vec<Option<f64>>> = acc_values
            .iter()
            .map(|vals| features.indices().iter().map(|&i| vals[i]).collect())
            .collect();
        Some(super::convert::build_verified_cluster_tables(
            features,
            &feat_min_levels,
            &level_gsds,
            &acc_feat,
            category_slots.as_deref(),
            options,
        )?)
    } else {
        None
    };
    drop(acc_values);
    drop(category_slots);

    // Coalescing (Q3): keep the per-row kinds (1 byte/row — line rows bypass
    // the winner table at coalesced levels; skipped-geometry rows default to
    // Point, which never matches the Line bypass) and the pass-1 line
    // scratch; apply the memory guard.
    // Judged on pass 1's whole-input tally, not on what the scratch happens
    // to hold: over the ceiling, pass 1 has already released the buffer
    // (#449) and hands `None` — but the totals are exact either way, so this
    // reaches the same verdict (and logs the same numbers) as it did when
    // the whole buffer survived to be measured here.
    let (tally_lines, tally_bytes) = line_tally;
    let coalesce_on =
        coalesce_effective(options, ctx.budget, tally_lines, tally_bytes, diagnostics);
    let kinds: Option<Vec<FeatureKind>> = (options.coalesce_lines || options.save_plan.is_some())
        .then(|| {
            let mut k = vec![FeatureKind::Point; num_rows];
            for (pos, &row) in features.indices().iter().enumerate() {
                k[row] = features.kind(pos);
            }
            k
        });
    let coalesce_scratch = coalesce_scratch.filter(|_| coalesce_on);

    let num_levels = level_gsds.len();
    let finest = num_levels.saturating_sub(1);

    // The ROW-indexed winner table pass 2 addresses (`row_offset + i`), one
    // byte per input row. Skipped-geometry rows keep the UNASSIGNED sentinel,
    // which matches no level in either mode (the level plan is capped at
    // [`super::convert::MAX_LEVELS`] levels, so `finest < u8::MAX`).
    let mut min_levels = vec![UNASSIGNED_LEVEL; num_rows];
    for (&row, &ml) in features.indices().iter().zip(&feat_min_levels) {
        min_levels[row] = ml;
    }
    // The budget only defers cell winners, so every pre-budget carrier is
    // still a non-member: pass 2's is_carrier_row requires min_level > level.
    debug_assert!(carriers
        .iter()
        .enumerate()
        .all(|(li, rows)| rows.iter().all(|row| usize::from(min_levels[row]) > li)));

    // Per-level winner counts (exact row counts in partitioning mode; in
    // duplicating mode exact up to simplification drops — used as the writer's
    // row-group sizing hint and for empty-level omission). With coalescing,
    // line rows leave the winner table at non-canonical levels: their count
    // is the level's surviving chain count instead (computed by running the
    // chain stage per level, which also builds the simplified tables pass 2
    // consumes, #570; see `coalesce_level_counts`).
    let mut hist = vec![0usize; num_levels];
    for (pos, &ml) in feat_min_levels.iter().enumerate() {
        if coalesce_scratch.is_some() && features.kind(pos) == FeatureKind::Line {
            continue; // counted via the per-level chain stage below
        }
        hist[(ml as usize).min(finest)] += 1;
    }
    drop(feat_min_levels);
    // Free the pass-1 O(N) table (`FeatureTable::MAX_BYTES_PER_ROW`) before
    // pass 2. `take` drops every column outright, which is what the old
    // `clear` + `shrink_to_fit` pair was reaching for.
    *features = FeatureTable::new();
    let (counts, coalesce_build) =
        level_counts(ctx, hist, &carriers, coalesce_scratch, &level_specs, rss);

    Ok(WinnerTables {
        level_specs,
        cluster_tables,
        cluster_categories,
        kinds,
        coalesce_build,
        min_levels,
        counts,
        carriers,
        finest,
        junctions: None,
    })
}

/// Per-level row counts from the per-level winner histogram (`hist`): made
/// cumulative in duplicating mode, plus each level's carriers, plus the
/// coalesced chain counts (which also builds the chain tables, #570). Shared
/// by the table and the streamed (#928) assignment.
fn level_counts(
    ctx: &Pass1Ctx<'_>,
    hist: Vec<usize>,
    carriers: &[CarrierRows],
    coalesce_scratch: Option<CoalesceScratch>,
    level_specs: &[(f64, Option<u8>)],
    rss: &mut RssTracker,
) -> (Vec<usize>, Option<CoalesceBuild>) {
    let memory = *ctx.budget;
    let options = ctx.config.options();
    let diagnostics = ctx.diagnostics;
    let mut counts: Vec<usize> = match options.mode {
        Mode::Duplicating => hist
            .iter()
            .scan(0usize, |acc, &c| {
                *acc += c;
                Some(*acc)
            })
            .collect(),
        Mode::Partitioning => hist,
    };
    // #384: carriers are members of their level only (not of finer ones —
    // there the feature is either a real member already or absent).
    for (count, level_carriers) in counts.iter_mut().zip(carriers) {
        *count += level_carriers.len();
    }
    let mut coalesce_build = None;
    if let Some(scratch) = coalesce_scratch {
        // Duplicating only (partitioning + coalescing is rejected upstream).
        let (chain_counts, build) =
            coalesce_level_counts(memory, &scratch, level_specs, options, diagnostics);
        for (count, chains) in counts.iter_mut().zip(chain_counts) {
            *count += chains;
        }
        coalesce_build = Some(build);
        // Everything downstream reads the chain tables, never the lines.
        release_in_parallel(scratch.geoms);
        // A boundary sample only: the background sampler keeps crediting the
        // assignment phase, whose name set the profile JSON pins (#571).
        rss.log_phase("coalesce chain stage");
    }

    (counts, coalesce_build)
}

/// #928: the [`WinnerTables`] of a streamed assignment. Everything the
/// table path computes after `min_levels` and the carriers is computed the
/// same way here; the cluster stage never runs (the gate excludes it).
fn resolve_streamed_winner_tables(
    ctx: &Pass1Ctx<'_>,
    assigned: StreamAssigned,
    coalesce_scratch: Option<CoalesceScratch>,
    line_tally: (usize, u64),
    rss: &mut RssTracker,
) -> Result<WinnerTables, ConvertError> {
    let options = ctx.config.options();
    let level_specs = options.levels.resolve(options.gsd_base)?;
    let num_levels = level_specs.len();
    let finest = num_levels.saturating_sub(1);
    let StreamAssigned {
        min_levels,
        kinds,
        carriers,
        memory,
        ..
    } = assigned;
    let rows = min_levels.len().max(1) as f64;
    log::info!(
        "[assign] streamed assignment memory: min_levels {} B ({:.2} B/row), kinds {} B \
         ({:.2} B/row), carriers {} B ({:.2} B/row, {} row(s)), line cell maps {} B \
         ({} cell(s), {:.2} B/row), carrier patch maps {} B ({} patch(es), {:.2} B/row), \
         eviction schedule {} B ({:.2} B/row); maps at peak live size",
        memory.min_levels,
        memory.min_levels as f64 / rows,
        memory.kinds,
        memory.kinds as f64 / rows,
        memory.carriers,
        memory.carriers as f64 / rows,
        carriers.iter().map(CarrierRows::len).sum::<usize>(),
        memory.cell_maps,
        memory.cells,
        memory.cell_maps as f64 / rows,
        memory.patch_maps,
        memory.patches,
        memory.patch_maps as f64 / rows,
        memory.eviction,
        memory.eviction as f64 / rows,
    );
    rss.log_phase("assignment+budget (winner tables)");
    let (tally_lines, tally_bytes) = line_tally;
    let coalesce_on = coalesce_effective(
        options,
        ctx.budget,
        tally_lines,
        tally_bytes,
        ctx.diagnostics,
    );
    let coalesce_scratch = coalesce_scratch.filter(|_| coalesce_on);
    let mut hist = vec![0usize; num_levels];
    for (row, &ml) in min_levels.iter().enumerate() {
        if ml == UNASSIGNED_LEVEL {
            continue;
        }
        let line = || kinds.as_ref().is_some_and(|k| k[row] == FeatureKind::Line);
        if coalesce_scratch.is_some() && line() {
            continue; // counted via the per-level chain stage
        }
        hist[usize::from(ml).min(finest)] += 1;
    }
    let (counts, coalesce_build) =
        level_counts(ctx, hist, &carriers, coalesce_scratch, &level_specs, rss);
    Ok(WinnerTables {
        level_specs,
        cluster_tables: None,
        cluster_categories: None,
        kinds,
        coalesce_build,
        min_levels,
        counts,
        carriers,
        finest,
        junctions: None,
    })
}

/// Free `items` across the rayon pool (#817 T1): one thread freeing
/// millions of geometries is a serial stretch in no phase. Export frees its
/// spill buckets the same way.
fn release_in_parallel<I>(items: I)
where
    I: IntoParallelIterator,
{
    items.into_par_iter().for_each(drop);
}

/// Footer-only preparation: everything the convert driver settles before the
/// first data page is read.
///
/// Schema and CRS checks, reserved-column renames (#288), attribute-filter
/// binding (#315), row-group pruning (#102 / #315), and the pass-0 staging of
/// the selected groups to local disk (#286/#287).
struct Preflight {
    descriptor: ResolvedSchema,
    budget: MemoryBudget,
    /// `options` with reserved-column renames applied; the driver borrows this
    /// for the rest of the conversion.
    options: ConvertOptions,
    crs: Crs,
    geom_idx: usize,
    /// Schema indices of the accumulate columns (Q4).
    acc_cols: Vec<usize>,
    bbox_query: Option<BboxQuery>,
    /// `--mask` (#826), indexed for pass 1's exact test.
    mask: Option<super::mask::MaskIndex>,
    bound_filter: Option<super::filter::BoundFilter>,
    selected_row_groups: Option<RowGroupSelection>,
    row_groups_total: usize,
    row_groups_read: usize,
    /// The input declared no CRS and WGS84 was assumed (#451); carried to
    /// the report.
    crs_assumed_wgs84: bool,
    /// The input's GeoParquet `version` (#708).
    geo_version: crate::resolved_schema::GeoVersion,
    /// The #543 pass-1 memory verdict this preflight reached, carried to the
    /// `TYLERTOO_PROFILE_JSON` dump (#626 item 4).
    pass1_memory: super::convert::Pass1MemoryReport,
    /// The level assignment path (#928), decided before pass 1 so the memory
    /// verdict prices the path that runs.
    assign: AssignPath,
    /// What pass 0 staged (#788), for the dump's `pass0` record; filled by
    /// `run_front_half` after the preflight.
    pass0: Option<Pass0Record>,
}

impl Preflight {
    /// #546: take a data shard's read selection, widened by its coalesced
    /// chains, and redo what the preflight derived from the selection.
    fn widen_selection(
        &mut self,
        read: RowGroupSelection,
        source: &ConvertSource,
        diagnostics: &crate::diagnostics::Diagnostics,
    ) -> Result<(), ConvertError> {
        diagnostics.set_input_rows(source.stream_row_locator(Some(&read))?);
        self.options.read_batch_size = source.read_batch_rows(
            Some(&read),
            None,
            self.options.read_batch_size,
            tylertoo_io::byte_array_limit(),
        )?;
        super::convert::prepare_staging(source, Some(&read), &self.options);
        self.row_groups_read = read.total_selected();
        self.selected_row_groups = Some(read);
        Ok(())
    }
}

/// Pass 0 for a remote input, in its own RSS phase, then back to `resume`.
fn stage_pass0(
    source: &ConvertSource,
    preflight: &mut Preflight,
    rss: &RssTracker,
    resume: &str,
    diagnostics: &crate::diagnostics::Diagnostics,
) {
    if source.is_remote() {
        rss.enter_phase("pass0 staging");
        let profile = preflight.options.profile;
        preflight.pass0 = stage_input_pass0(
            source,
            preflight.selected_row_groups.as_ref(),
            preflight.row_groups_read,
            (&mut preflight.budget, profile),
            diagnostics,
        );
        rss.enter_phase(resume);
    }
}

fn preflight(
    source: &ConvertSource,
    options: &ConvertOptions,
    diagnostics: &crate::diagnostics::Diagnostics,
    overview: Option<(&Path, Pass2Strategy)>,
) -> Result<Preflight, ConvertError> {
    // Probe once for this conversion; every phase borrows the resulting budget.
    preflight_with_memory_limit(
        source,
        options,
        MemoryBudget::probe().limit,
        super::convert::skip_memory_preflight_from_env(),
        diagnostics,
        overview,
    )
}

/// [`preflight`] with an explicit pass-1 memory-floor limit and
/// escape-hatch decision for the #543 memory-policy tests.
fn preflight_with_memory_limit(
    source: &ConvertSource,
    options: &ConvertOptions,
    memory_limit: Option<super::pipeline::MemoryLimit>,
    skip_memory_preflight: bool,
    diagnostics: &crate::diagnostics::Diagnostics,
    overview: Option<(&Path, Pass2Strategy)>,
) -> Result<Preflight, ConvertError> {
    diagnostics.set_accounting_spill_dir(options.spill_dir.as_deref());
    diagnostics
        .set_python_loss_budget(MemoryBudget::from_limit(memory_limit).python_loss_allowance());
    // Schema checks (level column, geometry column) — footer-only reads.
    // (For a remote source, #210, the footer is range-fetched once here and
    // cached across the passes below. For a multi-partition source the
    // schema is the validated union schema and the key-value metadata is
    // partition 0's — construction proved all parts agree.)
    // CRS detection + rejection (spec Q3) — footer metadata only.
    let descriptor = source.resolved_schema()?.transformed(source.schema()?, &[]);
    let (crs, crs_assumed_wgs84) =
        super::convert::crs_from_resolved(&descriptor, &source.display_name(), diagnostics)?;
    if crs_assumed_wgs84 {
        super::convert::warn_assumed_wgs84(source, diagnostics);
    }
    let geo_version = crate::resolved_schema::GeoVersion::of_parts(
        source
            .resolved_schemas()?
            .iter()
            .map(|r| r.declared_version()),
    );

    // Reserved-column collisions (#288) are resolved BEFORE row-group
    // selection so the attribute filter (#315) can bind against the final
    // (possibly renamed) schema; the rename is metadata-only and never
    // affects the footer statistics either pruning path reads. See the
    // full #288 rationale on the block below.
    let mut resolved = options.clone();
    let (input_schema, renames) = resolve_reserved_column_collisions(&descriptor, &mut resolved);
    let temporary = matches!(
        overview,
        Some((
            _,
            Pass2Strategy::RowsOnce {
                layout: Layout::Working,
                ..
            }
        ))
    );
    super::convert::warn_renames(&renames, options, temporary, diagnostics);
    let descriptor = descriptor.transformed(input_schema, &renames);
    let input_schema = descriptor.schema();
    let options = &resolved;

    // Found early (#563) so the oversized-geometry-column preflight below
    // can name the column before any row-group selection or staging reads
    // it. The geometry column is never one of the #288 reserved names, so
    // it is never touched by the rename above.
    let geom_idx = descriptor
        .geometry_name()
        .and_then(|n| input_schema.index_of(n).ok())
        .ok_or_else(|| ConvertError::NoGeometryColumn {
            input: source.display_name(),
        })?;

    // Attribute filter (#315): parse + bind against the input schema.
    // Syntax was already validated in `validate_options`; binding resolves
    // column names to indices and type-checks literals.
    let bound_filter = super::convert::bind_attribute_filter(options, input_schema, &renames)?;

    // Regional extract (#102) + attribute filter (#315): prune input row
    // groups by footer statistics — bbox covering stats for `--bbox`,
    // per-column min/max/null-count stats for `--filter` — before any data
    // pages are read. The two prunings compose by intersection. The
    // selection is PER PART and every pass reads the same selection in the
    // same part order, so the global row indices addressing the winner
    // tables stay aligned. Groups without stats are kept; the exact
    // per-feature filters in pass 1 guarantee identical output either way.
    let row_groups_total = source.num_row_groups_total()?;
    // `--mask` (#826): its bbox prunes with its own query, ANDed with `--bbox`.
    let t_mask = Instant::now();
    let mask = options
        .mask
        .as_ref()
        .map(|m| super::mask::load_projected(m, crs, diagnostics))
        .transpose()?;
    let bbox_query = options.bbox.map(|b| BboxQuery::new(&b));
    let mask_query = super::mask::mask_query(mask.as_ref());
    let t_index = Instant::now();
    let mask = mask.map(|m| super::mask::MaskIndex::new(&m));
    if mask.is_some() {
        log::debug!(
            "[profile] mask: load {:.3}s, index {:.3}s",
            (t_index - t_mask).as_secs_f64(),
            t_index.elapsed().as_secs_f64()
        );
    }
    let selected_row_groups = select_row_groups_streaming(
        source,
        bbox_query.as_ref(),
        mask_query.as_ref(),
        bound_filter.as_ref(),
        options.shard_read(),
    )?;
    if let Some(selection) = &selected_row_groups {
        source.release_unselected(selection)?;
    }
    diagnostics.set_input_rows(source.stream_row_locator(selected_row_groups.as_ref())?);
    let row_groups_read = selected_row_groups
        .as_ref()
        .map_or(row_groups_total, RowGroupSelection::total_selected);
    // Gated on the two prunings this line NAMES, not on the selection being
    // present: a `--shard` run prunes too, and reporting its selection as an
    // "attribute filter" would send whoever read the log looking for a
    // `--filter` that was never passed. The shard has its own line below.
    if bbox_query.is_some() || mask.is_some() || bound_filter.is_some() {
        let what = super::convert::pruning_label(
            options.bbox.is_some(),
            mask.is_some(),
            bound_filter.is_some(),
        );
        log::info!("{what} filter: reading {row_groups_read}/{row_groups_total} input row groups");
    }
    if let Some(range) = &options.shard {
        log::info!(
            "[convert] shard {range}: reading {row_groups_read}/{row_groups_total} input row \
             groups (the groups whose bbox reaches this shard's tile range)"
        );
    }
    // The owner plans the initial decode size. Its reader enforces the
    // ceiling against actual values before narrowing, including skewed rows.
    let read_batch_rows = source.read_batch_rows(
        selected_row_groups.as_ref(),
        None,
        options.read_batch_size,
        tylertoo_io::byte_array_limit(),
    )?;
    // #543: preflight the pass-1 feature table's memory floor from footer row
    // counts alone — no I/O beyond the footers already read above — BEFORE
    // pass 1 (or `stage_input_pass0` below) does any real work. Skipped for a
    // `--plan` replay: that path never builds the `Vec<AssignFeature>` table
    // at all, only re-addresses the saved 1-byte/row winner table, so the
    // memory floor this checks does not apply to it. With a per-feature
    // `--bbox`/`--filter` the pruned count is only an upper bound (rows that
    // fail either never become an `AssignFeature`), so it can only warn.
    // Clustering schema checks + accumulate column resolution (Q4).
    let acc_cols = validate_cluster_schema(&descriptor, options)?;
    let (assign, pass1_memory) = if options.plan.is_none() {
        let selected_rows = source
            .selected_row_count(selected_row_groups.as_ref())?
            .max(0) as u64;
        let assign = decide_assign_path(
            source,
            &descriptor,
            options,
            &acc_cols,
            (selected_row_groups.as_ref(), selected_rows),
        )?;
        let price = match &assign {
            AssignPath::Table(_) => super::convert::Pass1Price::TABLE,
            AssignPath::Streamed {
                bytes_per_row,
                row_table_bytes,
                ..
            } => super::convert::Pass1Price::streamed(*bytes_per_row, *row_table_bytes),
        };
        let report = super::convert::preflight_pass1_memory(
            price,
            selected_rows,
            memory_limit,
            skip_memory_preflight,
            bbox_query.is_some() || mask.is_some() || bound_filter.is_some(),
            options.coalesce_lines.then(|| options.coalesce_ceiling()),
            diagnostics,
        )?;
        (assign, report)
    } else {
        (
            AssignPath::Table("a --plan run has no pass 1"),
            super::convert::Pass1MemoryReport::default(),
        )
    };
    // #267: nudge toward --bbox / download-first for a large whole-file remote
    // convert (quiet for local inputs and effective bbox extracts).
    super::convert::warn_full_file_remote(source, row_groups_read, row_groups_total, diagnostics);
    super::convert::prepare_staging(source, selected_row_groups.as_ref(), options);
    if let Some(message) = super::disk::DiskFootprint::conversion(
        source,
        selected_row_groups.as_ref(),
        options,
        overview,
    )?
    .warning(super::disk::CORE_REMEDIES)
    {
        diagnostics.warn(message);
    }

    // (Pass 0, staging, runs right after this preflight, in
    // `run_front_half`, inside its own `pass0 staging` RSS phase.)

    // (Reserved-column collisions, #288, were resolved above, before the
    // row-group selection: any input column named `level` / `point_count` /
    // `coalesced_count` (case-insensitive) is renamed instead of rejecting
    // the file, keeping the reserved output columns authoritative. The
    // rename preserves column order, so the projection indices pass 1
    // computes against `input_schema` stay valid against the raw file, and
    // pass 2 relabels non-geometry columns positionally into the renamed
    // source schema (`build_source_schema`). `options` was cloned so
    // by-name ranking/accumulate options could be rewritten to the renamed
    // columns. `geom_idx` / `geom_field` were found above, before row-group
    // selection, for the #563 preflight.)

    // Coalescing schema check (Q3).
    validate_coalesce_schema(&descriptor, options)?;

    let mut options = resolved.clone();
    options.read_batch_size = read_batch_rows;
    Ok(Preflight {
        descriptor,
        budget: MemoryBudget::from_limit(memory_limit),
        options,
        crs,
        geom_idx,
        acc_cols,
        bbox_query,
        mask,
        bound_filter,
        selected_row_groups,
        row_groups_total,
        row_groups_read,
        crs_assumed_wgs84,
        geo_version,
        pass1_memory,
        assign,
        pass0: None,
    })
}

/// How pass 1 reads its input (#717): pass 2's batch size, reader count and
/// memory profile, with the read-ahead priced at `geom_bytes / rows`, the
/// footers' geometry weight over the selected rows. Unlike pass 2's, this
/// weight is not a pass-1 measurement, so it is known before the first batch.
/// The fallback applies only when no rows are selected.
fn pass1_read_tuning(
    budget: MemoryBudget,
    options: &ConvertOptions,
    geom_bytes: u64,
    rows: u64,
) -> ReadTuning {
    ReadTuning {
        budget,
        batch_size: options.read_batch_size.max(1),
        workers: resolve_pass_read_workers(ReadPass::Scan, options.read_workers),
        avg_geom_bytes: (rows > 0).then(|| geom_bytes / rows),
        footer: None,
        profile: options.profile,
    }
}

/// The preflight-derived inputs pass 1 reads. Grouped so
/// [`resolve_plan_state`] can take them as one argument.
struct Pass1Ctx<'a> {
    descriptor: &'a ResolvedSchema,
    config: &'a ValidatedConfig<'a, ConvertOptions>,
    budget: &'a MemoryBudget,
    diagnostics: &'a crate::diagnostics::Diagnostics,
    reader: &'a dyn BatchSource,
    source: &'a ConvertSource,
    acc_cols: &'a [usize],
    selected_row_groups: Option<&'a RowGroupSelection>,
    bbox_query: Option<&'a BboxQuery>,
    mask: Option<&'a super::mask::MaskIndex>,
    bound_filter: Option<&'a super::filter::BoundFilter>,
    crs: Crs,
    /// The level assignment path the preflight chose (#928).
    assign: &'a AssignPath,
}

/// Everything the rest of the driver consumes from pass 1 and the level
/// assignment — whether they just ran, or a `--plan` artifact replaced them.
struct PlanState {
    tables: WinnerTables,
    /// Resolved ranking provenance (§3.5); the writer stamps it into the
    /// footer.
    ranking_provenance: RankingProvenance,
    /// Resolved entry-zoom ladder provenance (§3.5, #446), stamped into the
    /// footer; carried by the plan artifact so a `--plan` run records it too.
    entry_zoom: Option<EntryZoomProvenance>,
    /// Total input rows, INCLUDING skipped-geometry rows.
    num_rows: usize,
    /// Features that survived the scan.
    num_features: usize,
    /// Encoded-geometry bytes across the scan (#305): sizes the pass-2
    /// RAM-vs-spill decision.
    geom_bytes: u64,
    /// Bbox-derived tallies for the report (#188 / #429).
    tallies: BboxTallies,
    pass1_stage_secs: Pass1StageSecs,
    /// Wall time of the pass-1 SCAN alone — from the first read to the last
    /// feature folded in, stopping before the level assignment (#533). A
    /// `Duration`, not an `Instant`: the dump used to carry the start instant
    /// to the end of the run and elapse it there, so `phase_walls.pass1`
    /// silently swallowed the assignment, pass 2 and `writer.finish()`.
    /// Near-zero for a loaded `--plan`, which replaces both stages.
    pass1_wall: Duration,
    /// Wall time of the level assignment (`resolve_winner_tables`): winner
    /// resolution, the density budget, carriers and cluster tables. Zero on
    /// the `--plan` path, where the artifact stands in for it.
    assign_wall: Duration,
    /// `(points, lines, polygons)` across the scan — the per-kind tally the
    /// plan artifact carries. Counted only when a plan is written or loaded
    /// (it is one extra O(N) pass over the pass-1 features), `(0, 0, 0)`
    /// otherwise; the plan-only report (#560) is its only reader.
    kind_counts: (usize, usize, usize),
    /// A data shard's read selection when its coalesced chains widened it
    /// (#546); `None` keeps the preflight's.
    read_selection: Option<RowGroupSelection>,
}

/// The front half of a streaming convert: the preflight, and pass 1 + the
/// level assignment (or the `--plan` artifact that replaces them).
struct FrontHalf {
    /// The test-only eager input ([`super::source::with_eager_input`]).
    #[cfg(test)]
    memory: Option<MemorySource>,
    preflight: Preflight,
    plan: PlanState,
}

/// Run everything that precedes pass 2, in the order a convert runs it.
///
/// Factored out so the full convert and the plan-only run (#560) share ONE
/// code path up to the point where `--save-plan` has written its artifact.
/// That sharing is the #560 invariant's implementation: there is no separate
/// plan-writing path that could drift from the one the fleet's full coarse job
/// takes, so the artifact cannot differ.
fn run_front_half(
    source: &ConvertSource,
    options: &ConvertOptions,
    rss: &mut RssTracker,
    diagnostics: &crate::diagnostics::Diagnostics,
    overview: Option<(&Path, Pass2Strategy)>,
) -> Result<FrontHalf, ConvertError> {
    // A numeric sort key and a categorical class ranking would both drive
    // `AssignFeature::sort_key` (Q1); refused before the input is opened.
    if options.sort_key.is_some() && options.class_ranking.is_some() {
        return Err(ConvertError::RankingConflict);
    }
    let mut preflight = preflight(source, options, diagnostics, overview)?;
    // Pass 0 (#286/#287): stage the selected row groups to local disk so both
    // passes below read from the spill, not the network. Its own RSS phase
    // for a remote input (#788). A `--plan` run reads no data before pass 2,
    // so it stages after the plan loads: a shard's coalesced chains can widen
    // what it reads (#546).
    let replay = options.plan.is_some();
    if !replay {
        stage_pass0(source, &mut preflight, rss, "preflight", diagnostics);
    }
    // The PREFLIGHT-RESOLVED options from here on (auto-detected ranking,
    // profile-derived knobs): what pass 1, the assignment and the plan's
    // fingerprint all see.
    let options = &preflight.options;
    let config = options.validate()?;
    #[cfg(test)]
    let mut memory = super::source::eager_input()
        .then(|| {
            MemorySource::load(
                source,
                preflight.selected_row_groups.as_ref(),
                pass1_read_tuning(preflight.budget, options, 0, 0),
            )
        })
        .transpose()?;
    #[cfg(test)]
    let reader: &dyn BatchSource = memory.as_ref().map_or(source as &dyn BatchSource, |m| m);
    #[cfg(not(test))]
    let reader: &dyn BatchSource = source;
    let mut plan = resolve_plan_state(
        &Pass1Ctx {
            descriptor: &preflight.descriptor,
            config: &config,
            budget: &preflight.budget,
            diagnostics,
            reader,
            source,
            acc_cols: &preflight.acc_cols,
            selected_row_groups: preflight.selected_row_groups.as_ref(),
            bbox_query: preflight.bbox_query.as_ref(),
            mask: preflight.mask.as_ref(),
            bound_filter: preflight.bound_filter.as_ref(),
            crs: preflight.crs,
            assign: &preflight.assign,
        },
        rss,
    )?;
    if let Some(read) = plan.read_selection.take() {
        preflight.widen_selection(read, source, diagnostics)?;
        // The test-only eager snapshot holds the narrower selection.
        #[cfg(test)]
        if memory.is_some() {
            memory = Some(MemorySource::load(
                source,
                preflight.selected_row_groups.as_ref(),
                pass1_read_tuning(preflight.budget, &preflight.options, 0, 0),
            )?);
        }
    }
    if replay {
        stage_pass0(source, &mut preflight, rss, "plan load", diagnostics);
    }
    Ok(FrontHalf {
        preflight,
        plan,
        #[cfg(test)]
        memory,
    })
}

/// `--plan-only` (#560): run the front half, which writes the `--save-plan`
/// artifact, and stop — no pass 2, no output file, no writer.
///
/// The caller ([`super::convert::write_convert_plan_sources`]) has already
/// normalized and validated the options and checked that `save_plan` is set.
pub(crate) fn write_plan_streaming(
    source: &ConvertSource,
    config: &super::config::ValidatedConfig<'_, ConvertOptions>,
    diagnostics: &crate::diagnostics::Diagnostics,
) -> Result<PlanReport, ConvertError> {
    let options = config.options();
    preflight_profile_json_path(diagnostics);
    let start = Instant::now();
    // Boundary sampling only: a plan-only run writes no profile JSON dump,
    // so the #571 background sampler would have no reader.
    let mut rss = RssTracker::new(false, "preflight");
    let FrontHalf {
        preflight, plan, ..
    } = run_front_half(source, options, &mut rss, diagnostics, None)?;
    let options = &preflight.options;
    let path = options
        .save_plan
        .clone()
        .expect("checked by write_convert_plan_sources");

    // Exactly the partition the full convert makes at this point, so the
    // report names the same levels a full run would write and the same #211
    // auto-clamp warning fires.
    let (planned, skipped) =
        partition_emitted_levels(&plan.tables.level_specs, &plan.tables.counts);
    if planned.is_empty() {
        // Same gate, same point in the run: a plan whose every level is empty
        // describes a build that would produce no tiles at all, and a fleet
        // must not be launched against it. The artifact was written the moment
        // the assignment finished; a full run keeps it next to its failure,
        // but here the plan is the ONLY output, and a zero-level plan left
        // behind by a failing run is a trap for whoever launches the fleet
        // from the directory. Removed, best-effort — the NoData is the error
        // worth reporting either way.
        if let Err(e) = std::fs::remove_file(&path) {
            if e.kind() != std::io::ErrorKind::NotFound {
                diagnostics.warn(format!(
                    "could not remove the empty convert plan {}: {e}",
                    path.display()
                ));
            }
        }
        return Err(ConvertError::NoData);
    }
    warn_plan_skipped_levels(
        &skipped,
        plan.num_features,
        (planned[0].gsd, planned[0].zoom),
        diagnostics,
    );
    rss.log_phase("plan-only (assignment complete)");
    log::info!(
        "[rss] plan-only peak: {}",
        rss.boundary_peak_mib
            .map_or_else(|| "unknown".to_string(), |v| format!("{v:.0} MiB"))
    );

    // Propagated rather than defaulted: the plan was written moments ago, so
    // failing to stat it means something is wrong with the one output this
    // run produces.
    let plan_bytes = std::fs::metadata(&path)?.len();
    let (points, lines, polygons) = plan.kind_counts;
    Ok(PlanReport {
        plan_bytes,
        path,
        input_rows: plan.num_rows,
        input_features: plan.num_features,
        points,
        lines,
        polygons,
        levels: planned
            .iter()
            .map(|l| PlanLevelReport {
                planned_level: l.orig as usize,
                gsd: l.gsd,
                zoom: l.zoom,
                feature_count: l.hint,
            })
            .collect(),
        skipped_empty_levels: skipped,
        ranking: plan.ranking_provenance,
        entry_zoom: options.entry_zoom.as_ref().map(|s| format!("{s:?}")),
        row_groups_total: preflight.row_groups_total,
        row_groups_read: preflight.row_groups_read,
        pass1_secs: plan.pass1_wall.as_secs_f64(),
        assign_secs: plan.assign_wall.as_secs_f64(),
        duration_secs: start.elapsed().as_secs_f64(),
        remote_fetch: super::convert::log_remote_fetch(source),
    })
}

/// Run pass 1 + the level assignment, or load the artifact that stands in for
/// both (`--plan`), saving one on the way out when `--save-plan` asks.
fn resolve_plan_state(
    inputs: &Pass1Ctx<'_>,
    rss: &mut RssTracker,
) -> Result<PlanState, ConvertError> {
    let options = inputs.config.options();
    let diagnostics = inputs.diagnostics;
    // Captured before either branch: the load path compares the saved
    // fingerprint against it, the save path stores it.
    let flag = if options.plan.is_some() {
        "plan"
    } else {
        "save-plan"
    };
    let fingerprint = (options.save_plan.is_some() || options.plan.is_some())
        .then(|| Fingerprint::capture(inputs.source, inputs.selected_row_groups, options, flag))
        .transpose()?;
    match &options.plan {
        Some(path) => {
            // #571: a `--plan` run has no pass 1 and no assignment; the
            // sampler credits this stretch to the load instead.
            rss.enter_phase("plan load");
            load_plan_state(
                path,
                fingerprint.expect("captured for --plan"),
                options,
                inputs.source,
                inputs.selected_row_groups,
                diagnostics,
            )
        }
        None => run_pass1_and_assign(inputs, fingerprint, rss),
    }
}

/// The ordinary path: stream the input, assign levels, and (when asked)
/// persist the result before pass 2 starts.
fn run_pass1_and_assign(
    inputs: &Pass1Ctx<'_>,
    fingerprint: Option<Fingerprint>,
    rss: &mut RssTracker,
) -> Result<PlanState, ConvertError> {
    let options = inputs.config.options();
    let diagnostics = inputs.diagnostics;
    rss.enter_phase("pass1 scan"); // #571: the preflight ends here
    let t_pass1 = Instant::now();
    let Pass1Output {
        mut features,
        bbox_tally,
        areas,
        junctions,
        provenance: ranking_provenance,
        entry_zoom,
        acc_values,
        categories,
        coalesce: coalesce_scratch,
        line_tally,
        num_rows,
        skipped_rows,
        geom_bytes,
        pass1_stage_secs,
        stream,
    } = run_pass1_with_chunk_rows(inputs, adaptive_pass1_chunk_rows(options.read_batch_size))?;
    diagnostics.once(crate::diagnostics::Diagnostic::UnusableGeometry {
        count: skipped_rows,
        total: num_rows,
    });
    // #928: the streamed path's grids fold here, before the counts below.
    // Sampled first: the fold frees the maps, so later samples miss them.
    if stream.is_some() {
        rss.log_phase("pass1 scan (streamed maps live)");
    }
    let t_fold = Instant::now();
    let stream = stream.map(|s| s.finish(num_rows));
    let fold_wall = t_fold.elapsed();
    let num_features = stream.as_ref().map_or(features.len(), |s| s.features);
    // Per-kind counts ride along in the plan artifact (a sharded build reads
    // them to size its work); one extra O(N) pass, taken only when saving.
    let kind_counts = options.save_plan.is_some().then(|| {
        stream
            .as_ref()
            .map_or_else(|| count_kinds(&features), |s| s.kind_counts)
    });

    // The bbox-derived tallies were folded DURING the scan (#543: the pass-1
    // table keeps center + squared diagonal, not the bbox): #188 antimeridian
    // suspects, and the #429 losses (outside the CRS range, or outside the
    // Web Mercator tiling domain). Resolving them here warns once per kind and
    // refuses to "succeed" into an empty archive when ~everything is lost.
    // #553: exemplars name the file row, not the position in the pruned
    // stream; a multi-part input also names the part.
    let locator = inputs
        .source
        .stream_row_locator(inputs.selected_row_groups)?;
    let multi_part = inputs.source.parts().len() > 1;
    let tallies = bbox_tally.finish(num_features, inputs.crs, &|i| match locator.locate(i) {
        Some((part, row)) => (multi_part.then_some(part), row),
        None => (None, i),
    })?;
    tallies.record(num_features, inputs.crs, diagnostics);
    super::convert::warn_if_unsorted(inputs.source, tallies.row_order, diagnostics);

    // Stage markers (#242): everything between pass 1 and the writer used to
    // run in total info-level silence — on planet-scale inputs that was tens
    // of minutes with no output.
    log::info!("[convert] scan complete: {num_features} feature(s) from {num_rows} row(s)");
    // The pass-1 wall STOPS here, at the end of the scan (#533) — everything
    // after this point belongs to the `assign` phase or to pass 2.
    let pass1_wall = t_pass1.elapsed();
    log::debug!(
        "[profile] pass1 stream+scan: {:.2}s",
        pass1_wall.as_secs_f64()
    );
    rss.log_phase("pass1 scan");
    // Everything from here to the next boundary belongs to the level
    // assignment (#571): this is what lets the background sampler catch a
    // peak that would otherwise straddle the "pass1 scan" / "assignment"
    // boundary uncredited to either.
    rss.enter_phase("assignment+budget (winner tables)");

    let t_assign = Instant::now();
    let tables = match stream {
        Some(assigned) => {
            resolve_streamed_winner_tables(inputs, assigned, coalesce_scratch, line_tally, rss)?
        }
        None => resolve_winner_tables(
            inputs,
            AssignmentInputs {
                features: &mut features,
                acc_values,
                categories,
                areas,
                coalesce_scratch,
                line_tally,
                num_rows,
            },
            rss,
        )?,
    };
    let mut tables = tables;
    tables.junctions = (!junctions.keys().is_empty()).then_some(junctions);
    // Stops before `--save-plan` serialization, which is I/O for an opt-in
    // artifact rather than part of the assignment itself.
    let assign_wall = t_assign.elapsed() + fold_wall;

    // Persisted here, the first moment the assignment is complete and before
    // pass 2 touches anything: what survives resolve_winner_tables IS the
    // whole dataset-global result (the O(N) feature scratch it folded
    // over is already freed).
    if let Some(path) = &options.save_plan {
        let (n_points, n_lines, n_polygons) = kind_counts.expect("counted when saving a plan");
        let totals = PlanTotals {
            n_rows: num_rows,
            n_features: num_features,
            n_lines,
            n_points,
            n_polygons,
            geom_bytes,
            diagnostics: diagnostics.snapshot_for_plan(),
            source_losses: diagnostics.source_losses_for_plan()?,
        };
        let plan = ConvertPlan::from_winner_tables(
            &tables,
            fingerprint.expect("captured for --save-plan"),
            &ranking_provenance,
            options.entry_zoom.as_ref(),
            entry_zoom.as_ref(),
            totals,
        )?;
        rss.log_phase("save-plan (tables + plan clone)");
        plan.save(path)?;
        let bytes = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
        log::info!(
            "[convert] saved the convert plan to {} ({bytes} bytes: {num_rows} row(s), \
             {} level(s)) — re-run with --plan to skip pass 1 and the assignment",
            path.display(),
            tables.level_specs.len(),
        );
    }

    Ok(PlanState {
        tables,
        ranking_provenance,
        entry_zoom,
        num_rows,
        num_features,
        geom_bytes,
        tallies,
        pass1_stage_secs,
        pass1_wall,
        assign_wall,
        kind_counts: kind_counts.unwrap_or_default(),
        read_selection: None,
    })
}

/// `(points, lines, polygons)` over the pass-1 features.
fn count_kinds(features: &FeatureTable) -> (usize, usize, usize) {
    let mut counts = (0usize, 0usize, 0usize);
    for pos in 0..features.len() {
        match features.kind(pos) {
            FeatureKind::Point => counts.0 += 1,
            FeatureKind::Line => counts.1 += 1,
            FeatureKind::Polygon => counts.2 += 1,
        }
    }
    counts
}

/// The `--plan` path: pass 1 and the assignment are replaced wholesale by the
/// saved artifact, after its fingerprint is verified against this run.
fn load_plan_state(
    path: &Path,
    current: Fingerprint,
    options: &ConvertOptions,
    source: &ConvertSource,
    selected_row_groups: Option<&RowGroupSelection>,
    diagnostics: &crate::diagnostics::Diagnostics,
) -> Result<PlanState, ConvertError> {
    let t_pass1 = Instant::now();
    let mut plan = ConvertPlan::load_with_spill_dir(path, options.spill_dir.as_deref())?;
    // #498: a data shard narrows the plan's row-group selection and nothing
    // else, so that one fingerprint term is compared as a subset relation
    // instead of an equality. Every other term — the tylertoo version, every
    // thinning option, each part's path, size, mtime, row count and row-group
    // count — stays an exact match.
    let selection_rule = if options.shard.is_some() {
        SelectionRule::SubsetAllowed
    } else {
        SelectionRule::Identical
    };
    plan.fingerprint.verify_with(&current, selection_rule)?;
    // #511/#512: the winner table is addressed by row position, so the plan's
    // row domain must equal what THIS run will actually stream. The per-part
    // footer row counts are already compared field by field above; this
    // catches the dataset-level case the fingerprint cannot see on its own (a
    // plan whose tables disagree with the inputs it names).
    //
    // It used to be gated on `Fingerprint::unpruned_total_rows()`, which
    // returns `None` as soon as ANY part is row-group pruned — so under
    // `--bbox` / `--filter` the one structural check standing between a
    // forged (but checksum-valid) plan and an out-of-bounds index in pass 2
    // simply did not run. The gate is gone: sum `num_rows()` over the row
    // groups this run SELECTED, which is exactly pass 1's row domain, pruned
    // or not, and costs nothing (the footers are already parsed).
    //
    // A shard reads FEWER rows than the plan on purpose, so the comparison
    // moves: the plan's domain is first checked against the row groups the
    // PLAN was saved over (inside `rebase_plan_for_shard`), the row-indexed
    // sections are then re-addressed onto this shard's narrower stream, and
    // the equality below is what proves the re-addressing landed — the
    // compacted table must be exactly as long as what the shard will read.
    let mut read_selection = None;
    if let Some(read) = options.shard_read() {
        let range = read.range;
        let reps = shard_chain_reps(&mut plan, &read)?;
        read_selection = super::plan_state::rebase_plan_for_shard(
            &mut plan,
            source,
            selected_row_groups,
            &reps,
            path,
        )?;
        if let Some(read) = &read_selection {
            log::info!(
                "[convert] shard {range}: also reading the row groups of the coalesced chains \
                 that reach it, {} in all",
                read.total_selected()
            );
        }
    }
    let selected_row_groups = read_selection.as_ref().or(selected_row_groups);
    // Captured after the shard re-addressing, so the report and the pass-2
    // memory estimate describe what THIS run will read.
    let totals = plan.totals.clone();
    for event in &totals.diagnostics {
        diagnostics.once(event.clone());
    }
    let will_stream = source.selected_row_count(selected_row_groups)?;
    if will_stream != plan.min_levels.len() as i64 {
        return Err(super::convert::InvalidOption::plan(format!(
            "--plan: {} does not match this run's input: the plan holds {} winner-table \
             row(s) but the row group(s) this run will read hold {will_stream} row(s). \
             Re-run without --plan (add --save-plan to write a fresh one).",
            path.display(),
            plan.min_levels.len(),
        )));
    }
    for loss in totals.source_losses.iter() {
        let loss = loss?;
        diagnostics.source_loss(loss.id, loss.zoom, loss.cause)?;
    }
    // #512: bound the cluster aggregate arity by this run's accumulate specs,
    // rather than trusting the stride the plan's JSON block declares.
    if let Some(tables) = &plan.cluster_tables {
        let want = options.accumulate.len();
        if let Some(got) = tables
            .iter()
            .flat_map(|t| t.values())
            .map(|e| e.aggregates.len())
            .find(|&n| n != want)
        {
            return Err(super::convert::InvalidOption::plan(format!(
                "--plan: {} has cluster entries carrying {got} aggregate(s) but this run \
                 declares {want} --accumulate spec(s)",
                path.display(),
            )));
        }
    }
    if plan.counts.len() != plan.level_specs.len() || plan.finest >= plan.level_specs.len() {
        return Err(super::convert::InvalidOption::plan(format!(
            "--plan: {} has an inconsistent level plan ({} spec(s), {} count(s), finest {})",
            path.display(),
            plan.level_specs.len(),
            plan.counts.len(),
            plan.finest,
        )));
    }
    log::info!(
        "[convert] loaded the convert plan from {} — pass 1 and the level assignment are \
         skipped ({} feature(s) from {} row(s), {} level(s), ranking {:?}, {:.0}% points)",
        path.display(),
        totals.n_features,
        totals.n_rows,
        plan.level_specs.len(),
        plan.rank_plan.mode,
        totals.point_ratio() * 100.0,
    );
    let ranking_provenance = plan.rank_provenance.clone();
    let entry_zoom = plan.entry_zoom.clone();
    let tables = plan.into_winner_tables()?;
    Ok(PlanState {
        tables,
        read_selection,
        ranking_provenance,
        entry_zoom,
        num_rows: totals.n_rows,
        num_features: totals.n_features,
        geom_bytes: totals.geom_bytes,
        tallies: BboxTallies {
            antimeridian_suspect: diagnostics
                .count(&crate::diagnostics::Diagnostic::AntimeridianSuspect { count: 0 }),
            out_of_range: diagnostics.count(&crate::diagnostics::Diagnostic::OutOfRange {
                context: None,
                count: 0,
                exemplars: Vec::new(),
            }),
            unprojectable: diagnostics.count(&crate::diagnostics::Diagnostic::Unprojectable {
                context: None,
                count: 0,
            }),
            // Only feeds the all-lost diagnosis, which already fired (or did
            // not) on the run that produced the plan.
            max_abs_out_of_range: 0.0,
            // #553: the plan artifact carries only the totals (`PlanTotals`),
            // not per-feature exemplars — a replayed run reports the counts
            // honestly but without the "e.g. lon ... (row ...)" detail the
            // original scan had.
            out_of_range_exemplars: Vec::new(),
            wrapped: diagnostics.count(&crate::diagnostics::Diagnostic::Wrapped {
                exemplars: Vec::new(),
                context: None,
                count: 0,
            }),
            // Same as the out-of-range exemplars: the count only (#644).
            wrapped_exemplars: Vec::new(),
            // The plan's saved diagnostics replay the #768 warning.
            row_order: None,
        },
        pass1_stage_secs: Pass1StageSecs::default(),
        // The load stands in for the scan; the assignment did not run at all.
        pass1_wall: t_pass1.elapsed(),
        assign_wall: Duration::ZERO,
        kind_counts: (totals.n_points, totals.n_lines, totals.n_polygons),
    })
}

/// Log the continuous sampler's true peak against the boundary-sampled one
/// (#571), but only when the gap is worth a line — i.e. when boundary
/// sampling actually missed something. Pulled out of
/// [`run_stages`] purely to stay under clippy's
/// function-length ceiling; it has no effect on the profile JSON (that
/// happens later, in [`emit_profile_json`]).
fn log_rss_true_peak_if_notable(boundary_peak_mib: Option<f64>, report: &Option<RssSamplerReport>) {
    let Some(report) = report else {
        return;
    };
    if boundary_peak_mib.is_none_or(|boundary| report.true_peak_mib > boundary + 1.0) {
        log::info!(
            "[rss] convert true peak (continuous sampling): {:.0} MiB (boundary-sampled peak \
             was {})",
            report.true_peak_mib,
            boundary_peak_mib.map_or_else(|| "unknown".to_string(), |v| format!("{v:.0} MiB"))
        );
    }
}

/// The end of convert's RSS tracking (#295/#571): log `[rss] convert peak`,
/// stop the background sampler (a no-op if profiling was off), log the
/// true-peak comparison when it's notable, and return both for the profile
/// JSON. Pulled out of [`run_stages`] for clippy's
/// function-length ceiling; called once, right after the last `log_phase`.
fn finish_convert_rss(mut rss: RssTracker) -> (Option<f64>, Option<RssSamplerReport>) {
    // The kernel's mark sees between the boundaries too, once
    // `RssTracker::new` restarted it for this run.
    let hwm_mib = rss
        .hwm_reset
        .then(|| {
            super::procmem::read_proc_status()?
                .hwm_kib
                .map(|k| k as f64 / 1024.0)
        })
        .flatten();
    let peak_rss_mib = [rss.boundary_peak_mib, hwm_mib]
        .into_iter()
        .flatten()
        .reduce(f64::max);
    log::info!(
        "[rss] convert peak: {}",
        peak_rss_mib.map_or_else(|| "unknown".to_string(), |v| format!("{v:.0} MiB"))
    );
    let rss_sampler_report = rss.finish_sampler();
    log_rss_true_peak_if_notable(peak_rss_mib, &rss_sampler_report);
    // Never below what the sampler saw either.
    let peak_rss_mib = peak_rss_mib
        .into_iter()
        .chain(rss_sampler_report.as_ref().map(|r| r.true_peak_mib))
        .reduce(f64::max);
    (peak_rss_mib, rss_sampler_report)
}

#[expect(
    clippy::too_many_lines,
    reason = "#779: shared orchestration keeps stage lifetimes and cleanup order explicit"
)]
pub(crate) fn run_stages(
    source: &ConvertSource,
    output_path: &Path,
    config: &super::config::ValidatedConfig<'_, ConvertOptions>,
    strategy: Pass2Strategy,
    diagnostics: &crate::diagnostics::Diagnostics,
    archive: Option<&Path>,
) -> Result<ConvertReport, ConvertError> {
    if let Pass2Strategy::RowsOnce { layout, extent } = strategy {
        return run_rows_once(
            source,
            (output_path, archive),
            config,
            (layout, extent),
            diagnostics,
        );
    }
    let options = config.options();
    preflight_profile_json_path(diagnostics);
    let start = Instant::now();
    // #295/#571 peak-RSS tracking: boundary samples + a continuous
    // background sampler when profiling is on (see `RssTracker`/`RssSampler`).
    // The sampler starts in "preflight"; `run_pass1_and_assign` (or the
    // `--plan` load in `resolve_plan_state`) enters the next phase.
    let mut rss = RssTracker::new(profile_json_target().is_some(), "preflight");

    // --- Preflight, then pass 1 + assignment (or the saved plan that ---------
    // --- replaces them). Shared verbatim with `--plan-only` (#560). ----------
    let FrontHalf {
        preflight,
        plan,
        #[cfg(test)]
        memory,
    } = run_front_half(
        source,
        options,
        &mut rss,
        diagnostics,
        Some((output_path, Pass2Strategy::Pipelined)),
    )?;
    #[cfg(test)]
    let reader: &dyn BatchSource = memory.as_ref().map_or(source as &dyn BatchSource, |m| m);
    #[cfg(not(test))]
    let reader: &dyn BatchSource = source;
    let Preflight {
        descriptor,
        budget,
        options: resolved_options,
        crs,
        geom_idx,
        acc_cols,
        // Pass-1 inputs only: pass 2 reads the assignment's `min_levels`,
        // where a row the bbox or the filter dropped is already UNASSIGNED.
        bbox_query: _,
        mask: _,
        bound_filter: _,
        selected_row_groups,
        row_groups_total,
        row_groups_read,
        crs_assumed_wgs84,
        geo_version,
        pass1_memory: preflight_report,
        pass0,
        assign: _,
    } = preflight;
    let options = &resolved_options;
    let PlanState {
        tables:
            WinnerTables {
                level_specs,
                mut cluster_tables,
                cluster_categories,
                kinds,
                coalesce_build,
                min_levels,
                counts,
                mut carriers,
                finest,
                junctions,
            },
        ranking_provenance,
        entry_zoom,
        num_rows,
        num_features,
        geom_bytes,
        tallies,
        pass1_stage_secs,
        pass1_wall,
        assign_wall,
        kind_counts: _,
        read_selection: _,
    } = plan;
    rss.enter_phase("pre-pass2 (winner tables freed)"); // #571
                                                        // #716/#545: footer bytes per input row over every column pass 2 reads;
                                                        // they price the writer's encodes, the read-ahead and the window.
    let mut budget = budget;
    // #802: the pins stay resident through pass 2, from pass 1 or a plan.
    let pin_bytes = junctions.as_ref().map_or(0, JunctionNodes::resident_bytes);
    budget.reserve_up_to(MemoryPhase::Compute, pin_bytes);
    let footer = footer_price(
        source,
        selected_row_groups.as_ref(),
        0..descriptor.schema().fields().len(),
    )?;
    // Every output row also carries the generated category counts (#827).
    let footer = footer
        .map(|f| f.with_generated_int64_columns(cluster_categories.as_ref().map_or(0, Vec::len)));
    let row_bytes = footer.map(|f| f.row_bytes);

    // Planned levels with no winners are omitted (§7.3, #211 auto-clamp);
    // record them for the report + warning.
    let (planned, mut skipped) = partition_emitted_levels(&level_specs, &counts);
    if planned.is_empty() {
        return Err(ConvertError::NoData);
    }
    warn_plan_skipped_levels(
        &skipped,
        num_features,
        (planned[0].gsd, planned[0].zoom),
        diagnostics,
    );

    // #541: the coarse job of a sharded build materializes only the levels it
    // exports. Everything above — pass 1, the assignment, and the plan
    // `--save-plan` has already written — stayed full-range, so a shard
    // consuming that plan cannot tell the difference. `planned` is kept whole
    // for the cascade chains below (a coarse level's geometry is folded
    // through every finer level's GSD, materialized or not); `emitted` is what
    // gets built and written.
    let (kept, truncated_at) = apply_level_ceiling(
        &planned,
        options.zoom_ceiling,
        &mut skipped,
        &mut cluster_tables,
        &mut carriers,
    )?;
    let emitted = &planned[..kept];

    let base = options.thinning_level(&level_specs);
    // Only the levels that get written need a chain table (#541); built
    // before the writer because the footer records whether any chain merged.
    let (coalesce_tables, coalesce_merged) = pass2_coalesce(
        coalesce_build,
        CoalescePlan {
            planned: &planned,
            kept,
            finest: base,
            options,
        },
    )?;

    let avg_geom_bytes = (num_rows > 0).then(|| geom_bytes / num_rows as u64);
    let output_row_bytes = budget.output_row_bytes(options.mode, avg_geom_bytes, row_bytes);
    let spill_reservation = reserve_spill_cache(
        &mut budget,
        options,
        SpillPlan {
            emitted,
            finest,
            input_rows: num_rows,
            row_bytes,
            avg_geom_bytes,
            output_row_bytes,
        },
    );
    let LevelWriter {
        mut writer,
        source_schema,
        cluster_schema,
        out_schema,
        non_geom_cols,
        effective_max_row_group_size,
        encode,
        drain_slot_bytes,
    } = create_level_writer(
        output_path,
        &descriptor,
        emitted,
        options,
        (&mut budget, row_bytes),
        FooterFacts {
            ranking_provenance,
            coalesce_merged,
            zoom_ceiling: truncated_at,
            entry_zoom,
            cluster_categories: options
                .cluster_categories
                .clone()
                .zip(cluster_categories)
                .map(|(column, values)| ClusterCategories { column, values }),
        },
        diagnostics,
    )?;
    // #305: the footers' geometry weight and row price size the RAM-vs-spill
    // estimate. Decided after the writer's encode grant, as always.
    let backing = pipeline::resolve_backing(
        budget,
        options.profile,
        options.mode,
        buffered_rows(emitted, finest, options),
        shared_sink_rows(options, buffered_levels(emitted, finest, options), num_rows),
        (num_rows > 0).then(|| geom_bytes / num_rows as u64),
        row_bytes,
    );
    // shortcut: a mid-pass Auto Ram->Spill downgrade is not priced here; the
    // downgrade re-measures at run time. Price it if a full disk is ever reported.
    let spilling_levels = if matches!(backing, pipeline::SinkBacking::Spill) {
        buffered_levels(emitted, finest, options).len()
    } else {
        0
    };
    let level_rows: Vec<_> = emitted.iter().map(|e| e.hint).collect();
    let mut disk_recheck = super::disk::DiskRecheck {
        source,
        selection: selected_row_groups.as_ref(),
        options,
        overview: output_path,
        archive,
        level_rows: &level_rows,
        spilling_levels,
        price: output_row_bytes,
        prices: Vec::new(),
        warned: false,
    };
    let mut disk_check = |price: &[Option<u64>]| {
        if let Some(message) = disk_recheck.check(price)? {
            diagnostics.disk_shortage(message);
        }
        Ok(())
    };
    disk_check(&[])?;

    // --- Pass 2: single-read pipelined engine + canonical streamed last. -----
    // Pass-1 O(N) scratch has been freed by here; this marks the memory floor
    // the pass-2 output sink builds on (its ceiling is the #294 auto choice).
    rss.log_phase_then_enter("pre-pass2 (winner tables freed)", "pass2 (output sink)");
    let t_pass2 = Instant::now();

    let duplicating = matches!(options.mode, Mode::Duplicating);
    // Built over the WHOLE planned ladder: a coarse level's cascade chain is
    // the GSD sequence from the finest planned level down to it, and dropping
    // the unmaterialized steps would change the geometry it folds to.
    let cascade_chains = build_cascade_chains(&planned, (base, finest), duplicating, options);
    let cascade_chains = &cascade_chains[..kept];
    let ctxs = build_level_ctxs(
        emitted,
        options,
        &LevelCtxInputs {
            diagnostics,
            source_schema: &source_schema,
            cluster_schema: &cluster_schema,
            out_schema: &out_schema,
            non_geom_cols: &non_geom_cols,
            geom_idx,
            min_levels: &min_levels,
            acc_cols: &acc_cols,
            kinds: kinds.as_deref(),
            cluster_tables: cluster_tables.as_ref(),
            coalesce_tables: &coalesce_tables,
            cascade_chains,
            carriers: &carriers,
            crs,
            finest,
            duplicating,
            pins: junctions.as_ref(),
        },
    );

    let hints: Vec<usize> = emitted.iter().map(|e| e.hint).collect();

    // `(outcome, rows, vertices)` per emitted level, in level order. The
    // outcome distinguishes a written level from one the writer skipped because
    // every candidate collapsed during simplification (#211).
    // Resolve the in-flight depth once (auto-sizes from available cores when
    // the caller left it at IN_FLIGHT_BATCHES_AUTO) and surface it (#264).
    let in_flight_batches =
        resolve_and_log_in_flight_batches("pass 2", options.in_flight_batches, |n| {
            MemoryBudget::pass2_in_flight(options.profile, n)
        });

    let (level_stats, pass2_engine_timers, sink_measurement, pass2_ledger) = run_pass2_levels(
        budget,
        &mut writer,
        &ctxs,
        &hints,
        Pass2Inputs {
            source: reader,
            options,
            selected_row_groups: selected_row_groups.as_ref(),
            in_flight_batches,
            out_schema: &out_schema,
            num_rows,
            geom_bytes,
            footer,
            encode,
            drain_slot_bytes,
            backing,
        },
        strategy,
        &mut disk_check,
    )?;

    // Pass 2 moved every chain's geometry out as it emitted the rep (#851);
    // what is left is the reps' counts and the maps' slots.
    debug_assert!(
        coalesce_tables
            .iter()
            .flatten()
            .flat_map(|t| t.values())
            .all(|(g, _)| g.lock().is_ok_and(|g| g.is_none())),
        "pass 2 left a chain rep unemitted"
    );
    drop(ctxs);
    // Per table: flattening the maps into one Vec would add a copy of every
    // entry at the end of the run.
    release_in_parallel(coalesce_tables);

    let (mut level_reports, level_spill_bytes) = build_level_reports(
        (emitted, options.shard.map(|r| r.pivot_zoom())),
        level_stats,
        &mut skipped,
        diagnostics,
    );
    skipped.sort_by_key(|s| s.planned_level);
    if level_reports.is_empty() {
        // Every emitted level collapsed at write time: no valid overview file
        // can be produced (`levels` MUST be non-empty, §3.3). Under a
        // truncating ceiling that says nothing about the finer levels, so it
        // is the coarse job's legal empty outcome, not a NoData.
        return Err(truncated_at.map_or(ConvertError::NoData, |ceiling| {
            ConvertError::NothingAtOrBelowCeiling { ceiling }
        }));
    }

    // Pass 2's wall STOPS here (#533): the writer finish that follows is its
    // own phase, and what comes after it (`fill_level_bytes`, the report
    // sums) belongs to neither.
    let pass2_wall = t_pass2.elapsed();
    log::debug!("[profile] pass2 total: {:.2}s", pass2_wall.as_secs_f64());
    rss.log_phase_then_enter("pass2 (output sink)", "writer.finish");

    let t_finish = Instant::now();
    let meta = writer.finish()?;
    let writer_finish_wall = t_finish.elapsed();
    log::debug!(
        "[profile] writer.finish: {:.2}s",
        writer_finish_wall.as_secs_f64()
    );
    rss.log_phase("writer.finish");
    let (peak_rss_mib, rss_sampler_report) = finish_convert_rss(rss);
    fill_level_bytes(output_path, &meta, &mut level_reports)?;

    let total_rows: usize = level_reports.iter().map(|l| l.feature_count).sum();
    let total_vertices: usize = level_reports.iter().map(|l| l.vertex_count).sum();
    let total_compressed_bytes: i64 = level_reports.iter().map(|l| l.compressed_bytes).sum();

    // Measurement base for the perf series (pass-1 parallelization, pass-2
    // throughput, checkpoint work): a machine-readable dump of everything the
    // `[profile]`/`[rss]` logs above report by hand, gated behind an env var.
    // Zero effect on output bytes.
    emit_profile_json(
        ProfileJsonContext {
            options,
            pass1_wall,
            pass1_rows: num_rows,
            pass1_stage_secs,
            assign_wall,
            pass2_wall,
            pass2_rows: total_rows,
            pass2_engine_timers: &pass2_engine_timers,
            writer_finish_wall,
            start,
            level_reports: &level_reports,
            level_spill_bytes: &level_spill_bytes,
            peak_rss_mib,
            rss_sampler_report,
            in_flight_batches,
            sink_measurement,
            spill_reservation,
            pass2_ledger,
            pass1_memory: preflight_report,
            pass0,
        },
        diagnostics,
    );

    build_report(ConvertReportInputs {
        options,
        source,
        level_reports,
        skipped,
        num_features,
        num_rows,
        total_rows,
        total_vertices,
        total_compressed_bytes,
        row_groups_total,
        row_groups_read,
        tallies,
        start,
        effective_max_row_group_size,
        crs_assumed_wgs84,
        geo_version,
    })
    .with_diagnostics(diagnostics)
}

/// Bytes of geometry, text and binary values that end a row group, in a file
/// of a size Parquet can hold at that.
const ROW_GROUP_BYTES: u64 = 32 << 20;

/// [`run_stages`] for a feature-once file (#840): the same front half, then
/// one read that writes each row once.
#[expect(
    clippy::too_many_lines,
    reason = "#779: shared orchestration keeps stage lifetimes and cleanup order explicit"
)]
fn run_rows_once(
    source: &ConvertSource,
    (output_path, archive): (&Path, Option<&Path>),
    config: &super::config::ValidatedConfig<'_, ConvertOptions>,
    (layout, extent): (Layout, u32),
    diagnostics: &crate::diagnostics::Diagnostics,
) -> Result<ConvertReport, ConvertError> {
    preflight_profile_json_path(diagnostics);
    let start = Instant::now();
    let mut rss = RssTracker::new(profile_json_target().is_some(), "preflight");
    let FrontHalf {
        preflight,
        plan,
        #[cfg(test)]
        memory,
    } = run_front_half(
        source,
        config.options(),
        &mut rss,
        diagnostics,
        Some((output_path, Pass2Strategy::RowsOnce { layout, extent })),
    )?;
    #[cfg(test)]
    let reader: &dyn BatchSource = memory.as_ref().map_or(source as &dyn BatchSource, |m| m);
    #[cfg(not(test))]
    let reader: &dyn BatchSource = source;
    let options = &preflight.options;
    let mut budget = preflight.budget;
    let WinnerTables {
        level_specs,
        mut cluster_tables,
        cluster_categories,
        kinds,
        coalesce_build,
        min_levels,
        counts,
        mut carriers,
        finest,
        junctions,
    } = plan.tables;
    rss.enter_phase("pre-pass2 (winner tables freed)");
    // #802: the pins stay resident through pass 2, from pass 1 or a plan.
    budget.reserve_up_to(
        MemoryPhase::Compute,
        junctions.as_ref().map_or(0, JunctionNodes::resident_bytes),
    );
    let footer = footer_price(
        source,
        preflight.selected_row_groups.as_ref(),
        0..preflight.descriptor.schema().fields().len(),
    )?;

    // Planned levels with no winners are omitted (§7.3, #211 auto-clamp).
    let (planned, mut skipped) = partition_emitted_levels(&level_specs, &counts);
    let Some(coarsest) = planned.first() else {
        return Err(ConvertError::NoData);
    };
    warn_plan_skipped_levels(
        &skipped,
        plan.num_features,
        (coarsest.gsd, coarsest.zoom),
        diagnostics,
    );
    let (kept, truncated_at) = apply_level_ceiling(
        &planned,
        options.zoom_ceiling,
        &mut skipped,
        &mut cluster_tables,
        &mut carriers,
    )?;
    let base = options.thinning_level(&level_specs);
    let (chains, coalesce_merged) = pass2_coalesce(
        coalesce_build,
        CoalescePlan {
            planned: &planned,
            kept,
            finest: base,
            options,
        },
    )?;
    // Over the WHOLE planned ladder: a level folds through every finer one's
    // GSD, written or not (#541).
    let cascades = build_cascade_chains(&planned, (base, finest), true, options);
    // A shard's tables hold only the levels it owns: a coarser one would draw
    // the rows of its own window alone.
    let pivot = options.shard.map(|r| r.pivot_zoom());
    let first = planned[..kept]
        .partition_point(|e| e.zoom.zip(pivot).is_some_and(|(zoom, pivot)| zoom < pivot));
    let emitted = &planned[first..kept];
    if emitted.is_empty() {
        return Err(ConvertError::NoData);
    }
    let chains = &chains[first..];
    let indices: Vec<u8> = emitted.iter().map(|e| e.orig).collect();

    let categories = options
        .cluster_categories
        .clone()
        .zip(cluster_categories)
        .map(|(column, values)| ClusterCategories { column, values });
    let schema = Arc::new(super::convert::source_geometry_schema(
        preflight.descriptor.schema(),
        preflight.geom_idx,
        preflight.crs,
    )?);
    let avg_geom_bytes = (plan.num_rows > 0).then(|| plan.geom_bytes / plan.num_rows as u64);
    let pass = RowPass {
        diagnostics,
        geom_idx: preflight.geom_idx,
        crs: preflight.crs,
        // From the last level PLANNED, so that every shard has one grid.
        grid: crate::world::Grid::for_tiles(planned_zoom(level_specs[finest]), extent),
        simplify: &options.simplify,
        pins: junctions.as_ref(),
        rows: RowLevels {
            min_levels: &min_levels,
            kinds: kinds.as_deref(),
            carriers: &carriers,
            chains,
            emitted: &indices,
        },
        levels: row_levels(emitted, &cascades[first..], cluster_tables.as_ref(), finest),
        clustering: options.cluster.then(|| ClusterColumns {
            schema: super::convert::append_point_count_field(&schema, categories.as_ref()),
            accumulated: &preflight.acc_cols,
            category: cluster_category_column(&schema, options),
        }),
        coalesced: options.coalesce_lines,
        schema,
    };

    // Every attribute has a column a level (#827), where a tile's row takes
    // one level's.
    let attributes = pass.attribute_fields().len();
    let priced = |columns: usize| {
        let row = footer.map(|f| f.with_generated_int64_columns(columns).row_bytes);
        budget.output_row_bytes(options.mode, avg_geom_bytes, row)
    };
    let price = priced(attributes * emitted.len());
    let drawn_price = priced(attributes);
    let level_rows: Vec<usize> = emitted.iter().map(|e| e.hint).collect();
    // Under a ceiling most features draw at no level the file has.
    let rows = plan.num_features.min(level_rows.iter().sum());
    let disk = super::disk::DiskFootprint::rows_once(
        source,
        preflight.selected_row_groups.as_ref(),
        options,
        (output_path, archive),
        (rows, price),
        (&level_rows, drawn_price),
    )?;
    if let Some(message) = disk.warning(super::disk::CORE_REMEDIES) {
        diagnostics.disk_shortage(message);
    }
    let (mut writer, row_group_rows) = create_levels_writer(
        (output_path, layout),
        &pass,
        emitted,
        &preflight,
        (rows, price),
        &mut budget,
        FooterFacts {
            ranking_provenance: plan.ranking_provenance,
            coalesce_merged,
            zoom_ceiling: truncated_at,
            entry_zoom: plan.entry_zoom,
            cluster_categories: categories,
        },
    )?;

    rss.log_phase_then_enter("pre-pass2 (winner tables freed)", "pass2 (output sink)");
    let t_pass2 = Instant::now();
    let in_flight_batches =
        resolve_and_log_in_flight_batches("pass 2", options.in_flight_batches, |n| {
            MemoryBudget::pass2_in_flight(options.profile, n)
        });
    let read_tuning = ReadTuning {
        budget,
        // #938: as the per-level engines price it.
        batch_size: options.read_batch_size.min(plan.num_rows).max(1),
        workers: resolve_pass_read_workers(ReadPass::Build, options.read_workers),
        avg_geom_bytes,
        footer,
        profile: options.profile,
    };
    // A batch's rows keep the input's columns and add their packed
    // geometries, which together are less than the input's row, and every
    // level's attributes.
    let fanout = footer.map_or(1.0, |f| price as f64 / f.row_bytes.max(1) as f64);
    let grants = grant_pass2_read(&mut budget, read_tuning, in_flight_batches, fanout, 1);
    let timers = Pass2Timers::default();
    let vertices = pass.run(
        &mut writer,
        StreamRead {
            source: reader,
            read_tuning,
            in_flight: in_flight_batches,
            window: grants.window.units,
            row_groups: preflight.selected_row_groups.as_ref(),
        },
        &timers,
    )?;
    let pass2_ledger = budget;
    grants.release(&mut budget);
    let pass2_wall = t_pass2.elapsed();
    rss.log_phase_then_enter("pass2 (output sink)", "writer.finish");

    let t_finish = Instant::now();
    let written = match writer.finish() {
        // Under a zoom ceiling this says nothing about the finer levels: the
        // coarse job's legal empty outcome (#541).
        Err(super::writer::WriterError::AllLevelsEmpty { .. }) => {
            return Err(truncated_at.map_or(ConvertError::NoData, |ceiling| {
                ConvertError::NothingAtOrBelowCeiling { ceiling }
            }));
        }
        written => written?,
    };
    let writer_finish_wall = t_finish.elapsed();
    rss.log_phase("writer.finish");
    let (peak_rss_mib, rss_sampler_report) = finish_convert_rss(rss);

    let metadata = tylertoo_io::read_parquet_metadata(&File::open(output_path)?)?;
    let level_reports = report_levels_once(
        (emitted, pivot),
        &written.drawn,
        &vertices,
        &written.meta.stored_bytes(&metadata),
        &mut skipped,
        diagnostics,
    );
    skipped.sort_by_key(|s| s.planned_level);
    let total_rows = level_reports.iter().map(|l| l.feature_count).sum();

    emit_profile_json(
        ProfileJsonContext {
            options,
            pass1_wall: plan.pass1_wall,
            pass1_rows: plan.num_rows,
            pass1_stage_secs: plan.pass1_stage_secs,
            assign_wall: plan.assign_wall,
            pass2_wall,
            pass2_rows: total_rows,
            pass2_engine_timers: &timers,
            writer_finish_wall,
            start,
            level_reports: &level_reports,
            level_spill_bytes: &vec![0; level_reports.len()],
            peak_rss_mib,
            rss_sampler_report,
            in_flight_batches,
            sink_measurement: pipeline::SinkMeasurement::default(),
            spill_reservation: SpillReservation::default(),
            pass2_ledger,
            pass1_memory: preflight.pass1_memory,
            pass0: preflight.pass0,
        },
        diagnostics,
    );
    build_report(ConvertReportInputs {
        options,
        source,
        total_rows,
        total_vertices: level_reports.iter().map(|l| l.vertex_count).sum(),
        total_compressed_bytes: metadata
            .row_groups()
            .iter()
            .map(|g| g.compressed_size())
            .sum(),
        level_reports,
        skipped,
        num_features: plan.num_features,
        num_rows: plan.num_rows,
        row_groups_total: preflight.row_groups_total,
        row_groups_read: preflight.row_groups_read,
        tallies: plan.tallies,
        start,
        effective_max_row_group_size: (row_group_rows != options.max_row_group_size)
            .then_some(row_group_rows),
        crs_assumed_wgs84: preflight.crs_assumed_wgs84,
        geo_version: preflight.geo_version,
    })
    .with_diagnostics(diagnostics)
}

/// The zoom of a planned level, or the nearest one for a level given by its
/// ground distance alone, as export places it.
fn planned_zoom((gsd, zoom): (f64, Option<u8>)) -> u8 {
    zoom.unwrap_or_else(|| {
        let zoom = super::level::zoom_for_gsd(gsd).round();
        zoom.clamp(0.0, f64::from(crate::tile::MAX_ZOOM)) as u8
    })
}

/// How each of `emitted` draws, `cascades` being parallel to it.
fn row_levels<'a>(
    emitted: &[EmitLevel],
    cascades: &'a [Vec<CascadeStep>],
    cluster_tables: Option<&'a ClusterTables>,
    finest: usize,
) -> Vec<RowLevel<'a>> {
    emitted
        .iter()
        .zip(cascades)
        .map(|(e, chain)| {
            let level = e.orig as usize;
            RowLevel {
                gsd_m: e.gsd,
                zoom: e.zoom,
                verbatim: level == finest,
                chain,
                clusters: cluster_tables
                    .filter(|_| level != finest)
                    .map(|t| &t[level]),
            }
        })
        .collect()
}

/// The row groups [`GroupCap::rows`] may end, and [`GroupCap::bytes`] as many
/// more: heavy rows can fill groups by bytes while light ones fill theirs by
/// count.
const ROWS_CEILING: usize = super::writer::SAFE_ROW_GROUP_CEILING / 2;

/// Where the row groups of a file of about `total` bytes end. The size grows
/// where Parquet's row-group limit needs it (#507): the group that ends when
/// [`GroupCap::bytes`] wait is the largest of `bands`.
fn group_cap(rows: usize, total: u64, bands: usize) -> GroupCap {
    let mut bytes = ROW_GROUP_BYTES;
    while total / (bytes / bands.max(1) as u64) > ROWS_CEILING as u64 {
        bytes = bytes.saturating_mul(2);
    }
    GroupCap { rows, bytes }
}

/// Open the feature-once file and grant its writer its memory. Returns the
/// rows a row group holds too, which #507 may have raised.
fn create_levels_writer(
    (path, layout): (&Path, Layout),
    pass: &RowPass<'_>,
    emitted: &[EmitLevel],
    preflight: &Preflight,
    (features, price): (usize, u64),
    budget: &mut MemoryBudget,
    facts: FooterFacts,
) -> Result<(LevelsWriter, usize), ConvertError> {
    let options = &preflight.options;
    let mut writer_opts = build_writer_options_with_ceiling(
        vec![LevelSpec::new(emitted[emitted.len() - 1].gsd, None)],
        &emitted.iter().map(|e| e.gsd).collect::<Vec<_>>(),
        // Each feature is one row; the row groups that fill early are few.
        &[features],
        WriterProvenance {
            ranking_provenance: facts.ranking_provenance,
            renames: &source_renames(&preflight.descriptor),
        },
        options,
        ROWS_CEILING,
        pass.diagnostics,
    )?;
    record_coalesce_merged(writer_opts.generalization.as_mut(), facts.coalesce_merged);
    if let Some(g) = writer_opts.generalization.as_mut() {
        g.zoom_ceiling = facts.zoom_ceiling;
        g.entry_zoom = facts.entry_zoom;
        if let Some(c) = g.clustering.as_mut() {
            c.categories = facts.cluster_categories;
        }
    }
    // The groups that fill side by side.
    let bands = match layout {
        Layout::Product => emitted.len(),
        Layout::Working => 1,
    };
    let row_group = group_cap(
        writer_opts.max_row_group_size,
        (features as u64).saturating_mul(price),
        bands,
    );
    // The coarsest level's groups are the largest under `zoom-scaled`.
    let largest = match layout {
        Layout::Product => super::writer::effective_rg_cap(
            row_group.rows,
            writer_opts.row_group_size_policy,
            emitted[0].zoom,
            emitted[emitted.len() - 1].zoom,
        ),
        Layout::Working => row_group.rows,
    };
    let group_bytes = (largest as u64).saturating_mul(price).min(row_group.bytes);
    // Rows wait for their entry level's row group to fill.
    let waiting = group_bytes.saturating_mul(bands as u64);
    budget.reserve_up_to(MemoryPhase::Write, waiting.min(row_group.bytes));
    let encodes = budget.encode_concurrency(
        options.profile,
        rayon::current_num_threads(),
        Price::new(
            group_bytes.saturating_mul(ENCODE_COPIES).max(1),
            PriceBasis::Footer,
        ),
    );
    let writer = LevelsWriter::create(
        path,
        &pass.schema,
        LevelsWriterOptions {
            layout,
            grid: pass.grid,
            levels: emitted
                .iter()
                .map(|e| FileLevel {
                    index: e.orig,
                    gsd: e.gsd,
                    zoom: e.zoom,
                    features: 0,
                })
                .collect(),
            attributes: pass.attribute_fields(),
            generalization: writer_opts.generalization,
            codec: writer_opts.codec,
            zstd_level: writer_opts.zstd_level,
            full_column_stats: writer_opts.full_column_stats,
            primary_column: preflight.descriptor.geometry_name().map(str::to_owned),
            unknown_crs: super::convert::unknown_crs_columns(
                preflight.descriptor.schema(),
                preflight.geom_idx,
            ),
            source_is_subset: writer_opts.source_is_subset,
            encode_concurrency: encodes.units,
            row_group_size_policy: writer_opts.row_group_size_policy,
            row_group,
        },
    )?;
    Ok((writer, row_group.rows))
}

/// Report what each of `emitted` drew; a level that drew nothing goes to
/// `skipped`.
fn report_levels_once(
    (emitted, pivot): (&[EmitLevel], Option<u8>),
    drawn: &[u64],
    vertices: &[usize],
    level_bytes: &[(i64, i64)],
    skipped: &mut Vec<SkippedLevelReport>,
    diagnostics: &crate::diagnostics::Diagnostics,
) -> Vec<LevelReport> {
    let mut level_reports: Vec<LevelReport> = Vec::with_capacity(emitted.len());
    for (j, e) in emitted.iter().enumerate() {
        let rows = drawn[j] as usize;
        let before = level_reports.len();
        record_level_outcome(
            if rows > 0 {
                LevelWriteOutcome::Written
            } else {
                LevelWriteOutcome::SkippedEmpty
            },
            (
                SkippedLevelReport {
                    planned_level: e.orig as usize,
                    gsd: e.gsd,
                    zoom: e.zoom,
                },
                pivot,
            ),
            (e.hint, rows, vertices[j]),
            &mut level_reports,
            skipped,
            diagnostics,
        );
        if let Some(report) = level_reports.get_mut(before) {
            (report.uncompressed_bytes, report.compressed_bytes) = level_bytes[j];
        }
    }
    level_reports
}

/// [`run_stages`]'s locals the final [`ConvertReport`]
/// assembly needs, grouped for the same reason as [`ProfileJsonContext`]:
/// keeps the caller under clippy's function-length ceiling.
struct ConvertReportInputs<'a> {
    options: &'a ConvertOptions,
    source: &'a ConvertSource,
    level_reports: Vec<LevelReport>,
    skipped: Vec<SkippedLevelReport>,
    num_features: usize,
    num_rows: usize,
    total_rows: usize,
    total_vertices: usize,
    total_compressed_bytes: i64,
    row_groups_total: usize,
    row_groups_read: usize,
    tallies: BboxTallies,
    start: Instant,
    effective_max_row_group_size: Option<usize>,
    /// The input declared no CRS and WGS84 was assumed (#451).
    crs_assumed_wgs84: bool,
    geo_version: crate::resolved_schema::GeoVersion,
}

fn build_report(inputs: ConvertReportInputs<'_>) -> ConvertReport {
    ConvertReport {
        diagnostics: Vec::new(),
        source_losses: Default::default(),
        source_row_ranges: Vec::new(),
        mode: inputs.options.mode,
        levels: inputs.level_reports,
        skipped_empty_levels: inputs.skipped,
        input_features: inputs.num_features,
        input_rows: inputs.num_rows,
        total_rows: inputs.total_rows,
        total_vertices: inputs.total_vertices,
        total_compressed_bytes: inputs.total_compressed_bytes,
        row_groups_total: inputs.row_groups_total,
        row_groups_read: inputs.row_groups_read,
        antimeridian_suspect_features: inputs.tallies.antimeridian_suspect,
        out_of_range_features: inputs.tallies.out_of_range,
        unprojectable_features: inputs.tallies.unprojectable,
        out_of_range_exemplars: inputs.tallies.out_of_range_exemplars,
        wrapped_features: inputs.tallies.wrapped,
        crs_assumed_wgs84: inputs.crs_assumed_wgs84,
        geo_version: inputs.geo_version,
        duration_secs: inputs.start.elapsed().as_secs_f64(),
        remote_fetch: super::convert::log_remote_fetch(inputs.source),
        effective_max_row_group_size: inputs.effective_max_row_group_size,
    }
}

/// [`run_stages`]'s locals the `TYLERTOO_PROFILE_JSON` dump
/// needs, grouped into a struct so [`emit_profile_json`] can be a single call
/// there (clippy's function-length ceiling leaves no room for inlining this
/// many field computations).
struct ProfileJsonContext<'a> {
    options: &'a ConvertOptions,
    /// Each phase's own wall window, captured AT the phase boundary (#533).
    /// These used to be the phases' start `Instant`s, elapsed here — which
    /// made every one of them run to the end of the conversion.
    pass1_wall: Duration,
    pass1_rows: usize,
    pass1_stage_secs: Pass1StageSecs,
    assign_wall: Duration,
    pass2_wall: Duration,
    pass2_rows: usize,
    pass2_engine_timers: &'a Pass2Timers,
    writer_finish_wall: Duration,
    /// The one genuine end-of-run instant: `total` is elapsed here.
    start: Instant,
    level_reports: &'a [LevelReport],
    level_spill_bytes: &'a [u64],
    peak_rss_mib: Option<f64>,
    /// The #571 continuous sampler's findings, `None` only when profiling
    /// was off (in which case this whole dump is never written anyway).
    rss_sampler_report: Option<RssSamplerReport>,
    in_flight_batches: usize,
    /// #626: what a buffered pass-2 row really cost, measured over every
    /// buffered output batch of the pass.
    sink_measurement: pipeline::SinkMeasurement,
    /// #716: the spill page-cache reservation (`pass2.spill_reservation`).
    spill_reservation: SpillReservation,
    /// The budget while pass 2's first read held its grants (`pass2.budget`).
    pass2_ledger: MemoryBudget,
    /// #543 + #626 item 4: the pass-1 memory preflight's verdict.
    pass1_memory: super::convert::Pass1MemoryReport,
    /// #788: what pass 0 staged; `None` for local input.
    pass0: Option<Pass0Record>,
}

/// Turn a [`ProfileJsonContext`] into [`ProfileJsonInputs`] and hand it to
/// [`write_profile_json`]. Every phase wall arrives already captured at its
/// own boundary (#533); only `total` is elapsed here, and it is the only
/// window that legitimately ends now.
fn emit_profile_json(ctx: ProfileJsonContext<'_>, diagnostics: &crate::diagnostics::Diagnostics) {
    write_profile_json(
        ProfileJsonInputs {
            options: ctx.options,
            pass1_wall_secs: ctx.pass1_wall.as_secs_f64(),
            pass1_rows: ctx.pass1_rows,
            pass1_stage_secs: ctx.pass1_stage_secs,
            assign_wall_secs: ctx.assign_wall.as_secs_f64(),
            pass2_wall_secs: ctx.pass2_wall.as_secs_f64(),
            pass2_rows: ctx.pass2_rows,
            pass2_stage_secs: ctx.pass2_engine_timers.stage_secs(),
            pass2_cascade_step_counts: ctx.pass2_engine_timers.cascade_step_counts(),
            pass2_windows: ctx.pass2_engine_timers.window_stats(),
            writer_finish_secs: ctx.writer_finish_wall.as_secs_f64(),
            total_secs: ctx.start.elapsed().as_secs_f64(),
            levels: ctx
                .level_reports
                .iter()
                .zip(ctx.level_spill_bytes.iter())
                .map(|(l, &spill_bytes)| (l.feature_count, spill_bytes))
                .collect(),
            peak_rss_mib: ctx.peak_rss_mib,
            rss_sampler_report: ctx.rss_sampler_report.map(|mut r| {
                // #810: the phases whose CPU the stage timers explain.
                r.credit_stage_secs("pass1 scan", ctx.pass1_stage_secs.core_secs());
                r.credit_stage_secs(
                    "pass2 (output sink)",
                    ctx.pass2_engine_timers.stage_secs().core_secs(),
                );
                r
            }),
            in_flight_batches: ctx.in_flight_batches,
            sink_measurement: ctx.sink_measurement,
            spill_reservation: ctx.spill_reservation,
            pass2_ledger: ctx.pass2_ledger,
            pass1_memory: ctx.pass1_memory,
            pass0: ctx.pass0,
        },
        diagnostics,
    );
}

/// Inputs to [`write_profile_json`], grouped into a struct since the
/// diagnostics dump otherwise needs an unreasonable number of loose scalars.
struct ProfileJsonInputs<'a> {
    options: &'a ConvertOptions,
    /// Wall seconds of the pass-1 SCAN alone (#533) — the level assignment
    /// that follows it has its own entry.
    pass1_wall_secs: f64,
    /// Total INPUT rows pass 1 streamed (matches [`Pass1Output::num_rows`]).
    pass1_rows: usize,
    /// `pass1.stage_secs` in the dump: CORE-SECONDS summed across the reader
    /// thread and the rayon scan chunks (#460), NOT a wall-clock breakdown of
    /// `phase_walls.pass1` — the stages overlap, so the sum is normally
    /// larger. Same convention as `pass2_stage_secs`.
    pass1_stage_secs: Pass1StageSecs,
    /// Wall seconds of the level assignment (`resolve_winner_tables`): winner
    /// resolution, the density budget, carriers and cluster tables. On a
    /// planet-scale run this is one of the largest phases, and before #533 it
    /// had no entry at all — it was hidden inside `pass1`.
    assign_wall_secs: f64,
    pass2_wall_secs: f64,
    /// Total OUTPUT rows written across every level (throughput is measured
    /// in output rows, matching the `[profile] pass2 engine` log).
    pass2_rows: usize,
    pass2_stage_secs: Pass2StageSecs,
    /// `(shared, total)` cascade-fold `Keep` steps (#499,
    /// `pass2.identical_steps` in the dump). Only the pipelined engine's
    /// cascade fold ([`process_batch_cascade`]) records these, so `(0, 0)`
    /// means the fold never ran: a Serial-engine run, or a single-level
    /// ladder (where `run_pass2_buffered` is skipped entirely).
    pass2_cascade_step_counts: (u64, u64),
    /// How the pass-2 consumers batched their input into concurrent windows
    /// (#494, `pass2.windows` in the dump).
    pass2_windows: WindowStats,
    writer_finish_secs: f64,
    total_secs: f64,
    /// Per WRITTEN level, in writer order (matches `ConvertReport.levels`):
    /// `(rows, spill_bytes_written)`. `spill_bytes_written` is 0 for a level
    /// buffered in RAM or streamed directly (the finest level).
    levels: Vec<(usize, u64)>,
    peak_rss_mib: Option<f64>,
    /// #571: the continuous sampler's true peak + per-phase maxima, feeding
    /// the dump's `rss_sampler` object. `None` only when profiling was off
    /// (moot: this whole dump is a no-op then).
    rss_sampler_report: Option<RssSamplerReport>,
    in_flight_batches: usize,
    /// #626: the measured per-buffered-row sink cost and the `auto` verdict
    /// that came out of it (`pass2.sink` in the dump).
    sink_measurement: pipeline::SinkMeasurement,
    /// #716: the spill page-cache reservation (`pass2.spill_reservation`).
    spill_reservation: SpillReservation,
    /// The budget while pass 2's first read held its grants (`pass2.budget`).
    pass2_ledger: MemoryBudget,
    /// #543 + #626 item 4: the pass-1 memory preflight's verdict
    /// (`pass1_memory_preflight` in the dump).
    pass1_memory: super::convert::Pass1MemoryReport,
    /// #788: what pass 0 staged (`pass0` in the dump; `null` for local
    /// input).
    pass0: Option<Pass0Record>,
}

/// Validate `TYLERTOO_PROFILE_JSON` at option-validation time (#517 S2), if
/// set — called once from `overview::convert::validate_options`, alongside
/// the `--plan` / `--save-plan` preflights (#513), so every path preflight in
/// the convert front end runs in one place and in the same shape.
///
/// [`write_profile_json`] only runs once, at the very end of the run — an
/// unwritable path (typo, missing directory, read-only mount, permissions)
/// was previously reported by a single `log::warn` there, easy to miss in a
/// multi-hour batch/benchmark run that otherwise exits 0 with its profiling
/// data silently gone. This probes the same path in the same mode (append)
/// immediately, so an operator sees the problem before spending the run, not
/// after. Deliberately does not fail the conversion — a diagnostics-only knob
/// must never gate production output — but the warning is made hard to miss.
///
/// Probe-and-remove, matching `preflight_save_plan_writable`: an existing
/// target is opened for append exactly as the dump will open it, and a
/// MISSING one is probed through a uniquely named *sibling* that is removed
/// again. An earlier version opened the target itself with `create(true)`,
/// which left a stray zero-byte dump file behind whenever the run then failed
/// (or the pipeline never reached the dump at all) — a preflight must observe
/// the filesystem, not change it.
pub(super) fn preflight_profile_json_path(diagnostics: &crate::diagnostics::Diagnostics) {
    let Some(path) = profile_json_target() else {
        return;
    };
    // Fix the run id now, near process start, rather than at the first dump.
    profile_run_id();
    let path = Path::new(&path);
    let probed = if path.exists() {
        // Same mode `write_profile_json` uses, minus `create`: nothing on
        // disk changes, and a directory (or a read-only file) still fails here.
        std::fs::OpenOptions::new()
            .append(true)
            .open(path)
            .map(|_| ())
    } else {
        // `Path::parent` yields `Some("")` for a bare file name: that is `.`.
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        crate::atomic_output::probe_directory(parent)
    };
    if let Err(e) = probed {
        // The sink deduplicates warnings within this operation. A later run
        // gets a fresh sink and reports its own profile failure.
        diagnostics.warn(format!(
            "[profile] ################################################\n\
             [profile] TYLERTOO_PROFILE_JSON={path:?} is NOT WRITABLE: {e}\n\
             [profile] Profiling data for THIS RUN will be LOST — the \
             conversion will still proceed and complete normally.\n\
             [profile] ################################################"
        ));
    }
}

/// Append one JSON object (one line) with this conversion's stage timing and
/// throughput to the file named by `TYLERTOO_PROFILE_JSON`, if set — the
/// measurement base for the perf series gated on these numbers (pass-1
/// parallelization, pass-2 throughput, checkpoint work). An env var, not a
/// CLI flag, so a diagnostics-only knob costs no CLI-doc churn.
///
/// Units: `phase_walls.*` are WALL seconds; both passes' `stage_secs.*` are
/// CORE-seconds summed across threads (#460 made pass 1 match pass 2 here),
/// so a pass's stage sum normally exceeds its `phase_walls` entry.
///
/// Best-effort and silent-safe: profiling instrumentation must never fail a
/// conversion, so an unset/blank env var is a no-op and an open/write error is
/// only logged. Reads exactly one already-computed number per field (no
/// re-derivation), so this has zero effect on conversion output bytes.
fn write_profile_json(
    inputs: ProfileJsonInputs<'_>,
    diagnostics: &crate::diagnostics::Diagnostics,
) {
    let Some(path) = profile_json_target() else {
        return;
    };
    let rate = |rows: usize, secs: f64| if secs > 0.0 { rows as f64 / secs } else { 0.0 };
    let timestamp = profile_timestamp();
    let levels_json: Vec<serde_json::Value> = inputs
        .levels
        .iter()
        .map(|&(rows, spill_bytes)| serde_json::json!({"rows": rows, "spill_bytes": spill_bytes}))
        .collect();
    let (cascade_steps_shared, cascade_steps_total) = inputs.pass2_cascade_step_counts;
    let cascade_share_ratio = if cascade_steps_total > 0 {
        cascade_steps_shared as f64 / cascade_steps_total as f64
    } else {
        0.0
    };
    let value = serde_json::json!({
        "timestamp": timestamp,
        // #535 review: pairs this line with the export line of the same
        // process (`tiles`), and tells the two shapes apart without sniffing
        // for `pass1`/`export` keys.
        "run_id": profile_run_id(),
        "phase": "convert",
        // Disjoint wall-clock windows of one conversion, in run order, so
        // `pass1 + assign + pass2 + writer_finish <= total` always holds
        // (#533 — before that fix each window ran to the end of the run and
        // the four over-counted `total` by ~2x). The remainder of `total` is
        // the preflight, the writer setup and the closing report sums.
        "phase_walls": {
            "pass1": inputs.pass1_wall_secs,
            "assign": inputs.assign_wall_secs,
            "pass2": inputs.pass2_wall_secs,
            "writer_finish": inputs.writer_finish_secs,
            "total": inputs.total_secs,
        },
        "pass1": {
            "rows": inputs.pass1_rows,
            "rows_per_sec": rate(inputs.pass1_rows, inputs.pass1_wall_secs),
            "stage_secs": {
                "read": inputs.pass1_stage_secs.read,
                "decode": inputs.pass1_stage_secs.decode,
                "scan": inputs.pass1_stage_secs.scan,
                "keys": inputs.pass1_stage_secs.keys,
                "assemble": inputs.pass1_stage_secs.assemble,
            },
        },
        "pass2": {
            "rows": inputs.pass2_rows,
            "rows_per_sec": rate(inputs.pass2_rows, inputs.pass2_wall_secs),
            "stage_secs": {
                "read": inputs.pass2_stage_secs.read,
                "decode": inputs.pass2_stage_secs.decode,
                "simplify": inputs.pass2_stage_secs.simplify,
                "build": inputs.pass2_stage_secs.build,
                "drain": inputs.pass2_stage_secs.drain,
                "spill_write": inputs.pass2_stage_secs.spill_write,
            },
            // #810: the streamed finest level's writer, busy (not waiting on
            // the producer). It runs serially, beside the stages above.
            "writer_busy_secs": inputs.pass2_stage_secs.writer_busy,
            // Cascade-fold Arc-sharing (#499, compute side): how many of the
            // fold's `Keep` steps reused the previous step's geometry
            // (`Arc::clone`) instead of retaining a fresh allocation, because
            // simplification removed nothing. `(0, 0)` whenever the fold never
            // ran: a Serial-engine run (the reference engine doesn't share —
            // see `process_level_batch`), or a single-level ladder.
            "identical_steps": {
                "shared": cascade_steps_shared,
                "total": cascade_steps_total,
                "ratio": cascade_share_ratio,
            },
            // #626: what a buffered row actually cost, measured over every
            // buffered output batch, against the budget `auto` sized itself
            // with — and whether that measurement forced a mid-pass
            // Ram→Spill downgrade. `bytes_per_row` is null when nothing was
            // buffered (the Serial path, or a single-level ladder).
            "sink": sink_json(inputs.sink_measurement),
            // #716: the spill's page cache, reserved from the budget before
            // any pass-2 grant when a cgroup charges it and the spill fits
            // the allowance; `reason` says why it was or was not.
            // The memory ledger while pass 2's first read held its grants:
            // every phase's reservation and grant, and the totals.
            "budget": inputs.pass2_ledger.ledger_json(),
            "spill_reservation": {
                "estimate_bytes": inputs.spill_reservation.estimate_bytes,
                "reserved_bytes": inputs.spill_reservation.reserved_bytes,
                "reason": inputs.spill_reservation.reason,
            },
            // #494: how many input batches the consumers processed at once.
            // `batches` sums both pass-2 reads (the buffered levels and the
            // streamed finest level); `max_window` stuck at 1 means the
            // reader, not the compute, set the pace. Zero on a Serial run.
            "windows": {
                "batches": inputs.pass2_windows.items,
                "windows": inputs.pass2_windows.windows,
                "max_window": inputs.pass2_windows.max_window,
                "mean_window": if inputs.pass2_windows.windows > 0 {
                    inputs.pass2_windows.items as f64 / inputs.pass2_windows.windows as f64
                } else {
                    0.0
                },
            },
        },
        // #543 + #626: the pre-scan pass-1 memory verdict. A run that was
        // warned here and then OOM-killed leaves the warning in the record.
        "pass1_memory_preflight": pass1_memory_json(inputs.pass1_memory),
        "pass0": pass0_json(inputs.pass0.as_ref()),
        "levels": levels_json,
        "peak_rss_mib": inputs.peak_rss_mib,
        "rss_sampler": rss_sampler_json(&inputs.rss_sampler_report),
        "threads": rayon::current_num_threads(),
        "in_flight": inputs.in_flight_batches,
        "memory_profile": inputs.options.profile,
    });
    append_profile_line(&path, &value, diagnostics);
}

/// Build the `pass2.sink` object (#626): the measured retained cost of a
/// buffered output row, what it projects for the whole buffered set, the RAM
/// budget it was judged against, and whether `auto` downgraded the sinks to
/// spill mid-pass. `budget_bytes` is 0 for `bounded`/`speed`, which never
/// probe it — the backing is an instruction there, not an estimate.
fn sink_json(m: pipeline::SinkMeasurement) -> serde_json::Value {
    serde_json::json!({
        "spill_codec": pipeline::spill_codec_name(m.codec),
        "bytes_per_row": m.bytes_per_row,
        "sampled_rows": m.sampled_rows,
        "projected_bytes": m.projected_bytes,
        "budget_bytes": m.budget_bytes,
        "downgraded_to_spill": m.downgraded,
    })
}

/// Build the `pass1_memory_preflight` object (#543 / #626 item 4).
fn pass1_memory_json(r: super::convert::Pass1MemoryReport) -> serde_json::Value {
    serde_json::json!({
        "verdict": r.outcome.as_str(),
        "rows": r.rows,
        "estimated_bytes": r.estimated_bytes,
        "bytes_per_row": r.bytes_per_row,
        "limit_bytes": r.limit_bytes,
        "limit_source": r.limit_source,
    })
}

/// Build the `rss_sampler` object shared by both `TYLERTOO_PROFILE_JSON`
/// dumps (#571): the continuous background sampler's TRUE peak RSS and its
/// per-phase maxima (a JSON object, so key-sorted: `serde_json` is built
/// without `preserve_order`), plus the #627 figures: the sampled anonymous
/// peaks, each phase boundary's anon/file/shmem split, and its cgroup v2
/// accounting (objects that are empty where the source is unreadable)
/// — see `context/PROFILING.md` for the
/// exact contrast with the boundary-sampled `peak_rss_mib` next to it. `null`
/// only when the sampler never ran (profiling off), which in practice never
/// happens here since the whole dump is a no-op then.
fn rss_sampler_json(report: &Option<RssSamplerReport>) -> serde_json::Value {
    match report {
        Some(r) => {
            let phase_peaks_mib: serde_json::Map<String, serde_json::Value> = r
                .phase_peaks_mib
                .iter()
                .map(|(phase, mib)| (phase.clone(), serde_json::json!(mib)))
                .collect();
            let phase_anon_peaks_mib: serde_json::Map<String, serde_json::Value> = r
                .phase_anon_peaks_mib
                .iter()
                .map(|(phase, mib)| (phase.clone(), serde_json::json!(mib)))
                .collect();
            let phase_rss_breakdown: serde_json::Map<String, serde_json::Value> = r
                .phase_rss_breakdown
                .iter()
                .map(|(phase, m)| (phase.clone(), proc_status_json(m)))
                .collect();
            let phase_cgroup: serde_json::Map<String, serde_json::Value> = r
                .phase_cgroup
                .iter()
                .map(|(phase, m)| (phase.clone(), cgroup_json(m)))
                .collect();
            serde_json::json!({
                "interval_ms": r.interval_ms,
                "true_peak_mib": r.true_peak_mib,
                "phase_peaks_mib": phase_peaks_mib,
                "true_anon_peak_mib": r.true_anon_peak_mib,
                "phase_anon_peaks_mib": phase_anon_peaks_mib,
                "phase_rss_breakdown": phase_rss_breakdown,
                "phase_cgroup": phase_cgroup,
                "phase_order": r.phase_usage.iter().map(|(p, _)| p).collect::<Vec<_>>(),
                "phases": phase_usage_json(&r.phase_usage),
                "timeline": r.timeline.iter().map(timeline_row).collect::<Vec<_>>(),
            })
        }
        None => serde_json::Value::Null,
    }
}

/// #810: `rss_sampler.phases`, one saturation record per phase. A JSON
/// object is key-sorted, so `rss_sampler.phase_order` carries run order.
fn phase_usage_json(usage: &[(String, PhaseUsage)]) -> serde_json::Value {
    let threads = rayon::current_num_threads() as f64;
    usage
        .iter()
        .map(|(phase, u)| {
            let cores = u.effective_cores();
            let v = serde_json::json!({
                "wall_secs": u.wall_secs,
                "cpu_user_secs": u.cpu.map(|c| c.0),
                "cpu_sys_secs": u.cpu.map(|c| c.1),
                "effective_cores": cores,
                "utilization": cores.map(|c| c / threads),
                "stage_secs": u.stage_secs,
                "unattributed_core_secs": u.cpu_secs().map(|c| c - u.stage_secs),
                "read_bytes": u.io.map(|io| io.read_bytes),
                "write_bytes": u.io.map(|io| io.write_bytes),
            });
            (phase.clone(), v)
        })
        .collect::<serde_json::Map<_, _>>()
        .into()
}

/// #810: one `rss_sampler.timeline` row,
/// `[t_secs, cpu_secs, rss_bytes, read_bytes, write_bytes, rchar]`.
fn timeline_row(s: &TimelineSample) -> serde_json::Value {
    serde_json::json!([
        s.t_secs,
        s.cpu_secs,
        s.rss_bytes,
        s.io.map(|io| io.read_bytes),
        s.io.map(|io| io.write_bytes),
        s.io.map(|io| io.rchar),
        s.busy,
    ])
}

fn profile_timestamp() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

/// The `TYLERTOO_PROFILE_JSON` target, or `None` when the var is unset or
/// blank (profiling off). Shared by both profile writers so they agree on
/// what "off" means, and by `export.rs` (#571) to decide whether to start its
/// own [`RssSampler`].
pub(super) fn profile_json_target() -> Option<String> {
    std::env::var("TYLERTOO_PROFILE_JSON")
        .ok()
        .filter(|p| !p.trim().is_empty())
}

/// Append `value` as one JSONL line to `path` — the single write path both
/// profile writers ([`write_profile_json`], [`write_export_profile_json`])
/// share. Best-effort: an open/write error is only logged.
///
/// The line (with its trailing newline) is serialized up front and written
/// with ONE `write_all` on an `O_APPEND` file (#535 review). The previous
/// `writeln!(f, "{value}")` on an unbuffered `File` went through `Display`,
/// which issues many small `write` syscalls per line — so two processes
/// appending to the same file (concurrent sweep jobs, or shards) could
/// interleave fragments of each other's lines. A single append-mode write of
/// a line this size lands contiguously on local filesystems.
fn append_profile_line(
    path: &str,
    value: &serde_json::Value,
    diagnostics: &crate::diagnostics::Diagnostics,
) {
    use std::io::Write;
    let mut line = value.to_string();
    line.push('\n');
    match std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        Ok(mut f) => {
            if let Err(e) = f.write_all(line.as_bytes()) {
                diagnostics.warn(format!(
                    "[profile] TYLERTOO_PROFILE_JSON write to {path:?} failed: {e}"
                ));
            }
        }
        Err(e) => {
            diagnostics.warn(format!(
                "[profile] TYLERTOO_PROFILE_JSON open {path:?} failed: {e}"
            ));
        }
    }
}

/// This process's profile run id (#535 review): `"<pid>-<unix nanos>"`,
/// fixed on first use (in practice at the first preflight, i.e. near process
/// start). Written into every `TYLERTOO_PROFILE_JSON` line, so a `tiles`
/// run's convert and export lines share it, and lines from concurrent runs
/// appending to the same file can be told apart even when their timestamps
/// interleave.
#[expect(
    clippy::disallowed_types,
    reason = "#535: process correlation ID joins convert and export profile records"
)]
pub(super) fn profile_run_id() -> &'static str {
    static RUN_ID: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    RUN_ID.get_or_init(|| {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        format!("{}-{nanos}", std::process::id())
    })
}

/// Add a pre-measured duration to a nanosecond accumulator — the shared
/// mutator behind every profiling timer set in this module ([`Pass1Timers`],
/// [`Pass2Timers`], [`ExportTimers`]).
#[expect(
    clippy::disallowed_types,
    reason = "#779: per-run profiling counters shared by scoped worker threads"
)]
pub(super) fn add_nanos(cell: &atomic::AtomicU64, dur: Duration) {
    cell.fetch_add(dur.as_nanos() as u64, Ordering::Relaxed);
}

/// Read a nanosecond accumulator as seconds (see [`add_nanos`]).
#[expect(
    clippy::disallowed_types,
    reason = "#779: per-run profiling counters shared by scoped worker threads"
)]
fn nanos_secs(cell: &atomic::AtomicU64) -> f64 {
    Duration::from_nanos(cell.load(Ordering::Relaxed)).as_secs_f64()
}

/// Export-phase [profile] stage counters (#535): nanosecond accumulators,
/// same atomics-across-threads shape as [`Pass2Timers`], shared by `&` down to
/// every rayon closure that records time.
///
/// Units: every field is CORE-SECONDS — the sum of per-item (or
/// single-threaded) `Instant` windows across all threads, exactly the
/// `pass2.stage_secs` convention. Where the work is rayon-parallel, the window
/// is taken INSIDE the innermost per-item closure (one geometry for `clip`,
/// one tile for `encode`), never around a whole parallel section, so a
/// stage's number is the CPU time actually spent in it: it routinely exceeds
/// a level's wall time under parallelism, and never double-counts through
/// nested `par_iter`s or work stealing. Work these windows do not cover (the
/// per-tile member sort before encode, channel waits, rayon scheduling) is
/// uncounted, not mis-attributed. See `context/PROFILING.md`.
#[derive(Default)]
#[expect(
    clippy::disallowed_types,
    reason = "#779: per-run profiling counters shared by scoped worker threads"
)]
pub(super) struct ExportTimers {
    /// Reading overview rows: opening the Parquet reader (footer / page-index
    /// setup — paid once per band in partitioning mode, once per wave in
    /// duplicating mode) plus every `ParquetRecordBatchReader::next()` call
    /// (read + Arrow decode). Charged in both modes on a producer thread that
    /// reads ahead of, and concurrently with, the decode/clip consumer: each
    /// wave's producer in [`super::export::process_wave`] (duplicating mode,
    /// #535) and the single-read producer in
    /// [`super::export::fill_member_store`] (partitioning mode, #235) — so it
    /// overlaps `decode`/`clip` in wall time. The producer's `tx.send` (which
    /// can block on the consumer) is excluded.
    pub(super) band_read: atomic::AtomicU64,
    /// Everything per batch around the clip that is not the clip: the
    /// geoarrow → `geo::Geometry` decode, the EPSG:3857 → 4326 reprojection
    /// (timed per geometry inside its `par_iter`), property-column
    /// extraction, and per-row member materialization + routing into the
    /// partition buckets / `MemberStore` — in
    /// [`super::export::collect_wave_members`] and
    /// [`super::export::fanout_batch_members`]. A `MemberStore` spill flush
    /// triggered while routing is subtracted out and charged to
    /// `spill_write` instead.
    pub(super) decode: atomic::AtomicU64,
    /// [`super::export::feature_tile_members`] (the recursive quadtree clip
    /// cascade), timed per geometry inside the `par_iter` that drives it.
    pub(super) clip: atomic::AtomicU64,
    /// Per-tile MVT encode (including the oversized-tile valve) + content
    /// hash + gzip, timed per tile inside [`super::export::encode_members`]'s
    /// parallel section. The member sort that precedes it is not counted.
    pub(super) encode: atomic::AtomicU64,
    /// Partitioning mode only: serializing + writing `MemberStore` spill
    /// segments (spill backing), during the fill and its final flush.
    pub(super) spill_write: atomic::AtomicU64,
    /// Partitioning mode only: `MemberStore::take_wave` — reading and
    /// decoding a wave's spilled segments back (plus the trivial in-RAM
    /// remainder move; ~0 under RAM backing). Single-threaded, per wave.
    pub(super) spill_read: atomic::AtomicU64,
    /// `writer.add_tile_precompressed` calls: the serial per-tile write loop
    /// in [`super::export::export_level`], folded in once per wave.
    pub(super) spool_write: atomic::AtomicU64,
    /// `writer.checkpoint(...)` calls (throttled salvage snapshots,
    /// #229/#459). Not the final `writer.finalize(...)` — see
    /// `phase_walls.finalize`.
    pub(super) checkpoint: atomic::AtomicU64,
    /// The level scan's read (#730): opening each band's reader plus every
    /// `next()` on [`super::export::scan_all_levels`]'s producer thread, the
    /// scan's analogue of `band_read`. Single-threaded; overlaps
    /// `scan_decode` / `scan_size` in wall time.
    pub(super) scan_read: atomic::AtomicU64,
    /// The level scan's per-batch bbox extraction (#730): reading the bbox
    /// covering, or decoding the geometry when the file has none. A WALL
    /// window on the scan's single consumer thread around each batch, so a
    /// rayon-parallel decode inside it counts once, not per core.
    pub(super) scan_decode: atomic::AtomicU64,
    /// The level scan's per-batch tile sizing (`size_bboxes`, #730): a wall
    /// window on the consumer thread, like `scan_decode`.
    pub(super) scan_size: atomic::AtomicU64,
    /// #750 coverage fill, seed: decoding, clipping, projecting and
    /// simplifying the finest level, a wall window per batch on the
    /// consumer thread (its decode is not charged to `decode`).
    pub(super) fill_seed: atomic::AtomicU64,
    /// #750 coverage fill, pyramid: Douglas–Peucker with area credit,
    /// summed per tile across threads.
    pub(super) fill_simplify: atomic::AtomicU64,
    /// #750 coverage fill, pyramid: `union_touching` (both passes), summed
    /// per tile.
    pub(super) fill_union: atomic::AtomicU64,
    /// #750 coverage fill, pyramid: the placeholder-square accumulator,
    /// summed per tile.
    pub(super) fill_squares: atomic::AtomicU64,
    /// #750 coverage fill, encode: a tile's host assignment, budget and
    /// fill-feature encoding, summed per tile (part of `encode`'s window).
    pub(super) fill_encode: atomic::AtomicU64,
    /// #810: time spent waiting to lock a concurrent level group's
    /// `GroupCommit` (#647), summed over the collecting thread and every
    /// encode task. Waiting, not work: not a stage.
    pub(super) group_commit_wait: atomic::AtomicU64,
}

/// [`ExportTimers`] snapshotted in seconds for [`write_export_profile_json`].
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct ExportStageSecs {
    pub(super) band_read: f64,
    pub(super) decode: f64,
    pub(super) clip: f64,
    pub(super) encode: f64,
    pub(super) spill_write: f64,
    pub(super) spill_read: f64,
    pub(super) spool_write: f64,
    pub(super) checkpoint: f64,
    pub(super) scan_read: f64,
    pub(super) scan_decode: f64,
    pub(super) scan_size: f64,
    pub(super) fill_seed: f64,
    pub(super) fill_simplify: f64,
    pub(super) fill_union: f64,
    pub(super) fill_squares: f64,
    pub(super) fill_encode: f64,
    pub(super) group_commit_wait: f64,
}

impl ExportStageSecs {
    /// #810: the stages' core-seconds, the share of the export's CPU they
    /// explain. `fill_encode` is inside `encode`'s window and
    /// `group_commit_wait` is waiting, so neither adds.
    pub(super) fn core_secs(&self) -> f64 {
        self.band_read
            + self.decode
            + self.clip
            + self.encode
            + self.spill_write
            + self.spill_read
            + self.spool_write
            + self.checkpoint
            + self.scan_read
            + self.scan_decode
            + self.scan_size
            + self.fill_seed
            + self.fill_simplify
            + self.fill_union
            + self.fill_squares
    }
}

#[expect(
    clippy::disallowed_types,
    reason = "#779: per-run profiling counters shared by scoped worker threads"
)]
impl ExportTimers {
    /// Run `f`, charging its duration to `cell`. The per-item form used
    /// inside rayon closures (one geometry, one tile): an `Instant` pair and a
    /// relaxed `fetch_add` is noise next to a clip or an MVT encode.
    pub(super) fn time<T>(cell: &atomic::AtomicU64, f: impl FnOnce() -> T) -> T {
        let t = Instant::now();
        let out = f();
        add_nanos(cell, t.elapsed());
        out
    }

    /// Charge the rest of the enclosing scope to `cell` (drop-guard form of
    /// [`Self::time`], for spans with `?` early returns inside them).
    pub(super) fn scope(cell: &atomic::AtomicU64) -> StageScope<'_> {
        StageScope {
            cell,
            start: Instant::now(),
        }
    }

    pub(super) fn stage_secs(&self) -> ExportStageSecs {
        ExportStageSecs {
            band_read: nanos_secs(&self.band_read),
            decode: nanos_secs(&self.decode),
            clip: nanos_secs(&self.clip),
            encode: nanos_secs(&self.encode),
            spill_write: nanos_secs(&self.spill_write),
            spill_read: nanos_secs(&self.spill_read),
            spool_write: nanos_secs(&self.spool_write),
            checkpoint: nanos_secs(&self.checkpoint),
            scan_read: nanos_secs(&self.scan_read),
            scan_decode: nanos_secs(&self.scan_decode),
            scan_size: nanos_secs(&self.scan_size),
            fill_seed: nanos_secs(&self.fill_seed),
            fill_simplify: nanos_secs(&self.fill_simplify),
            fill_union: nanos_secs(&self.fill_union),
            fill_squares: nanos_secs(&self.fill_squares),
            fill_encode: nanos_secs(&self.fill_encode),
            group_commit_wait: nanos_secs(&self.group_commit_wait),
        }
    }
}

/// Drop guard from [`ExportTimers::scope`]: adds the time since it was
/// created to its cell when it goes out of scope.
#[expect(
    clippy::disallowed_types,
    reason = "#779: per-run profiling counters shared by scoped worker threads"
)]
pub(super) struct StageScope<'a> {
    cell: &'a atomic::AtomicU64,
    start: Instant,
}

impl Drop for StageScope<'_> {
    fn drop(&mut self) {
        add_nanos(self.cell, self.start.elapsed());
    }
}

/// Disjoint WALL-clock windows of one export, in run order (#535 review) —
/// the export analogue of convert's `phase_walls`, so
/// `scan + fill + levels + finalize <= total`. The remainder of `total` is
/// the open/validation/writer setup before the scan.
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct ExportPhaseWalls {
    /// `scan_all_levels` + the #498 range restriction + `plan_levels`.
    pub(super) scan: f64,
    /// The #803 variable-depth probe, on its own thread alongside `levels`
    /// (so the walls then overlap). Exactly 0.0 without
    /// `--generate-variable-depth-tile-pyramid`.
    pub(super) probe: f64,
    /// The partitioning-mode single-read fill (`fill_member_store`, #235).
    /// Exactly 0.0 when there is no fill (duplicating mode, or the legacy
    /// per-wave path): that work then happens per wave inside `levels`.
    pub(super) fill: f64,
    /// The per-level loop: every level's wave loop plus the throttled
    /// checkpoints between levels.
    pub(super) levels: f64,
    /// `writer.finalize(...)`.
    pub(super) finalize: f64,
}

/// One exported zoom's profile stats (#535): the `export.per_zoom` entries in
/// `TYLERTOO_PROFILE_JSON`. Deliberately a separate type from
/// [`super::export::ZoomReport`] (the `--report` JSON's per-zoom type) so this
/// diagnostics-only knob cannot change the `--report` schema. `tiles` and
/// `features` come from the same per-level counters `export_level` builds its
/// `ZoomReport` from.
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct ExportZoomProfile {
    pub(super) zoom: u8,
    /// Wall seconds of this zoom's wave loop in `export_level`, from its
    /// start to the last tile handed to the writer. EXCLUDES the
    /// partitioning-mode fill (`phase_walls.fill`, which does the band reads,
    /// decode and clip for every level up front) and the checkpoint after
    /// the level; in duplicating mode it includes the per-wave reads/clip.
    /// In a concurrent level group (#647) it runs from the start of this
    /// zoom's collect to the end of its write, including any wait for a
    /// coarser zoom of the group. A group's zooms overlap and do not sum to
    /// `phase_walls.levels`.
    pub(super) wall_secs: f64,
    pub(super) tiles: usize,
    pub(super) features: usize,
    /// Gzip-compressed tile bytes this zoom PRODUCED (`EncodedTile::data`'s
    /// length summed over every tile handed to the writer), counted BEFORE
    /// the writer's content-hash dedup — a duplicate tile (e.g. an ocean
    /// tile) counts here but is stored once, so this can exceed the zoom's
    /// share of the archive. Not the raw (pre-gzip) MVT size.
    pub(super) bytes: u64,
    /// #810: the partitions this zoom ran per wave: the plan's width after
    /// the #311 memory narrowing, not the export-wide ceiling.
    pub(super) wave_width: usize,
    /// #810: bytes of this zoom's members the member store spilled to disk
    /// (the export-wide store, or the level's own #740 store). 0 in RAM.
    pub(super) spill_bytes: u64,
}

/// Inputs to [`write_export_profile_json`] — the export-phase analogue of
/// [`ProfileJsonInputs`] (#535).
pub(super) struct ExportProfileJsonInputs<'a> {
    /// The archive this export wrote.
    pub(super) output: &'a Path,
    pub(super) layer_name: &'a str,
    /// The overview file's materialization mode (`"partitioning"` /
    /// `"duplicating"`), which decides whether `phase_walls.fill` is used.
    pub(super) mode: &'a str,
    pub(super) phase_walls: ExportPhaseWalls,
    pub(super) total_secs: f64,
    pub(super) stage_secs: ExportStageSecs,
    pub(super) per_zoom: &'a [ExportZoomProfile],
    /// Total wave-loop iterations across every exported level (sum of each
    /// level's `partitions.len().div_ceil(partition_wave)`).
    pub(super) waves_total: usize,
    /// The resolved partition-wave CEILING for this export
    /// ([`super::export::resolve_and_log_partition_wave`]'s return, `auto` or
    /// explicit) — a single scalar, not each level's own #311 auto-narrowed
    /// width.
    pub(super) partition_wave_width: usize,
    /// Number of `writer.checkpoint(...)` calls this export made (throttled
    /// salvage snapshots), not counting the final `finalize`.
    pub(super) checkpoints: u64,
    /// Peak of the RSS samples taken at the export's phase boundaries (after
    /// the scan, the fill, each level, and finalize) — a sampled peak, not a
    /// true high-water mark. `None` when the platform can't report RSS.
    pub(super) peak_rss_mib: Option<f64>,
    /// #571: the continuous sampler's true peak + per-phase maxima, feeding
    /// `export.rss_sampler`. `None` only when profiling was off.
    pub(super) rss_sampler_report: &'a Option<RssSamplerReport>,
}

/// Append a SECOND JSON line to `TYLERTOO_PROFILE_JSON`, if set, for the
/// export phase — the export-side analogue of [`write_profile_json`] (#535).
/// See `context/PROFILING.md`'s "Two JSONL lines for one `tiles` run" section
/// for why this is a second line rather than merged into convert's object;
/// the two are paired by their shared `run_id`. Same best-effort contract as
/// [`write_profile_json`]: an unset/blank env var is a no-op, an open/write
/// error is only logged, and this can never fail (or otherwise affect the
/// bytes of) an export. Only a SUCCESSFUL export reaches this.
pub(super) fn write_export_profile_json(
    inputs: ExportProfileJsonInputs<'_>,
    diagnostics: &crate::diagnostics::Diagnostics,
) {
    let Some(path) = profile_json_target() else {
        return;
    };
    let timestamp = profile_timestamp();
    let per_zoom_json: Vec<serde_json::Value> = inputs
        .per_zoom
        .iter()
        .map(|z| {
            serde_json::json!({
                "zoom": z.zoom,
                "wall_secs": z.wall_secs,
                "tiles": z.tiles,
                "features": z.features,
                "bytes": z.bytes,
                "wave_width": z.wave_width,
                "spill_bytes": z.spill_bytes,
            })
        })
        .collect();
    let (walls, stage) = (inputs.phase_walls, inputs.stage_secs);
    let value = serde_json::json!({
        "timestamp": timestamp,
        "run_id": profile_run_id(),
        "phase": "export",
        "output": inputs.output.display().to_string(),
        "layer": inputs.layer_name,
        "export": {
            "mode": inputs.mode,
            "phase_walls": {
                "scan": walls.scan,
                "probe": walls.probe,
                "fill": walls.fill,
                "levels": walls.levels,
                "finalize": walls.finalize,
                "total": inputs.total_secs,
            },
            "stage_secs": {
                "band_read": stage.band_read,
                "decode": stage.decode,
                "clip": stage.clip,
                "encode": stage.encode,
                "spill_write": stage.spill_write,
                "spill_read": stage.spill_read,
                "spool_write": stage.spool_write,
                "checkpoint": stage.checkpoint,
                "scan_read": stage.scan_read,
                "scan_decode": stage.scan_decode,
                "scan_size": stage.scan_size,
                "fill_seed": stage.fill_seed,
                "fill_simplify": stage.fill_simplify,
                "fill_union": stage.fill_union,
                "fill_squares": stage.fill_squares,
                "fill_encode": stage.fill_encode,
            },
            // #810: the serial path. `spool_write` and `finalize` run on
            // one thread; `group_commit_wait` is threads waiting on the
            // level group's ordered write (#647).
            "serial_secs": {
                "spool_write": stage.spool_write,
                "finalize": walls.finalize,
                "group_commit_wait": stage.group_commit_wait,
            },
            // #810: the single-threaded share of the export's wall.
            "serial_share": (stage.spool_write + walls.finalize) / inputs.total_secs.max(1e-9),
            "per_zoom": per_zoom_json,
            "waves_total": inputs.waves_total,
            "partition_wave_width": inputs.partition_wave_width,
            "checkpoints": inputs.checkpoints,
            "peak_rss_mib": inputs.peak_rss_mib,
            "rss_sampler": rss_sampler_json(inputs.rss_sampler_report),
            "threads": rayon::current_num_threads(),
        },
    });
    append_profile_line(&path, &value, diagnostics);
}

// ============================================================================
// Pass 1: streaming feature scan + ranking resolution
// ============================================================================

/// A candidate Overture road-class column tracked incrementally during pass 1.
struct RoadCandidate {
    idx: usize,
    ranking: ClassRanking,
    /// Distinct known-vocabulary classes seen so far (detection gate).
    found: HashSet<&'static str>,
    /// Per-row class-rank keys, extracted as we stream.
    keys: Vec<Option<f64>>,
    /// Per-row interned class values (coalescing groups, Q3). Populated
    /// only when coalescing is enabled.
    groups: Vec<u32>,
    interner: GroupInterner,
}

/// The ranking tier resolved from the options + schema *before* reading data
/// (Q1). Mirrors `convert::resolve_ranking`'s tier order; the auto tier needs
/// data (vocab overlap, point majority) so its decision lands after pass 1.
enum RankPlan {
    ExplicitSort {
        idx: usize,
        name: String,
    },
    ExplicitClass {
        idx: usize,
        ranking: ClassRanking,
    },
    Auto {
        roads: Vec<RoadCandidate>,
        confidence: Option<(usize, String)>,
    },
    SizeFallback,
}

/// Build the [`RankPlan`] from the schema, validating explicit columns eagerly
/// (same error variants as the in-memory path).
fn build_rank_plan(
    descriptor: &ResolvedSchema,
    options: &ConvertOptions,
) -> Result<RankPlan, ConvertError> {
    let schema = descriptor.schema();
    if let Some(name) = &options.sort_key {
        let idx = schema
            .index_of(name)
            .map_err(|_| ConvertError::SortKeyColumnMissing { name: name.clone() })?;
        return Ok(RankPlan::ExplicitSort {
            idx,
            name: name.clone(),
        });
    }
    if let Some(cr) = &options.class_ranking {
        let idx =
            schema
                .index_of(&cr.column)
                .map_err(|_| ConvertError::ClassRankColumnMissing {
                    name: cr.column.clone(),
                })?;
        let dt = schema.field(idx).data_type();
        if !matches!(dt, DataType::Utf8 | DataType::LargeUtf8) {
            return Err(ConvertError::ClassRankColumnNotString {
                name: cr.column.clone(),
                data_type: format!("{dt:?}"),
            });
        }
        return Ok(RankPlan::ExplicitClass {
            idx,
            ranking: cr.clone(),
        });
    }
    if !options.no_auto_rank {
        // Candidate Overture road-class columns, in schema order (the first
        // one passing the vocab-overlap gate wins, as in the in-memory path).
        let roads: Vec<RoadCandidate> = schema
            .fields()
            .iter()
            .enumerate()
            .filter(|(_, f)| super::convert::is_road_class_candidate(f))
            .map(|(idx, f)| RoadCandidate {
                idx,
                ranking: overture_road_ranking(f.name().clone()),
                found: HashSet::new(),
                keys: Vec::new(),
                groups: Vec::new(),
                interner: GroupInterner::default(),
            })
            .collect();
        // Candidate Overture places confidence column (point-majority gate is
        // decided after pass 1, once kinds are known).
        let confidence = schema
            .fields()
            .iter()
            .enumerate()
            .find(|(_, f)| super::convert::is_confidence_candidate(f))
            .map(|(idx, f)| (idx, f.name().clone()));
        if !roads.is_empty() || confidence.is_some() {
            return Ok(RankPlan::Auto { roads, confidence });
        }
    }
    Ok(RankPlan::SizeFallback)
}

/// Incrementally scan a string column for known road classes, growing `found`
/// until it reaches [`ROAD_VOCAB_MIN_DISTINCT`] (then stops scanning).
fn scan_road_vocab(col: &dyn Array, found: &mut HashSet<&'static str>) {
    use arrow_array::cast::AsArray;

    if found.len() >= ROAD_VOCAB_MIN_DISTINCT {
        return;
    }
    let vocab: HashSet<&'static str> = KNOWN_ROAD_CLASSES.iter().copied().collect();

    macro_rules! scan {
        ($arr:expr) => {{
            let a = $arr;
            for i in 0..a.len() {
                if a.is_null(i) {
                    continue;
                }
                if let Some(&hit) = vocab.get(a.value(i)) {
                    found.insert(hit);
                    if found.len() >= ROAD_VOCAB_MIN_DISTINCT {
                        return;
                    }
                }
            }
        }};
    }
    match col.data_type() {
        DataType::Utf8 => scan!(col.as_string::<i32>()),
        DataType::LargeUtf8 => scan!(col.as_string::<i64>()),
        _ => {}
    }
}

/// Line geometries (+ compatibility groups) collected during pass 1 for the
/// coalescing stage (Q3). This is the streaming pipeline's one deliberate
/// residual `O(lines)` allocation: chaining needs a level's candidate line
/// geometries together, and the candidate set at every non-canonical
/// duplicating level is ALL lines (chains of sub-visibility fragments must
/// be reclaimable, so no winner-table pre-filter applies).
///
/// Bounded by BOTH limbs of [`ConvertOptions::coalesce_max_level_rows`] —
/// the row count and the geometry bytes it implies
/// ([`super::convert::CoalesceGuard`]) — and, as of #449, bounded
/// *while filling*: [`LineScratch`] releases the buffer the moment either
/// limb is crossed, so an over-ceiling input never pays for a scratch the
/// guard is about to discard.
pub(super) struct CoalesceScratch {
    /// Source row index per collected line, ascending input order.
    pub(super) rows: Vec<usize>,
    /// The lines' decoded geometries, parallel to `rows`.
    pub(super) geoms: Vec<Geometry<f64>>,
    /// Sort key per line (Q1 ranking), parallel to `rows`; filled after the
    /// ranking tier resolves.
    pub(super) sort_keys: Vec<Option<f64>>,
    /// Interned class group per line, parallel to `rows`; `None` = no class
    /// ranking active (all lines compatible).
    pub(super) groups: Option<Vec<u32>>,
}

impl CoalesceScratch {
    /// The exact-endpoint join over these lines that every level shares.
    fn exact_chains(&self, options: &ConvertOptions) -> ExactChains<'_> {
        ExactChains::new(
            self.inputs(),
            options.coalesce_junction_angle,
            options.assign.sort_direction,
        )
    }

    /// The per-level chaining inputs (borrowing the collected geometries).
    fn inputs(&self) -> Vec<CoalesceInput<'_>> {
        (0..self.rows.len())
            .map(|i| CoalesceInput {
                index: self.rows[i],
                geom: &self.geoms[i],
                sort_key: self.sort_keys[i],
                group: self.groups.as_ref().map_or(0, |g| g[i]),
            })
            .collect()
    }
}

/// `--cluster-categories` values seen in pass 1 (#827): the column, its
/// interned values, and per input row its value's id
/// ([`GroupInterner::NULL_GROUP`] for null).
struct RowCategories {
    col: usize,
    values: GroupInterner,
    rows: Vec<u32>,
}

impl RowCategories {
    fn new(col: usize) -> Self {
        Self {
            col,
            values: GroupInterner::default(),
            rows: Vec::new(),
        }
    }

    /// Fail with `BudgetExceeded` once the interned values and per-row ids,
    /// on top of the `resident` scan state (the feature table's allocation,
    /// capacity included), outgrow the
    /// memory budget: a high-cardinality column would otherwise grow until
    /// the process is OOM-killed.
    fn require_fits(&self, budget: &MemoryBudget, resident: u64) -> Result<(), ConvertError> {
        let row_bytes = (self.rows.capacity() * std::mem::size_of::<u32>()) as u64;
        budget.require(
            MemoryPhase::Scan,
            resident + self.values.heap_bytes() + row_bytes,
        )
    }
}

/// `(offset, len)` chunks of `chunk_rows` rows over `n` rows: contiguous,
/// non-overlapping, ascending.
fn chunk_ranges(n: usize, chunk_rows: usize) -> Vec<(usize, usize)> {
    let mut ranges = Vec::new();
    let mut off = 0usize;
    while off < n {
        let len = chunk_rows.min(n - off);
        ranges.push((off, len));
        off += len;
    }
    ranges
}

/// Entry-zoom ladder column (#364), resolved by name against the (already
/// #288-renamed) schema so a `--magnitude-ladder level` on a source that also
/// has a reserved `level` still finds the caller's column.
fn ladder_column(schema: &Schema, options: &ConvertOptions) -> Result<Option<usize>, ConvertError> {
    options
        .entry_zoom
        .as_ref()
        .map(|spec| {
            schema.index_of(&spec.column).map_err(|_| {
                ConvertError::from(super::convert::InvalidOption::EntryZoomColumnMissing {
                    column: spec.column.clone(),
                })
            })
        })
        .transpose()
}

/// Result of [`run_pass1`].
struct Pass1Output {
    /// Per-feature assignment inputs (center, squared diagonal, kind,
    /// resolved sort key) — the compact column-major table of #543.
    features: FeatureTable,
    /// The #188/#429 bbox tallies, folded during the scan while the bboxes
    /// existed (#543). The caller resolves the exemplars and emits the
    /// warnings via [`super::convert::BboxTally::finish`].
    bbox_tally: super::convert::BboxTally,
    /// Per-feature unsigned polygon area in square meters (0 for other kinds),
    /// parallel to `features`; empty unless the tiny-polygon accumulator is
    /// on (#384), since it is the one consumer.
    areas: Vec<f32>,
    /// #802: the dataset's junction pins.
    junctions: JunctionNodes,
    /// Resolved ranking provenance (§3.5).
    provenance: RankingProvenance,
    /// Resolved entry-zoom ladder provenance (§3.5, #446); `None` when no
    /// ladder placed a feature.
    entry_zoom: Option<EntryZoomProvenance>,
    /// Per-accumulate-spec source values (Q4), parallel to `acc_cols`.
    acc_values: Vec<Vec<Option<f64>>>,
    /// `--cluster-categories` values (#827), when the option is on.
    categories: Option<RowCategories>,
    /// Line geometries + groups for coalescing (Q3); `None` unless enabled
    /// AND inside the #449 memory ceiling.
    coalesce: Option<CoalesceScratch>,
    /// `(candidate lines, bytes those lines would retain)` over the WHOLE
    /// input — the two totals [`super::convert::coalesce_effective`] judges,
    /// counted for every line whether or not `coalesce` kept it, so the
    /// verdict (and its log line) is the same as a fully-buffering pass's.
    /// `(0, 0)` when coalescing is off.
    line_tally: (usize, u64),
    /// Total input rows streamed (INCLUDING skipped-geometry rows): the
    /// domain of every row-indexed table pass 2 addresses.
    num_rows: usize,
    /// Rows skipped for a null, empty, or non-finite geometry (H4).
    skipped_rows: usize,
    /// #928: the streamed assignment; `features` is empty when it is set.
    stream: Option<StreamAssigner>,
    /// Encoded size of the geometry column over the selected row groups, from
    /// the footers' uncompressed column sizes (#305; footer-derived since
    /// #717, see [`ConvertSource::selected_column_bytes`]). `geom_bytes /
    /// num_rows` is the average encoded-geometry size per input row that
    /// sizes the pass-2 RAM-vs-spill decision and both passes' read-ahead.
    geom_bytes: u64,
    /// Pass-1 stage split in CORE-SECONDS ([profile] / `TYLERTOO_PROFILE_JSON`
    /// instrumentation, measurement base for the pass-1 parallelization
    /// work). Summed across threads, so it can exceed `phase_walls.pass1` —
    /// see [`Pass1StageSecs`].
    pass1_stage_secs: Pass1StageSecs,
}

/// CORE-SECONDS accumulators for pass-1 stages ([profile] logging), stored as
/// nanoseconds — mirrors [`Pass2Timers`]'s atomics pattern (the two engines
/// stay easy to reconcile), and as of #460 the mirroring is literal: `read`
/// is timed on the dedicated reader thread while `decode`/`scan` run
/// concurrently on the consumer's rayon chunks, so these are SUMMED
/// core-seconds across threads, not wall-clock — `read + decode + scan +
/// keys + assemble` can (and on a multi-core box, should) exceed the run's
/// actual wall time, exactly like [`Pass2Timers`]'s "stage sums are
/// core-seconds, overlap wall" already reads.
#[derive(Default)]
#[expect(
    clippy::disallowed_types,
    reason = "#779: per-operation caches, worker coordination and profiling; no diagnostic globals"
)]
struct Pass1Timers {
    /// Parquet read + Arrow decode of the raw batch (`reader.next()`), timed
    /// on the reader thread — overlaps every other stage below.
    read: atomic::AtomicU64,
    /// Geometry column read: `from_arrow_array`, then the [`ScanRows`]
    /// visitor, which does the in-place `scan_feature_traits` walk (bbox +
    /// kind) and the few conversions to `geo::Geometry` this pass keeps
    /// (#650). Summed across the batch's parallel `scan_chunk` rayon tasks.
    decode: atomic::AtomicU64,
    /// Per-row bookkeeping on the scanned rows: attribute-filter and
    /// regional-extract gates, line tally, areas, feature push. Summed
    /// across the batch's parallel `scan_chunk` rayon tasks.
    scan: atomic::AtomicU64,
    /// Ranking-key, accumulate-value, and entry-zoom-ladder column
    /// extraction — serial (order-dependent, `extract_pass1_batch_keys`),
    /// one measurement per batch.
    keys: atomic::AtomicU64,
    /// Post-scan assembly: ranking-tier resolution, sort-key stamping,
    /// entry-level stamping, coalesce-scratch assembly — serial, once for
    /// the whole pass (not per batch).
    assemble: atomic::AtomicU64,
    /// #802: sorting each chunk's polygon vertex occurrences (the final
    /// reduction to pins counts under `assemble`).
    junctions: atomic::AtomicU64,
}

/// Pass-1 stage split, in **core-seconds** (summed across threads, not wall —
/// see [`Pass1Timers`]) — snapshotted for callers outside this module
/// ([profile] logging and the `TYLERTOO_PROFILE_JSON` dump). As of #460 the
/// stages overlap: `read` runs on the reader thread while `decode`/`scan`
/// run on rayon chunks, so their sum can exceed the pass's wall time. As of
/// #717 `read` sums over every reader worker, so with `--read-workers > 1` it
/// can exceed the pass's wall time on its own, as pass 2's does.
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct Pass1StageSecs {
    pub(super) read: f64,
    pub(super) decode: f64,
    pub(super) scan: f64,
    pub(super) keys: f64,
    pub(super) assemble: f64,
    pub(super) junctions: f64,
}

impl Pass1StageSecs {
    /// #810: the stages' core-seconds, the share of pass 1's CPU they explain.
    fn core_secs(&self) -> f64 {
        self.read + self.decode + self.scan + self.keys + self.assemble + self.junctions
    }
}

#[expect(
    clippy::disallowed_types,
    reason = "#779: per-run profiling counters shared by scoped worker threads"
)]
impl Pass1Timers {
    fn add(cell: &atomic::AtomicU64, start: Instant) {
        add_nanos(cell, start.elapsed());
    }
    /// Add a pre-measured duration (used by the reader thread for read time,
    /// mirroring [`Pass2Timers::add_dur`]).
    fn add_dur(cell: &atomic::AtomicU64, dur: Duration) {
        add_nanos(cell, dur);
    }
    fn secs(cell: &atomic::AtomicU64) -> f64 {
        nanos_secs(cell)
    }
    fn stage_secs(&self) -> Pass1StageSecs {
        Pass1StageSecs {
            read: Self::secs(&self.read),
            decode: Self::secs(&self.decode),
            scan: Self::secs(&self.scan),
            keys: Self::secs(&self.keys),
            assemble: Self::secs(&self.assemble),
            junctions: Self::secs(&self.junctions),
        }
    }
    /// Emit the [profile] stage breakdown plus an explicit rows/s figure so a
    /// pass-1 run's throughput is directly comparable across corpora and
    /// machines — the measurement base the pass-1 parallelization work is
    /// gated on.
    fn log_pass1_summary(&self, wall: f64, rows: usize) {
        let s = self.stage_secs();
        let rows_per_sec = if wall > 0.0 { rows as f64 / wall } else { 0.0 };
        log::debug!(
            "[profile] pass1 ({rows} rows): wall={wall:.2}s read={:.2}s decode={:.2}s \
             scan={:.2}s keys={:.2}s assemble={:.2}s junctions={:.2}s \
             rows/s={rows_per_sec:.0} (stage sums are core-seconds, overlap wall)",
            s.read,
            s.decode,
            s.scan,
            s.keys,
            s.assemble,
            s.junctions,
        );
    }
}

/// Pass 1: stream the input (geometry + ranking/accumulate columns only) and
/// produce the per-feature [`AssignFeature`]s (with resolved sort keys), the
/// ranking provenance block (§3.5), and — when clustering with aggregation —
/// the per-spec source values (parallel to `acc_cols`). Memory: `O(in_flight
/// × read_batch)` transient (#460: the reader thread can run up to
/// [`ConvertOptions::in_flight_batches`] batches ahead of the chunked-scan
/// consumer — the same knob pass 2 already used, was `O(read batch)` when
/// pass 1 was single-threaded) + `O(N)` small per-feature records.
/// The sorted, deduplicated column projection pass 1 reads: geometry +
/// ranking candidates + accumulate columns (Q4) + attribute-filter columns
/// (#315).
fn pass1_projection(
    geom_idx: usize,
    plan: &RankPlan,
    acc_cols: &[usize],
    filter: Option<&super::filter::BoundFilter>,
    ladder_col: Option<usize>,
    categories: Option<&RowCategories>,
) -> Vec<usize> {
    let mut cols: Vec<usize> = vec![geom_idx];
    cols.extend(categories.map(|c| c.col));
    // Entry-zoom ladder (#364): pass 1 decides the level, so its column has
    // to be read here even though nothing else in pass 1 looks at it.
    cols.extend(ladder_col);
    if let Some(f) = filter {
        cols.extend(f.columns().iter().copied());
    }
    match plan {
        RankPlan::ExplicitSort { idx, .. } | RankPlan::ExplicitClass { idx, .. } => cols.push(*idx),
        RankPlan::Auto { roads, confidence } => {
            cols.extend(roads.iter().map(|r| r.idx));
            if let Some((idx, _)) = confidence {
                cols.push(*idx);
            }
        }
        RankPlan::SizeFallback => {}
    }
    cols.extend(acc_cols.iter().copied());
    cols.sort_unstable();
    cols.dedup();
    cols
}

/// Stamp each feature's entry level from the ladder column (#364).
///
/// Resolved against the same level plan the buffered pipeline uses, so both
/// engines place a feature identically. A spec that yields no ladder — an
/// unusable column, a GSD-only plan — leaves every `entry_level` as `None`,
/// which is the "no ladder opinion" case the assignment already handles.
/// Returns the footer's ladder provenance, `None` when the ladder placed no
/// feature (#446).
///
/// Lifted out of [`run_pass1`] rather than inlined: pass 1 is already at the
/// cognitive-complexity ceiling the workspace lints enforce, and this is a
/// self-contained step with no other reader in that function.
fn apply_entry_levels(
    options: &ConvertOptions,
    ladder_values: &[Option<f64>],
    num_rows: usize,
    features: &mut FeatureTable,
    diagnostics: &crate::diagnostics::Diagnostics,
) -> Result<Option<EntryZoomProvenance>, ConvertError> {
    if options.entry_zoom.is_none() {
        return Ok(None);
    }
    debug_assert_eq!(ladder_values.len(), num_rows);
    let level_specs = options.levels.resolve(options.gsd_base)?;
    let Some(entry) =
        super::convert::resolve_entry_levels(options, ladder_values, &level_specs, diagnostics)?
    else {
        return Ok(None);
    };
    for pos in 0..features.len() {
        let row = features.indices()[pos];
        features.set_entry_level(pos, entry.levels.get(row).copied().flatten());
    }
    Ok(entry.provenance)
}

/// Upper bound on rows per pass-1 scan chunk (#460): each read batch is
/// sliced into chunks of at most this many rows, each scanned (geometry
/// decode, `scan_feature`, bbox/filter gating) in parallel across a rayon
/// `par_iter`. Large enough that per-chunk overhead (a `RecordBatch::slice`,
/// a `from_arrow_array` re-wrap, and a `Vec` allocation per output field)
/// stays negligible next to the per-row work it parallelizes.
///
/// The size actually used is [`adaptive_pass1_chunk_rows`], not this constant
/// — see there for why a fixed 1024 under-fans out.
const PASS1_CHUNK_ROWS: usize = 1024;

/// Floor on rows per pass-1 scan chunk (#460 review, S3-c). Below roughly
/// this many rows the fixed per-chunk overhead (slice + `from_arrow_array` +
/// four `Vec` allocations, measured at ~8x the per-chunk cost of the decode
/// itself on the geometry-union type) starts to eat the parallel win, so a
/// tiny `--read-batch-size` gets fewer, fatter chunks rather than one task
/// per handful of rows. 256 keeps a 512-row batch at 2 chunks (fan-out
/// preserved) while never going below a chunk the decode can amortize.
const MIN_PASS1_CHUNK_ROWS: usize = 256;

/// Rows per pass-1 scan chunk for a given read-batch size: split the batch
/// across the rayon pool rather than into fixed 1024-row pieces.
///
/// A fixed [`PASS1_CHUNK_ROWS`] fans a default 8192-row batch into only 8
/// chunks — fewer than the cores on a typical machine — and silently
/// disables chunking entirely for `--read-batch-size` below 1024, which is
/// exactly what `docs/reference/tuning.md` tells users to do to cut memory.
/// Clamped to [`MIN_PASS1_CHUNK_ROWS`]..=[`PASS1_CHUNK_ROWS`] so neither end
/// degenerates.
///
/// The merge is size-invariant by construction (chunk-local indices, rebased
/// in ascending chunk order), so this only moves the work split, never the
/// output — pinned by the `run_pass1_with_chunk_rows` equivalence tests.
fn adaptive_pass1_chunk_rows(read_batch_size: usize) -> usize {
    let threads = rayon::current_num_threads().max(1);
    (read_batch_size.max(1) / threads).clamp(MIN_PASS1_CHUNK_ROWS, PASS1_CHUNK_ROWS)
}

/// One batch handed from the pass-1 reader thread to the parallel-scan
/// consumer — mirrors [`pipeline::ReadMsg`], pass 2's equivalent.
struct Pass1ReadMsg {
    batch: RecordBatch,
    read_dur: Duration,
}

/// One line geometry collected while scanning a chunk (Q3 coalescing),
/// chunk-local until the consumer rebases it (see [`ChunkScan`]).
struct ChunkLine {
    /// Row offset within the chunk (0-based).
    local_row: usize,
    /// This line's position within [`ChunkScan::features`] — rebased by the
    /// consumer into a position within the pass's full `features` vector,
    /// exactly like the pre-parallel `line_feat_pos` bookkeeping.
    local_feat_pos: usize,
    geom: Geometry<f64>,
}

/// What pass 1 does with the chunk's line features (#449).
///
/// Coalescing's memory guard is evaluated over the WHOLE input's line count
/// and retained geometry bytes, so those two totals are tallied for every
/// line whatever happens next — they are two adds over a geometry the scan
/// has already decoded. Only the geometry *retention* is conditional: once
/// the running totals cross the ceiling the collected buffer is freed and
/// the scan drops to [`Tally`](Self::Tally), because the post-hoc guard is
/// going to discard that buffer anyway.
#[derive(Clone, Copy, PartialEq, Eq)]
enum LineCollect {
    /// Coalescing is off: lines are of no interest at all.
    Off,
    /// Count and weigh the lines, but retain no geometry.
    Tally,
    /// Count, weigh, and retain the geometry for the coalescing scratch.
    Collect,
}

/// Result of scanning one chunk of a batch ([`scan_chunk`]): every index
/// inside this struct is CHUNK-LOCAL (0-based within the chunk's own row
/// range). The consumer rebases every index by the chunk's global row/feature
/// offset before merging into the pass's accumulators — never handed a global
/// base, so there is no way to rebase twice or drift (see the module's
/// pass-1 parallelization notes on `run_pass1`).
struct ChunkScan {
    /// Features found in this chunk; each index is the row's offset WITHIN
    /// THE CHUNK, rebased by the consumer to `chunk_base + i`.
    features: FeatureTable,
    /// The #188/#429 bbox tallies for this chunk's kept features, with
    /// chunk-local exemplar indices (#543: the feature table no longer keeps
    /// bboxes, so the tally is folded here, where they still exist).
    tally: super::convert::BboxTally,
    /// #384 polygon areas, parallel to `features` (empty unless enabled).
    areas: Vec<f32>,
    /// #802: this chunk's polygon vertex occurrences, sorted and unique.
    junctions: Vec<Occurrence>,
    /// One entry per chunk row: was it kept (became a feature)? Length
    /// equals the chunk's row count; merged into the batch-wide `kept_row`
    /// the ladder-blanking step reads.
    kept_row: Vec<bool>,
    /// Line geometries retained for the coalescing scratch — empty unless
    /// this chunk was scanned in [`LineCollect::Collect`] mode.
    lines: Vec<ChunkLine>,
    /// Line features seen in this chunk, retained or not (#449 guard limb 1).
    line_count: usize,
    /// Bytes those lines would retain in the scratch (#449 guard limb 2),
    /// via [`super::coalesce::collected_line_bytes`] — tallied even in
    /// [`LineCollect::Tally`] mode, so the guard's verdict never depends on
    /// where collection happened to stop.
    line_bytes: u64,
    point_count: usize,
    /// Rows skipped for a null, empty, or non-finite geometry (H4) — NOT
    /// including attribute-filtered or bbox-missed rows, matching the
    /// pre-parallel `skipped_rows` semantics exactly.
    skipped_rows: usize,
}

/// Prefix a pass-1 geometry decode failure with the GLOBAL row range of the
/// chunk it came from (#460 review): the underlying `batch_processor` message
/// carries a *chunk-local* index, which on its own points a user at the wrong
/// row of their file. A `GeoParquetRead` payload is unwrapped rather than
/// nested so the sentence is not repeated twice.
///
/// Diagnostics only — see [`scan_chunk`]'s `diag_row_base`.
fn decode_error_at_rows(diag_row_base: usize, chunk_len: usize, e: crate::Error) -> crate::Error {
    if matches!(&e, crate::Error::Accounting(_)) {
        return e;
    }
    crate::GeoParquetReadError::AtRows {
        start: diag_row_base,
        end: diag_row_base + chunk_len,
        error: Box::new(e),
    }
    .into()
}

/// One usable pass-1 row as [`ScanRows`] found it: kind and bbox from
/// [`scan_feature_traits`], plus the converted geometry when this pass keeps
/// one for the row.
struct ScannedRow {
    kind: FeatureKind,
    /// In the input's units, which the coordinate-range tallies speak.
    source_bbox: [f64; 4],
    /// Web Mercator meters, as everything convert computes with.
    bbox: [f64; 4],
    /// `Some` exactly for the rows [`ScanRows`] was asked to convert.
    geom: Option<Geometry<f64>>,
    /// The row misses `--mask` (#826); [`scan_chunk`] drops it.
    outside_mask: bool,
}

/// Pass 1's geometry visitor (#650): scan each row where it lies and convert
/// to a `geo::Geometry` only the rows that keep one. Before #650 pass 1
/// converted every row, then scanned the copy and dropped it.
///
/// Rows still convert when coalescing is on and the row is a line (it is
/// weighed for the #449 guard and may be retained), or when the #384
/// accumulator wants areas (every kept row is measured). Both apply before
/// the regional-extract gate, which [`scan_chunk`] runs later, so a row
/// outside the region converts too, as every row did before #650.
///
/// One entry per array slot. `None` is a null or unusable geometry, the two
/// cases the old path skipped. A row `filter_mask` drops is not scanned and
/// reads `None` too; [`scan_chunk`] checks the mask first, so it never
/// counts. Every row is still read, so a value the reader rejects fails the
/// chunk whether or not the filter keeps it, as before.
struct ScanRows<'m> {
    /// What the batch's geometry is stored in.
    crs: Crs,
    diagnostics: &'m crate::diagnostics::Diagnostics,
    row_base: usize,
    filter_mask: Option<&'m [Option<bool>]>,
    /// `--mask` (#826): rows that miss it are dropped here, where the
    /// geometry is at hand. Its test converts the rows whose bbox reaches it.
    mask: Option<&'m super::mask::MaskIndex>,
    line_geoms: bool,
    all_geoms: bool,
    /// #802: every polygon row's vertex occurrences, for the junction pins;
    /// `None` once they outgrew the budget.
    junctions: Option<&'m mut Vec<Occurrence>>,
}

impl GeoArrowVisitor for ScanRows<'_> {
    type Output = Vec<Option<ScannedRow>>;

    fn visit<'a, A>(mut self, accessor: &'a A) -> crate::Result<Self::Output>
    where
        A: GeoArrowArrayAccessor<'a>,
        A::Item: ToGeoGeometry<f64>,
    {
        let mut out = Vec::with_capacity(accessor.len());
        let mut ring_buf = Vec::new();
        for (i, item) in accessor.iter().enumerate() {
            let item =
                item.transpose()
                    .map_err(|e| crate::GeoParquetReadError::InvalidGeometry {
                        index: i,
                        message: e.to_string(),
                    })?;
            if self.filter_mask.is_some_and(|m| m[i] != Some(true)) {
                self.diagnostics.source_loss(
                    (self.row_base + i) as u64,
                    None,
                    crate::diagnostics::SourceLossCause::Filtered,
                )?;
                out.push(None);
                continue;
            }
            let Some(g) = item else {
                self.diagnostics.source_loss(
                    (self.row_base + i) as u64,
                    None,
                    crate::diagnostics::SourceLossCause::MissingGeometry,
                )?;
                out.push(None);
                continue;
            };
            let Some((kind, source_bbox)) = scan_feature_traits(&g) else {
                use geo::CoordsIter;
                let non_finite = g.try_to_geometry().is_some_and(|g| {
                    g.coords_iter()
                        .any(|c| !c.x.is_finite() || !c.y.is_finite())
                });
                let cause = if non_finite {
                    self.diagnostics
                        .record(crate::diagnostics::Diagnostic::NonFiniteGeometry { count: 1 });
                    crate::diagnostics::SourceLossCause::NonFiniteGeometry
                } else {
                    crate::diagnostics::SourceLossCause::MissingGeometry
                };
                self.diagnostics
                    .source_loss((self.row_base + i) as u64, None, cause)?;
                out.push(None);
                continue;
            };
            let bbox = self.crs.bbox_to_mercator(source_bbox);
            let keep_geom = self.all_geoms || (self.line_geoms && kind == FeatureKind::Line);
            let mut outside_mask = false;
            let geom = if let Some(mask) = self.mask {
                let hit = mask.keep(&g, self.crs, &bbox);
                outside_mask = hit.is_none();
                hit.filter(|_| keep_geom)
            } else if keep_geom {
                // `scan_feature_traits` is `Some` only where this conversion
                // is, so this `None` arm never runs; if it did, the row would
                // be skipped, as the old path skipped it.
                let Some(geom) = g.try_to_geometry() else {
                    out.push(None);
                    continue;
                };
                Some(self.crs.geometry_to_mercator(geom))
            } else {
                None
            };
            if let (FeatureKind::Polygon, Some(occ)) = (kind, self.junctions.as_deref_mut()) {
                // A kept geometry is projected already.
                match &geom {
                    Some(m) => {
                        super::junction::push_geometry(m, Crs::Epsg3857, &mut ring_buf, occ);
                    }
                    None => super::junction::push_geometry(&g, self.crs, &mut ring_buf, occ),
                }
            }
            out.push(Some(ScannedRow {
                kind,
                source_bbox,
                bbox,
                geom,
                outside_mask,
            }));
        }
        Ok(out)
    }
}

/// Scan one chunk of a pass-1 batch: scan its geometry slice in place
/// ([`ScanRows`]), then apply the attribute filter / null-or-invalid-geometry
/// / regional-bbox gates and bucket each surviving row into a chunk-local
/// [`AssignFeature`] — the per-row body of the pre-#460 `run_pass1` loop,
/// unchanged in logic, just scoped to `[0, gcol.len())` instead of a whole
/// batch so it can run as one rayon task among several.
///
/// `diag_row_base` supplies diagnostic row addresses: decode failures and
/// source losses. Feature-table indices stay chunk-local and are rebased by
/// the consumer ([`merge_pass1_chunks`]); they never use this diagnostic base
/// (see [`ChunkScan`]).
fn scan_chunk(
    ctx: &Pass1Ctx<'_>,
    geom_field: &Field,
    gcol: &dyn Array,
    diag_row_base: usize,
    filter_mask: Option<&[Option<bool>]>,
    inputs: ScanCollection,
    timers: &Pass1Timers,
) -> Result<ChunkScan, ConvertError> {
    let ScanCollection {
        collect_lines,
        want_areas,
        junctions: want_junctions,
    } = inputs;
    let bbox_query = ctx.bbox_query;
    let crs = ctx.crs;
    let diagnostics = ctx.diagnostics;
    let chunk_len = gcol.len();
    let t_decode = Instant::now();
    let mut junctions = Vec::new();
    let garr = from_arrow_array(gcol, geom_field).map_err(|e| {
        decode_error_at_rows(
            diag_row_base,
            chunk_len,
            crate::GeoParquetReadError::Decode {
                stage: "geometry decode",
                message: e.to_string(),
            }
            .into(),
        )
    })?;
    let rows = visit_geoarrow_array(
        garr.as_ref(),
        ScanRows {
            crs,
            diagnostics,
            row_base: diag_row_base,
            filter_mask,
            mask: ctx.mask,
            line_geoms: collect_lines != LineCollect::Off,
            all_geoms: want_areas,
            junctions: want_junctions.then_some(&mut junctions),
        },
    )
    .map_err(|e| decode_error_at_rows(diag_row_base, chunk_len, e))?;
    Pass1Timers::add(&timers.decode, t_decode);
    if want_junctions {
        let t_junctions = Instant::now();
        super::junction::compact(&mut junctions);
        Pass1Timers::add(&timers.junctions, t_junctions);
    }

    let t_scan = Instant::now();
    // Upper bounds: every chunk row could become a feature (or a line, or an
    // area entry when the row is a polygon). Slight over-allocation on a
    // mostly-skipped/mostly-non-polygon chunk beats the repeated reallocation
    // an unsized `Vec::new()` would otherwise do as the chunk fills in.
    let mut features = FeatureTable::with_capacity(chunk_len);
    let mut tally = super::convert::BboxTally::default();
    let mut areas: Vec<f32> = Vec::with_capacity(if want_areas { chunk_len } else { 0 });
    let mut kept_row = vec![false; rows.len()];
    let mut lines: Vec<ChunkLine> = Vec::with_capacity(match collect_lines {
        LineCollect::Collect => chunk_len,
        LineCollect::Off | LineCollect::Tally => 0,
    });
    let mut line_count = 0usize;
    let mut line_bytes = 0u64;
    let mut point_count = 0usize;
    let mut skipped_rows = 0usize;

    for (i, row) in rows.into_iter().enumerate() {
        // Attribute filter (#315): keep only rows where the predicate is
        // TRUE. The row index still advances (row-keyed tables stay
        // aligned); the slot stays UNASSIGNED so pass 2 drops it too.
        if let Some(mask) = filter_mask {
            if mask[i] != Some(true) {
                continue;
            }
        }
        // #274/#650: one in-place walk gave the usable filter, bbox, and
        // kind. `None` is a null or an unusable (empty or non-finite)
        // geometry, both skipped.
        let Some(ScannedRow {
            kind,
            source_bbox,
            bbox: fbbox,
            geom,
            outside_mask,
        }) = row
        else {
            skipped_rows += 1;
            continue;
        };
        if outside_mask {
            diagnostics.source_loss(
                (diag_row_base + i) as u64,
                None,
                crate::diagnostics::SourceLossCause::OutsideMask,
            )?;
            continue;
        }
        // Regional extract (#102): a feature whose bbox misses the region
        // produces no AssignFeature — its winner-table slot stays at the
        // UNASSIGNED sentinel, so pass 2 drops the row too. The row index
        // still advances (row-keyed tables stay aligned).
        if let Some(q) = bbox_query {
            if !q.intersects(&fbbox) {
                diagnostics.source_loss(
                    (diag_row_base + i) as u64,
                    None,
                    crate::diagnostics::SourceLossCause::OutsideBbox,
                )?;
                continue;
            }
        }
        if matches!(kind, FeatureKind::Point) {
            point_count += 1;
        }
        // `ScanRows` converted this row exactly when one of these needs it.
        if want_areas {
            let g = geom
                .as_ref()
                .expect("ScanRows converts every row for areas");
            areas.push(polygon_area_f32(g));
        }
        if collect_lines != LineCollect::Off && matches!(kind, FeatureKind::Line) {
            let g = geom.expect("ScanRows converts line rows while coalescing");
            line_count += 1;
            line_bytes += collected_line_bytes(&g);
            if collect_lines == LineCollect::Collect {
                lines.push(ChunkLine {
                    local_row: i,
                    local_feat_pos: features.len(),
                    geom: g,
                });
            }
        }
        kept_row[i] = true;
        // #543: the bbox is tallied HERE, while it exists — the table
        // retains only center + squared diagonal.
        tally.observe(&source_bbox, &fbbox, crs, i);
        features.push(&AssignFeature {
            index: i, // chunk-local; the consumer rebases to `chunk_base + i`
            bbox: fbbox,
            kind,
            sort_key: None, // filled below once the ranking tier resolves
            entry_level: None,
        });
    }
    Pass1Timers::add(&timers.scan, t_scan);

    Ok(ChunkScan {
        features,
        tally,
        areas,
        junctions,
        kept_row,
        lines,
        line_count,
        line_bytes,
        point_count,
        skipped_rows,
    })
}

/// Per-batch columnar key extraction for pass 1: ranking keys (explicit
/// sort/class, or the auto-detected road-class/confidence candidates),
/// accumulate-column values (Q4), and the entry-zoom ladder column (#364).
/// Order-dependent — [`GroupInterner`] interns class values in first-seen
/// order — so this always runs serially over the FULL (unsliced) batch, never
/// chunked, exactly as the pre-#460 loop did.
///
/// Pulled out of [`run_pass1_with_chunk_rows`] rather than inlined: it is a
/// self-contained step with no other reader of the intermediate state, and
/// inlining it pushes that function over the workspace's line-count lint.
fn extract_pass1_batch_keys(
    batch: &RecordBatch,
    proj: &dyn Fn(usize) -> usize,
    plan: &mut RankPlan,
    collect_lines: bool,
    ladder_col: Option<usize>,
    kept_row: &[bool],
    inputs: Pass1Keys<'_>,
) -> Result<(), ConvertError> {
    let Pass1Keys {
        explicit_keys,
        confidence_keys,
        explicit_interner,
        explicit_groups,
        acc_cols,
        acc_values,
        ladder_values,
        category,
        budget,
        retain_keys,
    } = inputs;
    let collect_lines = collect_lines && retain_keys;
    match plan {
        RankPlan::ExplicitSort { .. } | RankPlan::ExplicitClass { .. } if !retain_keys => {}
        RankPlan::ExplicitSort { idx, .. } => {
            explicit_keys.extend(extract_sort_keys(batch.column(proj(*idx)).as_ref()));
        }
        RankPlan::ExplicitClass { idx, ranking } => {
            let col = batch.column(proj(*idx));
            explicit_keys.extend(extract_class_ranks(col.as_ref(), ranking)?);
            if collect_lines {
                explicit_interner.extend(col.as_ref(), explicit_groups);
            }
        }
        RankPlan::Auto { roads, confidence } => {
            for cand in roads.iter_mut() {
                let col = batch.column(proj(cand.idx));
                scan_road_vocab(col.as_ref(), &mut cand.found);
                if retain_keys {
                    cand.keys
                        .extend(extract_class_ranks(col.as_ref(), &cand.ranking)?);
                }
                if collect_lines {
                    cand.interner.extend(col.as_ref(), &mut cand.groups);
                }
            }
            if let Some((idx, _)) = confidence.as_ref().filter(|_| retain_keys) {
                confidence_keys.extend(extract_sort_keys(batch.column(proj(*idx)).as_ref()));
            }
        }
        RankPlan::SizeFallback => {}
    }

    // Accumulate columns (Q4): per-spec source values, in row order.
    // `extract_numeric_values`, not `extract_sort_keys` — aggregating is not
    // ranking, so ±inf is a summand and only NaN is skipped (#428). Must
    // match `convert::extract_accumulate_values`, which the buffered engine
    // uses: the two engines are byte-identical by contract.
    for (s, &idx) in acc_cols.iter().enumerate() {
        acc_values[s].extend(extract_numeric_values(batch.column(proj(idx)).as_ref()));
    }
    if let Some(c) = category {
        c.values.extend_kept(
            batch.column(proj(c.col)).as_ref(),
            Some(kept_row),
            &mut c.rows,
        );
        c.require_fits(budget.0, budget.1)?;
    }

    // Entry-zoom ladder (#364): row-indexed, like the ranking keys above, but
    // blanked for rows this pass rejected (null/unusable geometry, a false
    // `--filter` predicate, a `--bbox` miss). Those rows produce no feature,
    // so letting their values into the ladder would add rungs the buffered
    // engine never sees and shift every weaker feature by `step`.
    if let Some(idx) = ladder_col {
        let keys = extract_sort_keys(batch.column(proj(idx)).as_ref());
        ladder_values.extend(
            keys.into_iter()
                .zip(kept_row)
                .map(|(k, keep)| if *keep { k } else { None }),
        );
    }
    Ok(())
}

/// Pass-1 line bookkeeping for coalescing (#449): the collected scratch, the
/// exact whole-input tally the memory guard is evaluated over, and the
/// ceiling that stops collection.
///
/// The guard used to run only after pass 1 had finished collecting, so an
/// input over the ceiling paid for the whole buffer and then threw it away —
/// 11.9 GiB of peak RSS on germany-segments (19.2M lines) for a run that
/// emits no chains at all. Here the ceiling is enforced *while* collecting:
/// [`absorb`](Self::absorb) releases the buffer the moment the running
/// totals cross it and the scan drops to [`LineCollect::Tally`].
///
/// The verdict is unchanged and stays exact: `lines`/`bytes` count EVERY
/// line feature, retained or not, so [`tripped`](Self::tripped) — and the
/// [`super::convert::coalesce_effective`] call that logs it — see the same
/// totals a fully-collecting pass would have produced, independent of the
/// read-batch size, the scan chunking, and the order chunks merge in.
struct LineScratch {
    /// What the next batch's chunks should do with their line features.
    mode: LineCollect,
    /// Source row index per retained line, ascending input order.
    rows: Vec<usize>,
    /// Each retained line's position in the pass's `features` vector.
    feat_pos: Vec<usize>,
    /// The retained geometries, parallel to `rows`.
    geoms: Vec<Geometry<f64>>,
    /// Line features seen so far, retained or not.
    lines: usize,
    /// Bytes those lines would retain (`collected_line_bytes`).
    bytes: u64,
    guard: super::convert::CoalesceGuard,
}

impl LineScratch {
    fn new(options: &ConvertOptions, budget: &MemoryBudget) -> Self {
        Self {
            mode: if options.coalesce_lines {
                LineCollect::Collect
            } else {
                LineCollect::Off
            },
            rows: Vec::new(),
            feat_pos: Vec::new(),
            geoms: Vec::new(),
            lines: 0,
            bytes: 0,
            guard: super::convert::CoalesceGuard::new(options, budget),
        }
    }

    /// Has the input already exceeded either limb of the memory guard?
    fn tripped(&self) -> bool {
        self.mode != LineCollect::Off && self.guard.trips(self.lines, self.bytes)
    }

    /// Merge one chunk's line results, rebasing its chunk-local indices, then
    /// stop collecting (and free what was collected) if the running totals
    /// have crossed the ceiling. `chunk_lines` is dropped ungathered once
    /// collection has stopped.
    fn absorb(
        &mut self,
        chunk_lines: Vec<ChunkLine>,
        chunk_base: usize,
        feat_offset: usize,
        line_count: usize,
        line_bytes: u64,
    ) {
        self.lines += line_count;
        self.bytes += line_bytes;
        if self.mode == LineCollect::Collect {
            for line in chunk_lines {
                self.rows.push(chunk_base + line.local_row);
                self.feat_pos.push(feat_offset + line.local_feat_pos);
                self.geoms.push(line.geom);
            }
            if self.tripped() {
                self.release();
            }
        }
    }

    /// Free the collected buffer and stop collecting — the guard is going to
    /// skip coalescing, so every retained byte from here on is waste.
    fn release(&mut self) {
        self.mode = LineCollect::Tally;
        self.rows = Vec::new();
        self.feat_pos = Vec::new();
        self.geoms = Vec::new();
        log::debug!(
            "[convert] coalescing memory guard tripped after {} candidate line(s) / {} \
             of modelled geometry ({:?}): pass 1 released the line \
             scratch and is now only counting",
            self.lines,
            super::convert::human_bytes(self.bytes),
            self.guard,
        );
    }

    /// The finished scratch, or `None` when coalescing is off or the guard
    /// tripped. `sort_keys` are read off the features the lines produced;
    /// `groups` are the row-indexed interned class values, when class-ranked.
    fn finish(
        self,
        features: &FeatureTable,
        all_groups: Option<Vec<u32>>,
    ) -> Option<CoalesceScratch> {
        if self.mode != LineCollect::Collect {
            return None;
        }
        Some(CoalesceScratch {
            sort_keys: self
                .feat_pos
                .iter()
                .map(|&p| features.sort_key(p))
                .collect(),
            groups: all_groups.map(|g| self.rows.iter().map(|&r| g[r]).collect()),
            rows: self.rows,
            geoms: self.geoms,
        })
    }
}

/// Free the row-indexed coalescing class groups (and their interners) once
/// the #449 ceiling has tripped: they only ever feed the line scratch
/// ([`LineScratch::finish`]), which a tripped pass hands back as `None`, and
/// [`resolve_ranking_tier`] discards them when collection has stopped — so
/// past the trip they are 4 B/row (plus the interned class strings) of dead
/// weight. Ranking keys (`keys`) are untouched: the ranking still needs them.
fn release_coalesce_groups(
    plan: &mut RankPlan,
    explicit_groups: &mut Vec<u32>,
    explicit_interner: &mut GroupInterner,
) {
    *explicit_groups = Vec::new();
    *explicit_interner = GroupInterner::default();
    if let RankPlan::Auto { roads, .. } = plan {
        for cand in roads.iter_mut() {
            cand.groups = Vec::new();
            cand.interner = GroupInterner::default();
        }
    }
}

/// Merge one batch's chunk-local [`scan_chunk`] results into the pass's
/// running accumulators, IN ASCENDING CHUNK ORDER, rebasing every chunk-local
/// index (`AssignFeature::index`, a line's row, a line's position in
/// `features`) by `base + chunk_start` as it merges. Returns the batch-wide
/// `kept_row` flags (one per batch row) the ladder-blanking step reads.
///
/// Pulled out of [`run_pass1_with_chunk_rows`] rather than inlined: it is a
/// self-contained step (no other reader of `ranges`/`chunk_results` exists)
/// and inlining it pushes that function over the workspace's line-count lint.
fn merge_pass1_chunks(
    chunk_results: Vec<Result<ChunkScan, ConvertError>>,
    ranges: &[(usize, usize)],
    base: usize,
    inputs: Pass1Accum<'_>,
) -> Result<Vec<bool>, ConvertError> {
    let Pass1Accum {
        features,
        tally,
        areas,
        lines,
        point_count,
        skipped_rows,
        junctions,
        mut stream,
    } = inputs;
    // The ranges tile the batch contiguously from 0, so the last one's end is
    // the batch row count (0 for an empty batch).
    let n = ranges.last().map_or(0, |&(start, len)| start + len);
    let mut kept_row = vec![false; n];
    for (ci, res) in chunk_results.into_iter().enumerate() {
        let mut chunk = res?;
        let (start, _len) = ranges[ci];
        let chunk_base = base + start;
        kept_row[start..start + chunk.kept_row.len()].copy_from_slice(&chunk.kept_row);
        *point_count += chunk.point_count;
        *skipped_rows += chunk.skipped_rows;
        if let Some(held) = stream.as_deref_mut() {
            held.push((
                std::mem::take(&mut chunk.features),
                std::mem::take(&mut chunk.areas),
                chunk_base,
                chunk.kept_row.len(),
            ));
        } else {
            // Empty unless the #384 accumulator is on, so no `want_areas` gate
            // is needed here — an empty `extend` is a no-op.
            areas.extend(chunk.areas);
        }
        junctions.push(chunk.junctions);
        let feat_offset = features.len();
        lines.absorb(
            chunk.lines,
            chunk_base,
            feat_offset,
            chunk.line_count,
            chunk.line_bytes,
        );
        tally.merge(&chunk.tally, chunk_base);
        if stream.is_none() {
            features.append_rebased(&chunk.features, chunk_base);
        }
    }
    Ok(kept_row)
}

/// #802: whether pass 1 collects the shared-border pins: asked for, and
/// polygons simplify (duplicating mode, `--simplify-factor` > 0).
fn wants_pins(options: &ConvertOptions) -> bool {
    let s = &options.simplify;
    s.shared_nodes && s.factor_for(true) > 0.0 && options.mode == Mode::Duplicating
}

/// #802: [`super::junction::absorb`] beside the feature table, in the
/// scan's budget.
fn absorb_junctions(
    ctx: &Pass1Ctx<'_>,
    features: &FeatureTable,
    acc: &mut Vec<Occurrence>,
    batch: &mut Vec<Vec<Occurrence>>,
) -> bool {
    let fits = |bytes| {
        let bytes = features.allocated_bytes() + bytes;
        ctx.budget.require(MemoryPhase::Scan, bytes).is_ok()
    };
    super::junction::absorb(acc, batch, fits, ctx.diagnostics)
}

/// [`run_pass1`], with the within-batch scan chunk size as an explicit
/// parameter (production always calls it via [`run_pass1`] with
/// [`PASS1_CHUNK_ROWS`]; tests use this directly to compare a heavily-chunked
/// run against `chunk_rows: usize::MAX` — effectively one chunk per batch,
/// the pre-#460 shape — and assert byte-identical [`Pass1Output`]).
///
/// Reader thread ([`super::pipe::scoped_pipe`], depth = pass 2's resolved
/// in-flight-batches setting; it reads through [`read_in_order`], so with
/// `--read-workers > 1` it is the in-order merge of several readers, #717)
/// → consumer: each batch is sliced into
/// `chunk_rows`-row chunks (`RecordBatch::slice`, zero-copy), scanned in
/// parallel by [`scan_chunk`] (geometry decode + gating), then merged back in
/// ascending chunk order on the consumer thread. The order-dependent pieces —
/// [`GroupInterner`], the columnar ranking/accumulate/ladder column
/// extraction, and the coalesce-scratch line order — stay serial, running
/// once per batch on the full (unsliced) batch exactly as before; only the
/// per-row geometry decode + `scan_feature` + gating work is chunked and
/// parallelized. A skipped row (null/non-finite geometry, a false
/// `--filter`, or a `--bbox` miss) still advances the row index it would
/// under the serial loop — [`ChunkScan`] returns chunk-local indices and the
/// consumer rebases them to `chunk_base + i` before merging, so a feature's
/// global `index` (and everything keyed by it downstream, notably
/// `Priority::beats`'s `stable_hash(index)` tie-break) is identical
/// regardless of `chunk_rows`.
///
/// Memory: `O(in_flight × read_batch)` transient plus `O(N)` small
/// per-feature records. The reader thread can now run up to `in_flight`
/// batches ([`ConvertOptions::in_flight_batches`]) ahead of the chunked-scan
/// consumer, up from the pre-#460 `O(read batch)` — pass 1 shares the same
/// read/compute overlap knob pass 2 already used.
fn run_pass1_with_chunk_rows(
    ctx: &Pass1Ctx<'_>,
    chunk_rows: usize,
) -> Result<Pass1Output, ConvertError> {
    let input_schema = ctx.descriptor.schema();
    let geom_idx = ctx
        .descriptor
        .geometry_name()
        .and_then(|n| input_schema.index_of(n).ok())
        .ok_or_else(|| ConvertError::NoGeometryColumn {
            input: ctx.source.display_name(),
        })?;
    let options = ctx.config.options();
    let diagnostics = ctx.diagnostics;
    let acc_cols = ctx.acc_cols;
    let row_groups = ctx.selected_row_groups;
    let filter = ctx.bound_filter;
    let chunk_rows = chunk_rows.max(1);
    let mut plan = build_rank_plan(ctx.descriptor, options)?;

    let ladder_col = ladder_column(input_schema, options)?;

    let mut category = cluster_category_column(input_schema, options).map(RowCategories::new);
    let cols = pass1_projection(
        geom_idx,
        &plan,
        acc_cols,
        filter,
        ladder_col,
        category.as_ref(),
    );
    // Original schema index → projected batch column index.
    let proj = |orig: usize| cols.binary_search(&orig).expect("projected column");
    let gcol_idx = proj(geom_idx);

    // Regional extract (#102): read only the bbox-selected row groups
    // (identical per-part selection in pass 2, keeping row indices aligned).
    // #717: the read is mostly zstd decompression, which one reader thread
    // does at ~0.8 GB/s and so bounded pass 1's wall time. Pass 1 reads
    // through pass 2's ordered parallel reader, sized by the same
    // `read_workers`, so it delivers the same batches whatever the count.
    //
    // #305: the geometry column's encoded size over the rows pass 1 reads,
    // so the pass-2 RAM-vs-spill estimate can use this input's actual
    // average geometry weight instead of a one-size-fits-all constant.
    // #717: from the footers, not the Arrow batches, whose buffer capacity
    // depends on how many readers produced them. Being a footer fact, it also
    // prices pass 1's own read-ahead.
    let geom_bytes = ctx.source.selected_column_bytes(row_groups, geom_idx)?;
    let selected_rows = u64::try_from(ctx.source.selected_row_count(row_groups)?).unwrap_or(0);
    let mut read_tuning = pass1_read_tuning(*ctx.budget, options, geom_bytes, selected_rows);
    // #716: pass 1's batches carry only its projection; price them by it.
    read_tuning.footer = footer_price(ctx.source, row_groups, cols.iter().copied())?;

    let t_pass1_fn = Instant::now();
    let pass1_timers = Pass1Timers::default();
    let timers_ref = &pass1_timers;
    let in_flight = resolve_and_log_in_flight_batches("pass 1", options.in_flight_batches, |n| n);
    log::debug!("[profile] pass1 chunk_rows={chunk_rows}");

    // #928: the assignment path, decided before the first row is read.
    let (mut features, mut stream) = pass1_tables(ctx, selected_rows)?;
    // #188/#429 bbox tallies, folded chunk by chunk as the scan produces
    // features (#543 — see `super::convert::BboxTally`).
    let mut bbox_tally = super::convert::BboxTally::default();
    // #384: polygon areas for the tiny-polygon accumulator, when it is on.
    let want_areas = accumulator_requested(options);
    let mut areas: Vec<f32> = Vec::new();
    let mut collect_junctions = wants_pins(options);
    let (mut occ, mut chunk_occ) = (Vec::new(), Vec::new());
    let mut num_rows = 0usize;
    let mut skipped_rows = 0usize;
    let mut point_count = 0usize;
    let mut explicit_keys: Vec<Option<f64>> = Vec::new();
    let mut confidence_keys: Vec<Option<f64>> = Vec::new();
    let mut acc_values: Vec<Vec<Option<f64>>> = vec![Vec::new(); acc_cols.len()];
    // Entry-zoom ladder column values (#364), row-indexed.
    let mut ladder_values: Vec<Option<f64>> = Vec::new();
    // Coalescing (Q3): line rows + geometries, and — for an explicit class
    // ranking — the interned per-row class groups. `feat_pos` holds each
    // line's position in `features` (NOT its row index: skipped-geometry rows
    // make the two diverge). The scratch enforces the #449 memory ceiling as
    // it fills, so an over-ceiling input never pays for a buffer the guard
    // will discard.
    let mut lines = LineScratch::new(options, ctx.budget);
    let mut explicit_groups: Vec<u32> = Vec::new();
    let mut explicit_interner = GroupInterner::default();

    scoped_pipe(
        in_flight,
        // Producer: read batches in order until EOF or the consumer hangs
        // up. A read error propagates (real failure, not a disconnect); a
        // `SendError` means the consumer stopped — a clean `Stop`, per
        // `scoped_pipe`'s contract.
        |tx: &Sender<Pass1ReadMsg>| -> Result<(), ConvertError> {
            ctx.reader.read(
                row_groups,
                Some(&cols),
                read_tuning,
                &mut |batch, _offset, read_dur| {
                    Ok(if tx.send(Pass1ReadMsg { batch, read_dur }).is_err() {
                        ReadFlow::Stop
                    } else {
                        ReadFlow::Continue
                    })
                },
            )
        },
        // Consumer: process batches in read order. Within a batch, the
        // geometry decode + per-row scan/gate fans out over `chunk_rows`-row
        // chunks via rayon (order-preserving `collect`); the order-dependent
        // columnar extraction below stays serial on the full batch, exactly
        // as the pre-#460 loop did.
        |rx: Receiver<Pass1ReadMsg>| -> Result<(), ConvertError> {
            let mut held: Vec<StreamChunk> = Vec::new(); // #928: the previous batch
            for msg in rx.iter() {
                Pass1Timers::add_dur(&timers_ref.read, msg.read_dur);
                let batch = msg.batch;
                let n = batch.num_rows();
                let base = num_rows;
                let schema = batch.schema();
                let gfield = schema.field(gcol_idx).clone();

                let t_filter = Instant::now();
                // Attribute filter (#315): evaluate the predicate over the
                // projected batch once, up front — `eval_expr` is a pure
                // per-row column comparison (no cross-row context), so the
                // mask can be sliced per chunk below.
                let filter_mask: Option<Vec<Option<bool>>> =
                    filter.map(|f| f.eval_mask(&batch, &proj));
                Pass1Timers::add(&timers_ref.scan, t_filter);

                let ranges = chunk_ranges(n, chunk_rows);

                // Sampled once per batch: every chunk of it scans in the same
                // mode, so the merge below can only over-collect by the lines
                // of the batch that crosses the ceiling (the reader already
                // bounds that) before the scratch is released.
                let collect_lines = lines.mode;
                let chunk_results =
                    scan_and_assign(ctx, stream.as_mut(), &mut held, &ranges, |&(start, len)| {
                        // Slice only the geometry column: slicing the batch
                        // would touch every column's offsets for nothing.
                        let gcol = batch.column(gcol_idx).slice(start, len);
                        let mask_slice = filter_mask.as_deref().map(|m| &m[start..start + len]);
                        scan_chunk(
                            ctx,
                            &gfield,
                            gcol.as_ref(),
                            // The chunk's first row, for decode errors only: NOT
                            // an index base (the merge below rebases indices).
                            base + start,
                            mask_slice,
                            ScanCollection {
                                collect_lines,
                                want_areas,
                                junctions: collect_junctions,
                            },
                            timers_ref,
                        )
                    })?;

                // Merge chunks IN ORDER, rebasing every chunk-local index by
                // this chunk's global row/feature offset — never a global
                // base handed into `scan_chunk` itself (H4: a skipped row
                // must still advance the row index exactly as the serial
                // loop advanced it, so every row-keyed table stays aligned).
                let kept_row = merge_pass1_chunks(
                    chunk_results,
                    &ranges,
                    base,
                    Pass1Accum {
                        features: &mut features,
                        tally: &mut bbox_tally,
                        areas: &mut areas,
                        lines: &mut lines,
                        point_count: &mut point_count,
                        skipped_rows: &mut skipped_rows,
                        junctions: &mut chunk_occ,
                        stream: stream.is_some().then_some(&mut held),
                    },
                )?;
                if collect_lines == LineCollect::Collect && lines.mode != LineCollect::Collect {
                    release_coalesce_groups(
                        &mut plan,
                        &mut explicit_groups,
                        &mut explicit_interner,
                    );
                }
                num_rows += n;
                collect_junctions &= absorb_junctions(ctx, &features, &mut occ, &mut chunk_occ);

                let t_keys = Instant::now();
                extract_pass1_batch_keys(
                    &batch,
                    &proj,
                    &mut plan,
                    // Groups are only read off the collected scratch, so they
                    // stop with it — and are freed at the trip
                    // (`release_coalesce_groups`); a released scratch yields
                    // `None`, so nothing ever indexes them afterwards.
                    lines.mode == LineCollect::Collect,
                    ladder_col,
                    &kept_row,
                    Pass1Keys {
                        explicit_keys: &mut explicit_keys,
                        confidence_keys: &mut confidence_keys,
                        explicit_interner: &mut explicit_interner,
                        explicit_groups: &mut explicit_groups,
                        acc_cols,
                        acc_values: &mut acc_values,
                        ladder_values: &mut ladder_values,
                        category: category.as_mut(),
                        budget: (ctx.budget, features.allocated_bytes()),
                        retain_keys: stream.is_none(),
                    },
                )?;
                Pass1Timers::add(&timers_ref.keys, t_keys);
            }
            push_held(stream.as_mut(), &held, ctx)
        },
    )?;

    let t_assemble = Instant::now();
    let (keys, provenance, all_groups) = resolve_ranking_tier(
        plan,
        explicit_keys,
        confidence_keys,
        explicit_groups,
        lines.mode == LineCollect::Collect,
        stream
            .as_ref()
            .map_or(features.len(), StreamAssigner::features),
        point_count,
    );

    if let Some(keys) = keys.filter(|_| stream.is_none()) {
        // Keys are extracted per ROW (including skipped-geometry rows), so
        // they are looked up by each feature's row index, not zipped
        // positionally.
        debug_assert_eq!(keys.len(), num_rows);
        for pos in 0..features.len() {
            let row = features.indices()[pos];
            features.set_sort_key(pos, keys[row]);
        }
    }

    let entry_zoom = apply_entry_levels(
        options,
        &ladder_values,
        num_rows,
        &mut features,
        diagnostics,
    )?;

    // Coalescing scratch (Q3): line sort keys + per-line groups. `rows` and
    // `groups` are row-indexed; sort keys live on the features. `None` when
    // coalescing is off OR the #449 ceiling tripped — the tally travels on
    // in `line_tally`, so the guard still logs the exact totals downstream.
    let line_tally = (lines.lines, lines.bytes);
    let coalesce = lines.finish(&features, all_groups);
    let junctions = JunctionNodes::from_occurrences(occ);
    Pass1Timers::add(&pass1_timers.assemble, t_assemble);

    pass1_timers.log_pass1_summary(t_pass1_fn.elapsed().as_secs_f64(), num_rows);

    Ok(Pass1Output {
        features,
        bbox_tally,
        areas,
        junctions,
        provenance,
        entry_zoom,
        acc_values,
        categories: category,
        coalesce,
        line_tally,
        num_rows,
        skipped_rows,
        geom_bytes,
        pass1_stage_secs: pass1_timers.stage_secs(),
        stream,
    })
}

/// Pass 1's feature table and streamed assigner (#928): exactly one of them
/// fills, as the preflight decided ([`Pass1Ctx::assign`]).
fn pass1_tables(
    ctx: &Pass1Ctx<'_>,
    selected_rows: u64,
) -> Result<(FeatureTable, Option<StreamAssigner>), ConvertError> {
    let mut features = FeatureTable::new();
    let stream = stream_assigner(ctx, selected_rows)?;
    // #543 review: pre-size the feature table when its final length is known
    // from the footers — i.e. no per-feature `--bbox`/`--filter` can drop
    // rows (only null/unusable geometries, a small overshoot). Growing by
    // `push` instead costs a transient ~2× the table at the last doubling
    // (realloc = alloc + copy + free under mimalloc): 128 GiB at 1.58B rows.
    // `try_reserve_exact` so an absurd size falls back to growth instead of
    // aborting. Capacity only — output is unchanged.
    if stream.is_none()
        && ctx.bbox_query.is_none()
        && ctx.bound_filter.is_none()
        && ctx.mask.is_none()
    {
        let _ = features.try_reserve_exact(usize::try_from(selected_rows).unwrap_or(0));
    }
    Ok((features, stream))
}

/// #928: the streamed assigner when the preflight chose the streamed path
/// ([`AssignPath::decide`]); `None` keeps the table path. Logs the path
/// taken, once.
fn stream_assigner(ctx: &Pass1Ctx<'_>, rows: u64) -> Result<Option<StreamAssigner>, ConvertError> {
    use super::assign_stream as sa;
    let (kinds, spans, bytes_per_row, map_bytes) = match ctx.assign {
        AssignPath::Table(reason) => {
            sa::record_path(false);
            log::info!("[assign] level assignment path: table ({reason})");
            return Ok(None);
        }
        AssignPath::Streamed {
            kinds,
            spans,
            bytes_per_row,
            map_bytes,
            ..
        } => (*kinds, spans, *bytes_per_row, *map_bytes),
    };
    let options = ctx.config.options();
    let level_specs = options.levels.resolve(options.gsd_base)?;
    let level_reprs = super::convert::level_representations(&level_specs, &options.representation);
    sa::record_path(true);
    log::info!(
        "[assign] level assignment path: streamed ({kinds:?}, {} level(s), priced at {bytes_per_row} B/row)",
        level_specs.len()
    );
    let mut assigner = StreamAssigner::new(
        kinds,
        options,
        &level_specs,
        &level_reprs,
        (usize::try_from(rows).unwrap_or(0), spans),
    );
    assigner.watch_estimate(map_bytes, ctx.source.root_path(), ctx.source.parts().len());
    let bounded = spans.iter().filter(|s| s.bounds.is_some()).count();
    if assigner.evicts() {
        log::info!(
            "[assign] streamed assignment eviction: on ({} row group(s), {bounded} with usable \
             bounds)",
            spans.len()
        );
    } else {
        log::info!(
            "[assign] streamed assignment eviction: off ({} row group(s), {bounded} with usable \
             bounds): the tiny-polygon patch maps stay resident to the end of pass 1. Write the \
             input with `gpio add bbox --force <input> <output>` so every row group has footer \
             bounds",
            spans.len()
        );
    }
    Ok(Some(assigner))
}

/// #928: the path [`AssignPath::decide`] picks for this input, from the
/// footers and options alone. `None` rows (`--plan`) never run pass 1.
fn decide_assign_path(
    source: &ConvertSource,
    descriptor: &ResolvedSchema,
    options: &ConvertOptions,
    acc_cols: &[usize],
    (selected, rows): (Option<&RowGroupSelection>, u64),
) -> Result<AssignPath, ConvertError> {
    use super::assign_stream as sa;
    let level_specs = options.levels.resolve(options.gsd_base)?;
    let level_reprs = super::convert::level_representations(&level_specs, &options.representation);
    // The level thinning counts from never contests a cell or accumulates.
    let base = options.thinning_level(&level_specs);
    let declared = sa::declared_kinds(
        source
            .resolved_schemas()?
            .into_iter()
            .map(ResolvedSchema::declared_geometry_types),
    );
    let gate = sa::StreamGate {
        options,
        declared,
        size_fallback_ranking: matches!(
            build_rank_plan(descriptor, options)?,
            RankPlan::SizeFallback
        ),
        accumulate_columns: !acc_cols.is_empty(),
        shared_nodes: wants_pins(options),
        level_reprs: &level_reprs,
        line_widths: level_specs[..base]
            .iter()
            .map(|(g, _)| *g * options.assign.line_thinning)
            .collect(),
        patch_widths: accumulate_levels(options, &level_specs, &level_reprs)
            .iter()
            .take(base)
            .filter_map(|l| super::accumulate::LevelAccumulator::<u32>::new(l).patch_width())
            .collect(),
        bounded_profile: options.profile == super::level::MemoryProfile::Bounded,
    };
    Ok(AssignPath::decide(
        &gate,
        rows,
        stream_group_spans(source, selected)?,
    ))
}

/// #928: the read stream's row groups, in read order, with the footer
/// bounds the eviction may trust: none for a reprojected part (its bounds
/// are a transformed box, not a hull) or for wrapped bounds.
fn stream_group_spans(
    source: &ConvertSource,
    selected: Option<&RowGroupSelection>,
) -> Result<Vec<super::assign_stream::GroupSpan>, ConvertError> {
    let counts = source.part_row_group_row_counts()?;
    let schemas = source.resolved_schemas()?;
    let mut spans = Vec::new();
    for (part, rows) in counts.iter().enumerate() {
        let all: Vec<usize>;
        let groups = match selected {
            Some(sel) => &sel.parts()[part],
            None => {
                all = (0..rows.len()).collect();
                &all
            }
        };
        let schema = schemas[part];
        for &rg in groups {
            let bounds = schema
                .mercator_bounds(rg)
                .filter(|b| !schema.reprojects() && b.xmin <= b.xmax)
                .map(|b| [b.xmin, b.ymin, b.xmax, b.ymax]);
            spans.push(super::assign_stream::GroupSpan {
                rows: usize::try_from(rows[rg]).unwrap_or(0),
                bounds,
            });
        }
    }
    Ok(spans)
}

// ============================================================================
// Pass 2: per-level streaming filter → simplify → write
// ============================================================================

/// Pass-2 [profile] counters: wall-time accumulators per stage (stored as
/// nanoseconds), plus two cascade-fold step counters (#499) that piggyback on
/// the same shared-atomics lifecycle rather than nanosecond timings. Atomic so
/// the pipelined engine ([`super::pipeline`]) can share one set across the
/// parallel per-level processing of a batch; the serial
/// [`write_level_streaming`] path uses it single-threaded.
#[derive(Default)]
#[expect(
    clippy::disallowed_types,
    reason = "#779: per-run profiling counters shared by scoped worker threads"
)]
pub(super) struct Pass2Timers {
    /// Parquet read + Arrow decode of the raw batch (`reader.next()`).
    ///
    /// Core-seconds, not wall: with `--read-workers > 1` this accumulates on
    /// the reader worker threads (#494) and can exceed the pass's wall time —
    /// that is the point, since it is what the parallel read overlaps. The
    /// in-order merge's own cost (the `concat_batches` splice at a worker
    /// seam, and the time the merge spends parked on `recv`) is deliberately
    /// NOT counted here: the splice is charged to nobody, and counting the
    /// `recv` wait would double-count time the workers are already reporting.
    pub(super) read: atomic::AtomicU64,
    /// Winner selection + geometry take/decode to `geo::Geometry`.
    pub(super) decode: atomic::AtomicU64,
    /// Simplification (or verbatim vertex counting at the canonical level).
    pub(super) simplify: atomic::AtomicU64,
    /// Output batch assembly (`build_level_batch`).
    pub(super) build: atomic::AtomicU64,
    /// Draining a level's sink into `writer.write_level` (the serial parquet
    /// append). Previously invisible: it runs after the read loop finishes,
    /// one level at a time.
    drain: atomic::AtomicU64,
    /// The bounded-profile Arrow IPC spill write: encode + write on the
    /// per-level spill-writer thread (#494), folded in when that thread is
    /// joined (`SpillState::into_reader`), not as batches are pushed. So it is
    /// core-seconds off the consumer's critical path — it no longer runs in
    /// `SpillState::push` and no longer runs on the consumer thread.
    spill_write: atomic::AtomicU64,
    /// #810: the streamed finest level's writer thread, busy rather than
    /// waiting on the producer: its wall minus its `recv` waits. Emitted as
    /// `pass2.writer_busy_secs`.
    pub(super) writer_busy: atomic::AtomicU64,
    /// Cascade-fold steps ([`process_batch_cascade`], #499) that reused
    /// (`Arc::clone`) the previous step's geometry because simplification
    /// removed nothing, instead of retaining a fresh allocation. Wired into
    /// the `TYLERTOO_PROFILE_JSON` dump (`pass2.identical_steps`) so a run
    /// quantifies its own share-vs-clone ratio.
    cascade_steps_shared: atomic::AtomicU64,
    /// Total cascade-fold `Keep` steps evaluated ([`process_batch_cascade`]);
    /// the denominator for `cascade_steps_shared`.
    cascade_steps_total: atomic::AtomicU64,
    /// Input batches the pass-2 consumers took through
    /// [`for_each_window`](super::pipe::for_each_window) (#494), summed over
    /// the buffered engine and the streamed finest level (each reads the
    /// input once, so a two-read run counts every batch twice).
    window_batches: atomic::AtomicU64,
    /// Windows those batches were processed in; `window_batches / windows` is
    /// the mean number of batches processed concurrently.
    windows: atomic::AtomicU64,
    /// The widest window either consumer ran. Stuck at 1 means pass 2 was
    /// reader-bound: the window never had a second batch queued to take.
    max_window: atomic::AtomicU64,
}

/// Pass-2 engine stage wall-time split, in seconds — [`Pass2Timers`]
/// snapshotted for callers outside this module ([profile] JSON dump).
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct Pass2StageSecs {
    pub(super) read: f64,
    pub(super) decode: f64,
    pub(super) simplify: f64,
    pub(super) build: f64,
    pub(super) drain: f64,
    pub(super) spill_write: f64,
    pub(super) writer_busy: f64,
}

impl Pass2StageSecs {
    /// #810: the stages' core-seconds, the share of pass 2's CPU they
    /// explain. The writer runs on its own thread, so it adds.
    fn core_secs(&self) -> f64 {
        self.read
            + self.decode
            + self.simplify
            + self.build
            + self.drain
            + self.spill_write
            + self.writer_busy
    }
}

#[expect(
    clippy::disallowed_types,
    reason = "#779: per-run profiling counters shared by scoped worker threads"
)]
impl Pass2Timers {
    pub(super) fn add(cell: &atomic::AtomicU64, start: Instant) {
        add_nanos(cell, start.elapsed());
    }
    /// Add a pre-measured duration (used by the reader thread for read time).
    pub(super) fn add_dur(cell: &atomic::AtomicU64, dur: Duration) {
        add_nanos(cell, dur);
    }
    fn secs(cell: &atomic::AtomicU64) -> f64 {
        nanos_secs(cell)
    }
    pub(super) fn read_cell(&self) -> &atomic::AtomicU64 {
        &self.read
    }
    pub(super) fn drain_cell(&self) -> &atomic::AtomicU64 {
        &self.drain
    }
    pub(super) fn spill_write_cell(&self) -> &atomic::AtomicU64 {
        &self.spill_write
    }
    /// Record a batch's worth of cascade-fold `Keep` steps (#499): `shared`
    /// reused the previous step's `Arc<Geometry>` because simplification
    /// removed nothing; `total` is every `Keep` step evaluated. Called once
    /// per batch from [`process_batch_cascade`] (after summing across that
    /// batch's parallel per-feature folds), not once per step, to keep the
    /// atomics off the hot per-feature path.
    pub(super) fn record_cascade_steps(&self, shared: u64, total: u64) {
        self.cascade_steps_shared
            .fetch_add(shared, Ordering::Relaxed);
        self.cascade_steps_total.fetch_add(total, Ordering::Relaxed);
    }
    /// Record one consumer's [`WindowStats`] (#494).
    pub(super) fn record_windows(&self, stats: WindowStats) {
        self.window_batches
            .fetch_add(stats.items, Ordering::Relaxed);
        self.windows.fetch_add(stats.windows, Ordering::Relaxed);
        self.max_window
            .fetch_max(stats.max_window, Ordering::Relaxed);
    }
    /// Snapshot the window counters (`TYLERTOO_PROFILE_JSON`'s
    /// `pass2.windows`).
    pub(super) fn window_stats(&self) -> WindowStats {
        WindowStats {
            items: self.window_batches.load(Ordering::Relaxed),
            windows: self.windows.load(Ordering::Relaxed),
            max_window: self.max_window.load(Ordering::Relaxed),
        }
    }
    /// Snapshot `(shared, total)` cascade-fold step counts (#499,
    /// `TYLERTOO_PROFILE_JSON`'s `pass2.identical_steps`).
    pub(super) fn cascade_step_counts(&self) -> (u64, u64) {
        (
            self.cascade_steps_shared.load(Ordering::Relaxed),
            self.cascade_steps_total.load(Ordering::Relaxed),
        )
    }
    /// Fold this timer set's per-stage totals into `other` (adds, never
    /// overwrites). Used to combine the finest level's own
    /// [`write_level_streaming`] timers into the pipelined engine's
    /// accumulator ([profile] / `TYLERTOO_PROFILE_JSON`, #517 S1) — without
    /// this, `pass2.stage_secs` in the dump omitted the finest — and largest
    /// — level entirely, while `pass2.rows` and `phase_walls.pass2` already
    /// included it.
    pub(super) fn fold_into(&self, other: &Pass2Timers) {
        other
            .read
            .fetch_add(self.read.load(Ordering::Relaxed), Ordering::Relaxed);
        other
            .decode
            .fetch_add(self.decode.load(Ordering::Relaxed), Ordering::Relaxed);
        other
            .simplify
            .fetch_add(self.simplify.load(Ordering::Relaxed), Ordering::Relaxed);
        other
            .build
            .fetch_add(self.build.load(Ordering::Relaxed), Ordering::Relaxed);
        other
            .drain
            .fetch_add(self.drain.load(Ordering::Relaxed), Ordering::Relaxed);
        other
            .spill_write
            .fetch_add(self.spill_write.load(Ordering::Relaxed), Ordering::Relaxed);
        other
            .writer_busy
            .fetch_add(self.writer_busy.load(Ordering::Relaxed), Ordering::Relaxed);
        other.cascade_steps_shared.fetch_add(
            self.cascade_steps_shared.load(Ordering::Relaxed),
            Ordering::Relaxed,
        );
        other.cascade_steps_total.fetch_add(
            self.cascade_steps_total.load(Ordering::Relaxed),
            Ordering::Relaxed,
        );
        other.record_windows(self.window_stats());
    }
    pub(super) fn stage_secs(&self) -> Pass2StageSecs {
        Pass2StageSecs {
            read: Self::secs(&self.read),
            decode: Self::secs(&self.decode),
            simplify: Self::secs(&self.simplify),
            build: Self::secs(&self.build),
            drain: Self::secs(&self.drain),
            spill_write: Self::secs(&self.spill_write),
            writer_busy: Self::secs(&self.writer_busy),
        }
    }
    /// Emit the aggregated per-stage breakdown ([profile] logging) for the
    /// pipelined engine, where stages interleave across levels so a per-level
    /// split is not meaningful.
    pub(super) fn log_engine_summary(&self, total_secs: f64, rows: usize) {
        let s = self.stage_secs();
        log::debug!(
            "[profile] pass2 engine ({rows} rows): wall={total_secs:.2}s \
             read={:.2}s decode={:.2}s simplify={:.2}s build={:.2}s \
             drain={:.2}s spill_write={:.2}s (stage sums are core-seconds, \
             overlap wall)",
            s.read,
            s.decode,
            s.simplify,
            s.build,
            s.drain,
            s.spill_write,
        );
    }
}

/// Immutable context for one level's pass-2 stream.
pub(super) struct LevelStreamCtx<'a> {
    pub(super) diagnostics: &'a crate::diagnostics::Diagnostics,
    source_schema: &'a Schema,
    /// `source_schema` + trailing `point_count` when clustering, otherwise
    /// identical (the schema [`apply_cluster_columns`] produces).
    cluster_schema: &'a Schema,
    /// Final writer schema: `cluster_schema` + trailing `coalesced_count`
    /// when coalescing, otherwise identical.
    out_schema: &'a Schema,
    non_geom_cols: &'a [usize],
    geom_idx: usize,
    /// Winner table: per input row, its coarsest level.
    min_levels: &'a [u8],
    /// Level index in the *resolved* plan (membership is tested against this,
    /// not the emitted/renumbered index).
    orig_level: u8,
    duplicating: bool,
    verbatim: bool,
    gsd_m: f64,
    /// The level's recorded zoom (`None` for a `--gsd` plan): fixes the tile
    /// unit the placeholder square is floored at (#407).
    zoom: Option<u8>,
    /// Zoom-band representation (#317 / #279): how this level renders
    /// polygonal features (full geometry, representative points, or
    /// dithered placeholder squares for the below-tolerance ones).
    repr: Representation,
    crs: Crs,
    simplify: &'a SimplifyOptions,
    /// Clustering (Q4): append `point_count` + rewrite accumulate columns.
    cluster_enabled: bool,
    /// This level's cluster table; `None` at the canonical level (singletons)
    /// or when clustering is off.
    cluster_table: Option<&'a std::collections::HashMap<usize, ClusterEntry>>,
    /// Schema indices of the accumulate columns.
    acc_cols: &'a [usize],
    /// Schema index of the `--cluster-categories` column (#827).
    category_col: Option<usize>,
    /// Coalescing (Q3): append `coalesced_count` at every level.
    coalesce_enabled: bool,
    /// Per-row geometry kinds (line rows bypass the winner table at
    /// coalesced levels); `Some` iff coalescing is enabled.
    kinds: Option<&'a [FeatureKind]>,
    /// This level's chain table (rep row → merged simplified geometry +
    /// member count); `None` at verbatim levels or when coalescing is
    /// off/guard-skipped.
    coalesce_table: Option<&'a CoalesceTable>,
    /// Cascading simplification (#218): fine→coarse step chain ending at
    /// this level (`[step_finest-1, …, step_this]`), fed to
    /// [`simplify_cascade`]. Only this level's step with the cascade off;
    /// empty at a verbatim level.
    cascade_chain: &'a [CascadeStep],
    /// Tiny-polygon accumulator carriers at this level (#384): sorted row
    /// indices of polygons that are NOT members (`min_level > orig_level`)
    /// but are emitted as a placeholder square standing in for the dropped
    /// area around them. Empty unless the accumulator applies.
    carriers: &'a CarrierRows,
    /// #802: the dataset's junction pins, kept by every simplification.
    pins: Option<&'a JunctionNodes>,
}

impl LevelStreamCtx<'_> {
    /// Is row `g` emitted at this level: a winner-table member, or a
    /// tiny-polygon carrier (#384)?
    #[inline]
    fn is_member(&self, g: usize) -> bool {
        let ml = self.min_levels[g];
        if self.duplicating {
            ml <= self.orig_level || self.carriers.contains(g)
        } else {
            ml == self.orig_level
        }
    }

    /// Is row `g` emitted here? At a coalesced level line rows bypass the
    /// winner table: only surviving chain reps are emitted (with merged
    /// geometry).
    #[inline]
    fn selects(&self, g: usize) -> bool {
        if let Some(table) = self.coalesce_table {
            if self.kinds.expect("kinds present when coalescing")[g] == FeatureKind::Line {
                return table.contains_key(&g);
            }
        }
        self.is_member(g)
    }

    /// Is row `g` a carrier here (emitted as a square, not as itself)?
    #[inline]
    fn is_carrier_row(&self, g: usize) -> bool {
        self.duplicating && self.min_levels[g] > self.orig_level && self.carriers.contains(g)
    }
}

impl LevelStreamCtx<'_> {
    /// Whether the pipelined engine should process batches through the
    /// cascade fan-out ([`process_batch_cascade`], #218): duplicating mode
    /// with cascading enabled. Uniform across a conversion's level set.
    pub(super) fn is_cascading_duplicating(&self) -> bool {
        self.duplicating && self.simplify.cascade
    }
}

/// Depth cap on [`write_level_streaming`]'s output channel (processed batches
/// waiting for the writer). The window already holds its finished outputs in
/// hand while it sends them, so a channel a full window deep would double
/// them. Measured on FTW Ukraine z0–13 under `bounded` (#494, auto depth 16,
/// window 8): a window-deep channel and a depth of 2 took the same wall time,
/// and depth 2 had about 4% lower peak RSS. Depth 1 also saved memory but was
/// about 0.6% slower, because the writer sometimes waited for the next batch.
const STREAMED_OUTPUT_DEPTH: usize = 2;

/// Stream one level from the input file into the writer. Returns the writer
/// outcome (a level whose every candidate collapses during simplification is
/// skipped, #211), `(rows_written, vertex_count)`, plus this level's own
/// [`Pass2Timers`] (#517 S1) — the caller folds it into the shared
/// `TYLERTOO_PROFILE_JSON` accumulator, since the finest level streamed here
/// never otherwise reaches `run_pass2_buffered`'s returned timers.
fn write_level_streaming(
    writer: &mut OverviewWriter<File>,
    level_idx: usize,
    hint: usize,
    inputs: StreamRead<'_>,
    ctx: &LevelStreamCtx<'_>,
) -> Result<(LevelWriteOutcome, usize, usize, Pass2Timers), ConvertError> {
    let StreamRead {
        source,
        read_tuning,
        in_flight,
        window,
        row_groups,
    } = inputs;
    let rows = Cell::new(0usize);
    let vertices = Cell::new(0usize);
    // Writer-thread time spent blocked waiting on the producer; the writer's
    // own busy time is `total - recv_wait` ([profile] logging).
    let recv_wait_ns = Cell::new(0u64);
    // Owned here (returned to the caller at the end); `timers` below is a `&`
    // to it, shared into the producer closure and used for the per-level
    // debug line — NLL ends that borrow before the move on return.
    let level_timers = Pass2Timers::default();
    let timers = &level_timers;

    let t_level = Instant::now();

    // One processed output batch handed from the producer to the writer.
    struct Processed {
        batch: RecordBatch,
        verts: usize,
    }

    // Overlap read, process and write as three stages (#264 put the writer
    // on its own stage, extending the #213 pipeline discipline to the
    // streamed finest level; #494 split read from process). A reader thread
    // reads input batches in order; the producer thread drains them in
    // windows of up to `window` batches, runs `process_level_batch` (member
    // selection + geometry decode + simplify + assemble) on every batch of a
    // window concurrently, and pushes the finished output batches over a
    // bounded channel in read order; the writer drains it on this thread.
    // Batches stay in read order (FIFO channels, single producers, and
    // `for_each_window` emits in receive order), so output — and therefore
    // row-group boundaries — are byte-identical to a serial build.
    //
    // Before the window this stage took one batch at a time, so on the
    // verbatim canonical level the per-batch decode and assemble — serial
    // within a batch — ran on one thread for the whole level (#494: "even
    // verbatim's 15k rows/s is single-pipeline-bound").
    //
    // `in_flight` is split between the read-ahead channel and the window
    // (`split_in_flight`), so about `in_flight` input batches are resident
    // here. Before #494 this level held one: its single stage read a batch
    // and processed it in place, and `in_flight` was the depth of the output
    // channel. A window's finished outputs now also wait in hand while they
    // are sent, so the output channel is kept shallow (at most
    // `STREAMED_OUTPUT_DEPTH`) rather than a window deep: the writer only
    // needs the next batch queued behind the one it is writing. That is
    // still more resident than before at the auto depth, the streamed
    // level's share of the window's unpriced memory cost (#716).
    //
    // `timers` (bound above as `&level_timers`) is shared by reference into
    // the producer threads: a `&Pass2Timers` is `Copy`, so the closures copy
    // the borrow and leave `level_timers` owned here for the post-scope read
    // and the return value below.
    let (read_depth, _) = split_in_flight(in_flight);
    let process =
        |(batch, offset): &(RecordBatch, usize)| process_level_batch(batch, *offset, ctx, timers);
    // Capture the caller's pool before entering the standard helper thread.
    // in_place_scope keeps the writer here even for a plain-thread caller.
    let outcome = rayon::in_place_scope(|scope| {
        scoped_pipe(
            window.min(STREAMED_OUTPUT_DEPTH),
            // Producer: read + process, in order, until EOF or the writer
            // hangs up. Its first stream/processing error goes to the writer in
            // order, so the level ends unwritten.
            // Everything the closure touches (`source`, `ctx`, `&timers`,
            // `row_groups`, the `usize`s) is `Copy`, so the outer bindings —
            // notably `timers`, read back afterwards — stay valid.
            |tx: &Sender<Result<Processed, ConvertError>>| -> Result<(), ConvertError> {
                let produced = scoped_pipe(
                    read_depth,
                    // Reader: the raw input batches, in order.
                    |read_tx: &Sender<(RecordBatch, usize)>| -> Result<(), ConvertError> {
                        // Heartbeat (#242): the finest level re-streams the whole
                        // input; keep the operator informed on planet-scale files
                        // (quiet on small ones).
                        let mut last_progress = Instant::now();
                        // Regional extract (#102): read the same per-part
                        // bbox-selected row groups as pass 1, so the winner
                        // tables' global row indices line up. One reader, or
                        // several merged back into the identical batch sequence
                        // (#494) — `read_tuning` decides, and the decision never
                        // reaches the output.
                        source.read_with_input_rows(
                            row_groups,
                            read_tuning,
                            &mut |batch, offset, read_dur| {
                                if last_progress.elapsed().as_secs() >= 10 {
                                    last_progress = Instant::now();
                                    log::info!(
                                        "[convert] level {level_idx}: {offset} input row(s) scanned"
                                    );
                                }
                                Pass2Timers::add_dur(&timers.read, read_dur);
                                // Processor gone (it, or the writer behind it,
                                // stopped): stop; its error is reported by the
                                // caller.
                                Ok(if read_tx.send((batch, offset)).is_err() {
                                    ReadFlow::Stop
                                } else {
                                    ReadFlow::Continue
                                })
                            },
                        )
                    },
                    // Processor: a window of batches at a time, emitted in order.
                    |read_rx: Receiver<(RecordBatch, usize)>| -> Result<(), ConvertError> {
                        let stats = for_each_window_on_pool(
                            scope,
                            &read_rx,
                            window,
                            &process,
                            |_, out| match out {
                                // No members of this level in the batch.
                                None => Ok(ReadFlow::Continue),
                                // Writer gone (it errored and dropped the
                                // receiver): stop; the writer's error is reported
                                // by the caller.
                                Some((batch, verts)) => {
                                    Ok(if tx.send(Ok(Processed { batch, verts })).is_err() {
                                        ReadFlow::Stop
                                    } else {
                                        ReadFlow::Continue
                                    })
                                }
                            },
                        )?;
                        timers.record_windows(stats);
                        Ok(())
                    },
                );
                if let Err(e) = produced {
                    // The writer is gone when this fails; its error is reported.
                    let _ = tx.send(Err(e));
                }
                Ok(())
            },
            // Writer (this thread): drain processed batches in order. Dropping
            // the producer's sender (EOF, error, or writer-gone) fuses `recv`;
            // `scoped_pipe` owns the mirror-image guarantee that this receiver is
            // dropped before the producer is joined (#362). The producer's
            // windows run on the caller's pool, so a pool worker waiting here helps
            // run them (`tests/rayon_global_pool_reentry.rs`).
            |rx: Receiver<Result<Processed, ConvertError>>| -> Result<LevelWriteOutcome, ConvertError> {
                let batches = std::iter::from_fn(|| {
                    let t_wait = Instant::now();
                    let msg = recv_in_pool(&rx).ok();
                    recv_wait_ns.set(recv_wait_ns.get() + t_wait.elapsed().as_nanos() as u64);
                    Some(msg?.map(|msg| {
                        rows.set(rows.get() + msg.batch.num_rows());
                        vertices.set(vertices.get() + msg.verts);
                        msg.batch
                    }))
                });
                writer.write_level_from(level_idx, Some(hint), batches)
            },
        )
    })?;
    let total = t_level.elapsed().as_secs_f64();
    let read_s = Pass2Timers::secs(&timers.read);
    let decode_s = Pass2Timers::secs(&timers.decode);
    let simplify_s = Pass2Timers::secs(&timers.simplify);
    let build_s = Pass2Timers::secs(&timers.build);
    // Read/decode/simplify/build run on the producer thread and overlap the
    // writer (#264), so these stage sums are core-seconds that overlap the
    // `total` wall time — the writer's own cost is roughly
    // `total - max(producer stages)`, not `total - sum`.
    let writer_busy = total - Duration::from_nanos(recv_wait_ns.get()).as_secs_f64();
    Pass2Timers::add_dur(
        &timers.writer_busy,
        Duration::from_secs_f64(writer_busy.max(0.0)),
    );
    log::debug!(
        "[profile] level {} ({}, {} rows): total={:.2}s read={:.2}s decode={:.2}s \
         simplify={:.2}s build={:.2}s writer_busy={:.2}s (read/decode/simplify/build \
         overlap the writer)",
        level_idx,
        if ctx.verbatim { "verbatim" } else { "simplify" },
        rows.get(),
        total,
        read_s,
        decode_s,
        simplify_s,
        build_s,
        writer_busy,
    );
    Ok((outcome, rows.get(), vertices.get(), level_timers))
}

/// Decode a batch's selected rows in order, in Web Mercator meters (#870),
/// for either pass-2 execution mode.
pub(super) fn decode_selected_geometries(
    batch: &RecordBatch,
    selected: &[usize],
    (geom_idx, crs): (usize, Crs),
    diagnostics: &crate::diagnostics::Diagnostics,
) -> Result<Vec<Geometry<f64>>, ConvertError> {
    let mut geoms = Vec::with_capacity(selected.len());
    if !selected.is_empty() {
        let take_idx = UInt32Array::from(selected.iter().map(|&i| i as u32).collect::<Vec<_>>());
        let geom_taken = take(batch.column(geom_idx).as_ref(), &take_idx, None)?;
        let schema = batch.schema();
        let garr = from_arrow_array(geom_taken.as_ref(), schema.field(geom_idx))
            .map_err(|e| crate::GeoParquetReadError::decode("geometry decode", e))?;
        extract_geometries_from_array(garr.as_ref(), &mut geoms, diagnostics)?;
    }
    // The batch keeps the source geometry; only the decoded copy is projected.
    Ok(geoms
        .into_iter()
        .map(|g| crs.geometry_to_mercator(g))
        .collect())
}

/// Process one input batch for one level: select the level's members from the
/// winner table, decode only their geometries, simplify (unless verbatim), and
/// assemble the output batch. Returns `None` when no member row survives.
pub(super) fn process_level_batch(
    batch: &RecordBatch,
    row_offset: usize,
    ctx: &LevelStreamCtx<'_>,
    timers: &Pass2Timers,
) -> Result<Option<(RecordBatch, usize)>, ConvertError> {
    let n = batch.num_rows();
    let t_decode = Instant::now();
    let selected: Vec<usize> = (0..n).filter(|&i| ctx.selects(row_offset + i)).collect();
    if selected.is_empty() {
        return Ok(None);
    }

    // Decode only the selected rows' geometries (take → decode, not
    // decode-all → filter).
    let geoms =
        decode_selected_geometries(batch, &selected, (ctx.geom_idx, ctx.crs), ctx.diagnostics)?;
    Pass2Timers::add(&timers.decode, t_decode);

    let t_simplify = Instant::now();
    let mut kept_idx: Vec<usize> = Vec::with_capacity(selected.len());
    let mut verts = 0usize;

    let kept_geoms: Vec<Geometry<f64>> = if ctx.verbatim {
        for (g, &i) in geoms.iter().zip(&selected) {
            verts += count_vertices(g);
            kept_idx.push(i);
        }
        geoms
    } else {
        // Simplification is >95% of pass-2 wall time (H3(c) profile) and
        // embarrassingly parallel per feature. `par_iter().map().collect()`
        // preserves within-batch order, so the output stays byte-identical to
        // the serial path, and memory stays bounded by one read batch. The
        // callers (the pass-2 engine and `write_level_streaming`) hand the
        // result to a writer that parallelizes its own encode (#296, #304).
        // Chain reps substitute their merged, already-simplified geometry
        // (simplified once in `build_level_coalesce_table_and_hint`, identically to
        // the in-memory path).
        //
        // Cascading (#218): a non-empty `cascade_chain` folds canonical
        // geometry fine→coarse down to this level. This per-level recompute
        // is O(levels) per feature — it exists for the Serial reference
        // engine; the pipelined engine shares fold prefixes across levels
        // via `process_batch_cascade` and computes identical results.
        let simplified: Vec<Simplified> = geoms
            .par_iter()
            .zip(&selected)
            .map(|(g, &i)| {
                if let Some(merged) = ctx
                    .coalesce_table
                    .and_then(|t| take_chain_geometry(t, row_offset + i))
                {
                    Simplified::Keep(merged)
                } else if ctx.is_carrier_row(row_offset + i) {
                    // #384: a carrier stands in for its neighbourhood's
                    // dropped area as one placeholder square.
                    carrier_square(g, ctx.gsd_m, ctx.zoom)
                        .map_or(Simplified::Dropped, Simplified::Keep)
                } else {
                    simplify_cascade_pinned(
                        g,
                        ctx.cascade_chain,
                        ctx.simplify,
                        ctx.diagnostics,
                        ctx.pins,
                    )
                }
            })
            .collect();
        let mut out = Vec::with_capacity(selected.len());
        for (s, &i) in simplified.into_iter().zip(&selected) {
            match s {
                Simplified::Keep(s) => {
                    verts += count_vertices(&s);
                    kept_idx.push(i);
                    out.push(s);
                }
                Simplified::Dropped => {}
            }
        }
        if out.is_empty() {
            Pass2Timers::add(&timers.simplify, t_simplify);
            return Ok(None);
        }
        out
    };
    Pass2Timers::add(&timers.simplify, t_simplify);

    let t_build = Instant::now();
    let out_batch = assemble_level_batch(batch, row_offset, ctx, &kept_idx, &kept_geoms)?;
    Pass2Timers::add(&timers.build, t_build);
    Ok(Some((out_batch, verts)))
}

/// Assemble one level's output batch from kept row indices + geometries:
/// project source columns, splice the geometry column, then append
/// cluster / coalesced-count columns. Shared by [`process_level_batch`] and
/// [`process_batch_cascade`].
///
/// `kept_geoms` is borrowed and generic over `Borrow<Geometry<f64>>` (#499):
/// [`process_batch_cascade`] shares one allocation across every ladder level
/// whose step removed nothing and so passes `&[Arc<Geometry<f64>>]`, while
/// [`process_level_batch`] owns its geometries outright and passes
/// `&[Geometry<f64>]`. Note that the owned side is NOT a Serial-only path:
/// the pipelined production engine streams its finest level through
/// `write_level_streaming` -> `process_level_batch` as well. Assembly must not
/// undo either caller's choice by deep-cloning or re-wrapping on the way into
/// the Arrow builder.
fn assemble_level_batch(
    batch: &RecordBatch,
    row_offset: usize,
    ctx: &LevelStreamCtx<'_>,
    kept_idx: &[usize],
    kept_geoms: &[impl std::borrow::Borrow<Geometry<f64>>],
) -> Result<RecordBatch, ConvertError> {
    let mut out_batch = build_level_batch(
        ctx.source_schema,
        batch,
        ctx.non_geom_cols,
        ctx.geom_idx,
        kept_idx,
        kept_geoms,
    )?;
    if ctx.cluster_enabled || ctx.coalesce_enabled {
        // Cluster/coalesce-table keys are global row indices; kept_idx is
        // batch-local.
        let globals: Vec<usize> = kept_idx.iter().map(|&i| row_offset + i).collect();
        if ctx.cluster_enabled {
            out_batch = apply_cluster_columns(
                out_batch,
                ctx.cluster_schema,
                &globals,
                ctx.cluster_table,
                (ctx.acc_cols, ctx.category_col),
            )?;
        }
        if ctx.coalesce_enabled {
            out_batch =
                apply_coalesced_count(out_batch, ctx.out_schema, &globals, ctx.coalesce_table)?;
        }
    }
    Ok(out_batch)
}

/// One level's kept batch rows, their geometries and vertex count.
type LevelSelection = (Vec<usize>, Vec<Arc<Geometry<f64>>>, usize);

/// One level's positions in the shared rows, and its geometries in the
/// shared geometry column.
type LevelPositions = (UInt32Array, pipeline::LevelGeometry);

/// The rows and geometries the levels built from `batch` share (#852), and
/// each level's positions in them. With `pool`, a geometry several levels
/// keep (the same `Arc`, #499) is encoded once and each level indexes the
/// pool; otherwise the levels' geometries are encoded back to back, each
/// level a range of them.
fn share_rows(
    batch: &RecordBatch,
    ctxs: &[LevelStreamCtx<'_>],
    selections: &[LevelSelection],
    pool: bool,
) -> Result<(Arc<pipeline::SharedRows>, Vec<LevelPositions>), ConvertError> {
    let finest = ctxs.last().expect("a cascade has levels");
    // One geometry column serves every level, so they must type it alike.
    debug_assert!(ctxs.iter().all(|c| c.geom_idx == finest.geom_idx
        && c.source_schema.field(c.geom_idx) == finest.source_schema.field(finest.geom_idx)));
    let (geometries, positions): (Vec<&Geometry<f64>>, Vec<pipeline::LevelGeometry>) = if pool {
        let (pool, positions) =
            geometry_pool(selections.iter().map(|(_, geoms, _)| geoms.as_slice()));
        (
            pool,
            positions
                .into_iter()
                .map(pipeline::LevelGeometry::Pool)
                .collect(),
        )
    } else {
        let mut start = 0;
        let ranges = selections
            .iter()
            .map(|(_, geoms, _)| {
                start += geoms.len();
                pipeline::LevelGeometry::Range(start - geoms.len(), geoms.len())
            })
            .collect();
        let all = selections
            .iter()
            .flat_map(|(_, geoms, _)| geoms.iter().map(AsRef::as_ref))
            .collect();
        (all, ranges)
    };
    let geometry = build_geometry_column(finest.source_schema, finest.geom_idx, &geometries)?;
    let kept: Vec<&[usize]> = selections
        .iter()
        .map(|(kept, _, _)| kept.as_slice())
        .collect();
    let (rows, index) = pipeline::SharedRows::new(batch, finest.non_geom_cols, &kept, geometry)?;
    Ok((Arc::new(rows), index.into_iter().zip(positions).collect()))
}

/// The least share of a batch's level geometries that must reuse another
/// level's allocation (#499) for a pool, in thousandths. Below it the pool's
/// hash and the drain's rebuild of every pooled geometry cost more pass-2
/// time than the RAM it saves is worth (simplified polygons: every level's
/// geometry is its own allocation), and the levels' geometries go back to
/// back instead, each level written as a slice of them.
const POOL_MIN_SHARED: u64 = 250;

/// Whether a batch whose levels keep `kept` geometries, `reused` of them the
/// finer level's allocation, pools them ([`POOL_MIN_SHARED`]).
fn pool_pays(reused: u64, kept: usize) -> bool {
    reused > 0 && reused * 1000 >= kept as u64 * POOL_MIN_SHARED
}

#[cfg(test)]
#[path = "entry_tests.rs"]
mod entry_tests;

#[cfg(test)]
thread_local! {
    // Geometry pools hashed on this thread.
    static POOL_BUILDS: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

/// Each distinct geometry (by allocation) the `levels` keep, in first-kept
/// order, and each level's positions in it.
fn geometry_pool<'a>(
    levels: impl Iterator<Item = &'a [Arc<Geometry<f64>>]>,
) -> (Vec<&'a Geometry<f64>>, Vec<UInt32Array>) {
    #[cfg(test)]
    POOL_BUILDS.with(|c| c.set(c.get() + 1));
    let mut slot: std::collections::HashMap<*const Geometry<f64>, u32> =
        std::collections::HashMap::new();
    let mut pool: Vec<&Geometry<f64>> = Vec::new();
    let positions = levels
        .map(|geoms| {
            geoms
                .iter()
                .map(|g| {
                    *slot.entry(Arc::as_ptr(g)).or_insert_with(|| {
                        pool.push(g);
                        u32::try_from(pool.len() - 1).expect("batch geometries fit in u32")
                    })
                })
                .collect()
        })
        .collect();
    (pool, positions)
}

/// One cascade-fold step's result, sharing (`Arc`) the kept geometry instead
/// of owning a deep clone (#499).
///
/// The fold in [`process_batch_cascade`] used to store `Simplified` directly,
/// which owns a `Geometry<f64>` — cheap for one step, but the fold pushes one
/// entry per feature *per level*, and adjacent ladder levels commonly
/// simplify to the exact same geometry (small polygons already at minimum
/// vertex count, point bands that pass a point through untouched). Wrapping
/// the kept geometry in `Arc` lets every level after the first unchanged step
/// reuse that one allocation (`Arc::clone`, a refcount bump) instead of
/// retaining its own copy, cutting peak RSS and allocator traffic on
/// FTW-shaped data without changing a single output byte.
enum SharedStep {
    /// Geometry survives at this level — shared with whichever earlier fold
    /// step (or the canonical decode) first produced this exact value.
    Keep(Arc<Geometry<f64>>),
    /// Geometry is not meaningful at this level (mirrors
    /// [`Simplified::Dropped`]).
    Dropped,
}

/// Pipelined-engine batch processor for cascading simplification (#218).
///
/// Instead of every level independently decoding canonical geometry and
/// simplifying it from full resolution ([`process_level_batch`] per level),
/// this decodes each batch's member geometries **once**, computes each
/// feature's fine→coarse simplification fold **once** (level *k* consumes
/// level *k+1*'s output — the shared prefix is what the per-level path
/// recomputes), then assembles every level's output batch.
///
/// Bit-identical to running [`process_level_batch`] per level with the same
/// ctxs (the Serial reference): the incremental fold steps through exactly
/// the per-level `cascade_chain` GSD sequence, and each level's rows are
/// gathered in the same ascending batch order the per-level selection uses.
///
/// `ctxs` must be the pipelined engine's buffered slice: all non-verbatim
/// duplicating levels, coarse→fine.
pub(super) fn process_batch_cascade(
    batch: &RecordBatch,
    row_offset: usize,
    ctxs: &[LevelStreamCtx<'_>],
    timers: &Pass2Timers,
    share: bool,
) -> Result<Vec<Option<(pipeline::LevelBatch, usize)>>, ConvertError> {
    let Some(finest) = ctxs.last() else {
        return Ok(Vec::new());
    };
    debug_assert!(ctxs.iter().all(|c| c.duplicating && !c.verbatim));
    // #541: the chain steps FINER than the finest buffered level — the levels
    // a level-capped coarse job assigns but never materializes. Empty for an
    // uncapped run (there the finest buffered level's chain is exactly its own
    // step), so the fold below is unchanged for every non-sharded build. When
    // it is non-empty the fold walks it first, from canonical geometry, which
    // is precisely what `simplify_cascade` does for the same level on the
    // Serial path — the two must stay in lockstep.
    let prefix: &[CascadeStep] =
        &finest.cascade_chain[..finest.cascade_chain.len().saturating_sub(1)];
    // The incremental fold steps ctx-by-ctx; each level's cascade_chain must
    // be exactly the GSD suffix from the finest buffered level down to it
    // (plus the unmaterialized prefix), or Serial and Pipelined would diverge.
    debug_assert!(ctxs.iter().enumerate().all(|(li, c)| c.cascade_chain.len()
        == ctxs.len() - li + prefix.len()
        && c.cascade_chain
            .last()
            .is_some_and(|step| step.gsd_meters == c.gsd_m
                && step.repr == c.repr
                && step.zoom == c.zoom)));
    // Coarser levels coalesce, the ones from the thinning base down do not
    // ([`ConvertOptions::thinning_level`]). Where the finest level has a table
    // every level does; the superset selection below relies on it.
    debug_assert!(
        finest.coalesce_table.is_none() || ctxs.iter().all(|c| c.coalesce_table.is_some())
    );

    let n = batch.num_rows();

    // --- Select the cascade superset: members of the finest buffered level.
    // Coalesced line rows never cascade: a level emits its own chain
    // reps with merged, per-level-simplified geometry instead.
    let t_decode = Instant::now();
    let mut pos_of_row: Vec<u32> = vec![u32::MAX; n];
    let mut selected: Vec<usize> = Vec::with_capacity(n);
    for (i, pos) in pos_of_row.iter_mut().enumerate() {
        let g = row_offset + i;
        if finest.coalesce_table.is_some()
            && finest.kinds.expect("kinds present when coalescing")[g] == FeatureKind::Line
        {
            continue;
        }
        if finest.min_levels[g] <= finest.orig_level || ctxs.iter().any(|c| c.carriers.contains(g))
        {
            *pos = u32::try_from(selected.len()).expect("batch rows fit in u32");
            selected.push(i);
        }
    }

    // Decode only the selected rows' geometries, once for all levels. Wrapped
    // in `Arc` immediately (#499): the fold below shares this same
    // allocation via `Arc::clone` for every level a feature survives
    // unchanged, instead of deep-cloning canonical geometry once per level.
    let geoms_owned = decode_selected_geometries(
        batch,
        &selected,
        (finest.geom_idx, finest.crs),
        finest.diagnostics,
    )?;
    let geoms: Vec<Arc<Geometry<f64>>> = geoms_owned.into_iter().map(Arc::new).collect();
    Pass2Timers::add(&timers.decode, t_decode);

    // --- Per-feature incremental fold, fine→coarse, parallel over features.
    // folds[pos][d] is the result at ctxs[len-1-d]; entries stop at the
    // feature's coarsest member level, or earlier once Dropped with only
    // Geometry ctxs remaining (drops are monotone along geometry steps, so
    // a missing depth reads as dropped). Point / Square ctxs (#317 / #279)
    // REVIVE from canonical geometry — see `simplify_cascade`, whose fold
    // this mirrors step-for-step so Serial and Pipelined stay identical.
    //
    // has_band_upto[li]: whether any ctx at index <= li (i.e. this level or
    // a coarser one) carries a non-Geometry representation — the condition
    // under which a dropped fold must keep walking instead of breaking.
    let has_band_upto: Vec<bool> = {
        let mut v = Vec::with_capacity(ctxs.len());
        let mut any = false;
        for c in ctxs.iter() {
            any = any || c.repr != Representation::Geometry;
            v.push(any);
        }
        v
    };
    let t_simplify = Instant::now();
    // Keep step semantics in lock-step with `super::simplify::simplify_cascade`;
    // equivalence is enforced by `overview::convert::tests::pipelined_matches_serial`.
    // Per-feature fold, `(steps, shared_count, total_count)`. `.collect()` on
    // this `zip` (an `IndexedParallelIterator`) preserves ascending `pos`
    // order exactly like the pre-#499 `Vec<Vec<Simplified>>` collect did —
    // load-bearing, since `folds[pos]` below is indexed by that position.
    // The per-feature counters (#499's `identical_steps` profile metric, and
    // the steps that reuse the previous level's geometry, which decide the
    // pool) are summed in a plain sequential pass after collecting, rather
    // than via a rayon `fold`/`reduce` that could reorder `folds`.
    let per_feature: Vec<(Vec<SharedStep>, u64, u64, u64)> = geoms
        .par_iter()
        .zip(&selected)
        .map(|(g, &i)| {
            let ml = finest.min_levels[row_offset + i];
            let mut out: Vec<SharedStep> = Vec::with_capacity(ctxs.len());
            let mut fold = CascadeFold::new(finest.pins);
            let (mut shared, mut total, mut reused) = (0u64, 0u64, 0u64);
            // #541: walk the unmaterialized fine steps first, so the finest
            // buffered ctx folds from the same working geometry a full run
            // would have handed it — the same `CascadeFold` steps
            // `simplify_cascade` takes over the whole chain on the Serial
            // path. Guarded by the same membership test the loop's first
            // iteration applies, so a carrier-only row (not a member anywhere
            // here) pays nothing.
            if !prefix.is_empty() && ml <= finest.orig_level {
                for step in prefix {
                    fold.step(g, step, finest.simplify, finest.diagnostics);
                }
            }
            for (li, ctx) in ctxs.iter().enumerate().rev() {
                if ml > ctx.orig_level {
                    break; // duplicating membership is a contiguous fine suffix
                }
                if !fold.is_alive() && !has_band_upto[li] {
                    break; // only geometry ctxs remain: dropped stays dropped
                }
                let step = ctx.cascade_chain.last().expect("nonempty cascade chain");
                match fold.step(g, step, ctx.simplify, finest.diagnostics) {
                    FoldStep::Keep { geom, shared: s } => {
                        total += 1;
                        // An unchanged step shares its input's allocation
                        // (#499): a refcount bump, not a retained copy.
                        if s {
                            shared += 1;
                        }
                        // Not `s` alone: the first kept step shares the
                        // decoded geometry, which no other level keeps.
                        if matches!(out.last(), Some(SharedStep::Keep(p)) if Arc::ptr_eq(p, &geom))
                        {
                            reused += 1;
                        }
                        out.push(SharedStep::Keep(geom));
                    }
                    FoldStep::Dropped => out.push(SharedStep::Dropped),
                }
            }
            (out, shared, total, reused)
        })
        .collect();
    let mut folds: Vec<Vec<SharedStep>> = Vec::with_capacity(per_feature.len());
    let mut shared_count = 0u64;
    let mut total_count = 0u64;
    let mut reused_count = 0u64;
    for (out, s, t, r) in per_feature {
        folds.push(out);
        shared_count += s;
        total_count += t;
        reused_count += r;
    }
    timers.record_cascade_steps(shared_count, total_count);
    Pass2Timers::add(&timers.simplify, t_simplify);

    // --- Assemble every level's batch, in the per-level selection's
    // ascending row order (chain reps interleaved by global row index).
    let t_build = Instant::now();
    // Per level: its kept batch rows, their geometries, and their vertices.
    let selections: Vec<LevelSelection> = ctxs
        .par_iter()
        .enumerate()
        .map(|(li, ctx)| {
            let depth = ctxs.len() - 1 - li;
            let mut kept_idx: Vec<usize> = Vec::new();
            let mut kept_geoms: Vec<Arc<Geometry<f64>>> = Vec::new();
            let mut verts = 0usize;
            for (i, &pos) in pos_of_row.iter().enumerate() {
                let g = row_offset + i;
                if let Some(table) = ctx.coalesce_table {
                    if ctx.kinds.expect("kinds present when coalescing")[g] == FeatureKind::Line {
                        if let Some(merged) = take_chain_geometry(table, g) {
                            verts += count_vertices(&merged);
                            kept_idx.push(i);
                            kept_geoms.push(Arc::new(merged));
                        }
                        continue;
                    }
                }
                if ctx.min_levels[g] <= ctx.orig_level {
                    debug_assert_ne!(pos, u32::MAX, "member row missing from cascade superset");
                    if let Some(SharedStep::Keep(s)) = folds[pos as usize].get(depth) {
                        verts += count_vertices(s);
                        kept_idx.push(i);
                        // Cheap: a refcount bump, not a deep clone — the
                        // whole point of `SharedStep` (#499).
                        kept_geoms.push(Arc::clone(s));
                    }
                } else if ctx.is_carrier_row(g) {
                    // #384: not a member, but the carrier of its cell's
                    // dropped area — one placeholder square.
                    debug_assert_ne!(pos, u32::MAX, "carrier row missing from cascade superset");
                    if let Some(sq) =
                        carrier_square(geoms[pos as usize].as_ref(), ctx.gsd_m, ctx.zoom)
                    {
                        verts += count_vertices(&sq);
                        kept_idx.push(i);
                        kept_geoms.push(Arc::new(sq));
                    }
                }
            }
            (kept_idx, kept_geoms, verts)
        })
        .collect();
    // #852: the levels share their rows' properties, except where clustering
    // rewrites the accumulate columns per level, and their geometries when
    // they reuse enough of one another's. Chain geometries and carrier
    // squares are fresh allocations: kept, never reused.
    let kept: usize = selections.iter().map(|(_, geoms, _)| geoms.len()).sum();
    let pool = pool_pays(reused_count, kept);
    let shared = (share && !finest.cluster_enabled)
        .then(|| share_rows(batch, ctxs, &selections, pool))
        .transpose()?;
    let results: Vec<Result<Option<(pipeline::LevelBatch, usize)>, ConvertError>> = selections
        .into_par_iter()
        .zip(ctxs)
        .enumerate()
        .map(|(li, ((kept_idx, kept_geoms, verts), ctx))| {
            if kept_idx.is_empty() {
                return Ok(None);
            }
            let out = match &shared {
                Some((rows, geometry)) => {
                    let mut own = Vec::new();
                    let schema = if ctx.coalesce_enabled {
                        let globals: Vec<usize> =
                            kept_idx.iter().map(|&i| row_offset + i).collect();
                        own.push(coalesced_count_column(&globals, ctx.coalesce_table));
                        ctx.out_schema
                    } else {
                        ctx.source_schema
                    };
                    let (index, geometry) = &geometry[li];
                    pipeline::LevelBatch::shared(
                        Arc::new(schema.clone()),
                        rows,
                        index.clone(),
                        geometry.clone(),
                        ctx.geom_idx,
                        own,
                    )
                }
                None => pipeline::LevelBatch::Owned(assemble_level_batch(
                    batch,
                    row_offset,
                    ctx,
                    &kept_idx,
                    &kept_geoms,
                )?),
            };
            Ok(Some((out, verts)))
        })
        .collect();
    Pass2Timers::add(&timers.build, t_build);

    let mut per_level = Vec::with_capacity(results.len());
    for res in results {
        per_level.push(res?);
    }
    Ok(per_level)
}

// ============================================================================

#[cfg(test)]
pub(super) mod tests {
    /// #507: a file of any size fits Parquet's row groups, however its rows
    /// spread over the levels.
    #[test]
    fn row_groups_grow_with_the_file() {
        const TIB: u64 = 1 << 40;
        for levels in [1, 4, 15, 31] {
            assert_eq!(group_cap(9, TIB / 64, levels).bytes, ROW_GROUP_BYTES);
            for total in [TIB, 20 * TIB] {
                let bytes = group_cap(9, total, levels).bytes;
                let (levels, limit) = (levels as u64, ROWS_CEILING as u64);
                assert!(
                    total / (bytes / levels) <= limit,
                    "{levels} levels, {total}"
                );
                assert!(bytes < 3 * ROW_GROUP_BYTES.max(total * levels / limit));
            }
        }
    }

    /// #852: a geometry several levels keep unchanged (one `Arc`, #499) is
    /// pooled once, and each level indexes its own geometries in order.
    #[test]
    fn levels_pool_a_geometry_they_share_once() {
        let pt = |x: f64| Arc::new(Geometry::Point(geo::Point::new(x, 0.0)));
        let (a, b, c) = (pt(1.0), pt(2.0), pt(3.0));
        // Finest keeps a, b; the next keeps a unchanged and a simplified b
        // (equal value, its own allocation); the coarsest keeps a and c.
        let b2 = pt(2.0);
        let levels = [
            vec![Arc::clone(&a), Arc::clone(&b)],
            vec![Arc::clone(&a), Arc::clone(&b2)],
            vec![Arc::clone(&a), Arc::clone(&c)],
        ];
        let (pool, positions) = geometry_pool(levels.iter().map(Vec::as_slice));
        assert_eq!(pool.len(), 4, "a pooled once; b, b2, c each");
        for (level, pos) in levels.iter().zip(&positions) {
            let got: Vec<&Geometry<f64>> = pos.values().iter().map(|&p| pool[p as usize]).collect();
            let want: Vec<&Geometry<f64>> = level.iter().map(AsRef::as_ref).collect();
            assert_eq!(got, want);
        }
    }

    /// A pool takes a quarter of the batch's level geometries reusing the
    /// finer level's, and at least one.
    #[test]
    fn a_pool_takes_a_quarter_of_the_geometries_reused() {
        assert!(!pool_pays(0, 0));
        assert!(!pool_pays(0, 12));
        assert!(!pool_pays(2, 12));
        assert!(pool_pays(3, 12));
        assert!(pool_pays(1, 1));
    }

    /// The cascade over a two-level ladder of `geoms` (every row a member of
    /// both), how many geometry pools it hashed, and how many steps shared
    /// their input (#499's counter).
    fn cascade_two_levels(
        geoms: &[Geometry<f64>],
        (fine, coarse): (f64, f64),
    ) -> (Vec<Option<(pipeline::LevelBatch, usize)>>, u32, u64) {
        use geoarrow::array::GeometryBuilder;
        use geoarrow::datatypes::GeometryType;
        use geoarrow_array::GeoArrowArray;
        let mut builder =
            GeometryBuilder::new(GeometryType::new(Default::default())).with_prefer_multi(false);
        builder.extend_from_iter(geoms.iter().map(Some));
        let geometry = builder.finish();
        let schema = Schema::new(vec![
            arrow_schema::Field::new("id", arrow_schema::DataType::Int64, false),
            geometry.data_type().to_field("geometry", true),
        ]);
        let n = geoms.len();
        let batch = RecordBatch::try_new(
            Arc::new(schema.clone()),
            vec![
                Arc::new(arrow_array::Int64Array::from_iter_values(0..n as i64)),
                geometry.to_array_ref(),
            ],
        )
        .unwrap();
        let min_levels = vec![0u8; n];
        let diagnostics = crate::diagnostics::Diagnostics::default();
        let simplify = SimplifyOptions::default();
        let chain = [CascadeStep::geom(fine), CascadeStep::geom(coarse)];
        let carriers = CarrierRows::default();
        let level = |orig_level: u8, gsd_m: f64, cascade_chain| LevelStreamCtx {
            diagnostics: &diagnostics,
            source_schema: &schema,
            cluster_schema: &schema,
            out_schema: &schema,
            non_geom_cols: &[0],
            geom_idx: 1,
            min_levels: &min_levels,
            orig_level,
            duplicating: true,
            verbatim: false,
            gsd_m,
            zoom: None,
            repr: Representation::Geometry,
            crs: Crs::Epsg4326,
            simplify: &simplify,
            cluster_enabled: false,
            cluster_table: None,
            acc_cols: &[],
            category_col: None,
            coalesce_enabled: false,
            kinds: None,
            coalesce_table: None,
            cascade_chain,
            carriers: &carriers,
            pins: None,
        };
        // Coarse→fine; each level's chain runs from the finest down to it.
        let ctxs = [level(0, coarse, &chain[..]), level(1, fine, &chain[..1])];
        let before = POOL_BUILDS.with(std::cell::Cell::get);
        let timers = Pass2Timers::default();
        let out = process_batch_cascade(&batch, 0, &ctxs, &timers, true).unwrap();
        (
            out,
            POOL_BUILDS.with(std::cell::Cell::get) - before,
            timers.cascade_steps_shared.load(Ordering::Relaxed),
        )
    }

    /// #852: a batch pools its level geometries only when the levels reuse
    /// one another's (#499); otherwise it holds them back to back in one
    /// column, each level a range of it, and hashes no pool at all.
    #[test]
    fn a_batch_pools_level_geometries_only_when_levels_reuse_them() {
        let pooled =
            |out: &[Option<(pipeline::LevelBatch, usize)>]| -> Vec<Option<(usize, usize)>> {
                out.iter()
                    .map(|o| match o {
                        Some((pipeline::LevelBatch::Shared { geometry, .. }, _)) => {
                            match geometry {
                                pipeline::LevelGeometry::Pool(_) => None,
                                pipeline::LevelGeometry::Range(at, len) => Some((*at, *len)),
                            }
                        }
                        other => panic!("a shared level batch, got {}", other.is_some()),
                    })
                    .collect()
            };
        // Points pass every step unchanged: both levels keep one allocation.
        let points: Vec<Geometry<f64>> = (0..8)
            .map(|i| Geometry::Point(geo::Point::new(f64::from(i), 0.0)))
            .collect();
        let (out, builds, _) = cascade_two_levels(&points, (10.0, 20_000.0));
        assert_eq!(pooled(&out), [None, None]);
        assert_eq!(builds, 1);
        // Zigzag lines the fine step leaves alone (sharing the decoded
        // geometry, #499's counter) and the coarse step straightens: no two
        // levels share an allocation, so no pool, and no hash pass for one.
        let lines: Vec<Geometry<f64>> = (0..8)
            .map(|i| {
                let y = f64::from(i);
                Geometry::LineString(geo::LineString::from(
                    (0..=20)
                        .map(|k| (f64::from(k) * 0.05, y + if k % 2 == 0 { 0.0 } else { 0.01 }))
                        .collect::<Vec<_>>(),
                ))
            })
            .collect();
        let (out, builds, shared) = cascade_two_levels(&lines, (10.0, 20_000.0));
        assert_eq!(shared, 8, "the fine step leaves every line alone");
        // Coarse level first, as the cascade orders them.
        assert_eq!(pooled(&out), [Some((0, 8)), Some((8, 8))]);
        assert_eq!(builds, 0, "no pool is hashed for levels that share nothing");
    }

    /// Array-of-structs fixture → the column-major table the engine takes
    /// (#543). Tests build small `Vec<AssignFeature>`/array fixtures; the
    /// pipeline fills a [`FeatureTable`] directly from the scan, so this
    /// conversion exists only here.
    fn table(feats: &[AssignFeature]) -> FeatureTable {
        feats.iter().collect()
    }
    use super::*;

    /// #788: pass 0's requests in flight are granted from the run's memory
    /// budget and released when staging ends. A budget that affords one of
    /// the plan's largest requests stages one at a time; a roomy one reaches
    /// the concurrency ceiling.
    #[cfg(feature = "remote")]
    #[test]
    fn staging_in_flight_is_granted_from_the_run_memory_budget() {
        use crate::input::probe_store::ProbeStore;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rg.parquet");
        let n = 400;
        let geoms: Vec<Option<geo::Geometry<f64>>> = (0..n)
            .map(|i| Some(geo::Geometry::Point(geo::Point::new(i as f64 * 0.001, 0.0))))
            .collect();
        let values: Vec<f64> = (0..n).map(f64::from).collect();
        super::super::testutil::write_input_with_f64_row_groups(
            &path,
            &geoms,
            "v",
            &values,
            Some(50),
        );
        let bytes = std::fs::read(&path).unwrap();
        let diagnostics = crate::diagnostics::Diagnostics::silent();
        let run = |budget: &mut MemoryBudget| {
            let store = ProbeStore::new(
                &[("rg.parquet", bytes.clone())],
                std::time::Duration::from_millis(50),
            );
            let source = ConvertSource::single(store.source("rg.parquet"));
            let largest = source.staging_plan(None).unwrap().largest_request();
            let record = stage_input_pass0(
                &source,
                None,
                8,
                (budget, MemoryProfile::Auto),
                &diagnostics,
            )
            .unwrap();
            assert_eq!(record.report.requests, 8, "one request per row group");
            (largest, record.report.max_in_flight)
        };

        let mut roomy = MemoryBudget::with_available(Some(1 << 40));
        let before = roomy.remaining();
        let (_, in_flight) = run(&mut roomy);
        assert_eq!(in_flight, 8, "a roomy budget reaches the ceiling");
        assert_eq!(roomy.remaining(), before, "the grant is released");

        let (largest, _) = run(&mut MemoryBudget::with_available(Some(1 << 40)));
        let mut tight = MemoryBudget::with_available(Some(largest));
        let (_, in_flight) = run(&mut tight);
        assert_eq!(
            in_flight, 1,
            "a budget that fits one request stages one at a time"
        );
    }

    use geo::{LineString, Point, Polygon};

    /// `LevelPlan` lives in `convert.rs` and `write_input_with_f64` in the
    /// shared `testutil` module — neither is re-imported at the top of this
    /// module (only the items `run_pass1` itself needs are), so pull them in
    /// via the grandparent (`overview`) module directly.
    use super::super::convert::LevelPlan;
    use super::super::testutil::{
        write_input, write_input_with_f64, write_input_with_f64_row_groups,
    };

    /// #494: `pass2.windows` sums batches and windows over both pass-2 reads
    /// and keeps the widest window, including when the streamed finest
    /// level's timers are folded into the engine's.
    #[test]
    fn pass2_window_stats_sum_counts_and_keep_the_widest_window() {
        let engine = Pass2Timers::default();
        assert_eq!(engine.window_stats(), WindowStats::default());
        engine.record_windows(WindowStats {
            items: 10,
            windows: 4,
            max_window: 3,
        });
        let finest = Pass2Timers::default();
        finest.record_windows(WindowStats {
            items: 6,
            windows: 3,
            max_window: 2,
        });
        finest.fold_into(&engine);
        assert_eq!(
            engine.window_stats(),
            WindowStats {
                items: 16,
                windows: 7,
                max_window: 3,
            }
        );
    }

    /// A mix of points, lines, and polygons, spread out so every row is its
    /// own coarse-level cell winner and no feature collapses during
    /// simplification (that would make an equivalence test brittle for the
    /// wrong reason — collapse thresholds, not chunking, deciding the
    /// output).
    fn mixed_geometries(n_points: usize, n_lines: usize, n_polys: usize) -> Vec<Geometry<f64>> {
        let mut geoms = Vec::new();
        for i in 0..n_points {
            geoms.push(Geometry::Point(Point::new(i as f64 * 3.0, i as f64 * 2.0)));
        }
        for i in 0..n_lines {
            let base = 100.0 + i as f64 * 10.0;
            let ls = LineString::from(vec![(base, 0.0), (base + 5.0, 3.0), (base + 9.0, 1.0)]);
            geoms.push(Geometry::LineString(ls));
        }
        for i in 0..n_polys {
            let cx = -80.0 + i as f64 * 12.0;
            let cy = -40.0 - i as f64 * 5.0;
            let half = 2.0 + i as f64;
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

    /// Pure-arithmetic mirror of the chunk-splitting loop in
    /// `run_pass1_with_chunk_rows`'s consumer (`chunk_rows.min(remaining)`
    /// repeated per batch until it's consumed, one batch per
    /// `read_batch_size`-row group except a possibly-shorter last one) — the
    /// total number of `scan_chunk` calls a `(num_rows, read_batch_size,
    /// chunk_rows)` combination produces.
    ///
    /// Used by tests to assert a fixture's parameters actually exercise more
    /// than one chunk per batch, deterministically. A runtime counter would
    /// need to be shared (test-only) global state, which is unsound under
    /// `cargo test`'s default cross-test parallelism — other tests call
    /// `run_pass1` concurrently in the same process, so a shared counter
    /// would be racy and occasionally flaky. Pure arithmetic has no such
    /// hazard.
    fn total_pass1_chunks(num_rows: usize, read_batch_size: usize, chunk_rows: usize) -> usize {
        let read_batch_size = read_batch_size.max(1);
        let chunk_rows = chunk_rows.max(1);
        let mut total = 0usize;
        let mut remaining = num_rows;
        while remaining > 0 {
            let batch_len = remaining.min(read_batch_size);
            total += batch_len.div_ceil(chunk_rows);
            remaining -= batch_len;
        }
        total
    }

    fn preflight_fixture() -> (tempfile::NamedTempFile, ConvertSource, ConvertOptions) {
        let geoms: Vec<Option<Geometry<f64>>> =
            mixed_geometries(10, 0, 0).into_iter().map(Some).collect();
        let values: Vec<f64> = vec![1.0; geoms.len()];
        let tin = tempfile::NamedTempFile::new().unwrap();
        write_input_with_f64(tin.path(), &geoms, "rank", &values);

        let options = ConvertOptions {
            levels: LevelPlan::ZoomRange {
                min_zoom: 1,
                max_zoom: 5,
            },
            ..Default::default()
        };
        let source = ConvertSource::resolve_path(tin.path()).unwrap();
        (tin, source, options)
    }

    /// #543: the pass-1 memory-floor preflight fires from footer-derived row
    /// counts alone, before pass 1 (or even `stage_input_pass0`) touches a
    /// single data page — proven with a real fixture file and a mocked limit
    /// (the #509-style `_with_memory_limit` test seam), the way #509's own
    /// `build_writer_options_with_ceiling` proved its ceiling preflight.
    #[test]
    fn preflight_fails_fast_under_a_tiny_memory_limit() {
        let (_input, source, options) = preflight_fixture();

        // A generous mocked limit fits comfortably.
        preflight_with_memory_limit(
            &source,
            &options,
            hard_limit(1 << 40),
            false,
            &crate::diagnostics::Diagnostics::default(),
            None,
        )
        .expect("10 rows must fit a 1 TiB mocked limit");

        // A 1-byte mocked hard limit cannot possibly fit 10 rows' feature
        // table — this must fail from the footer row count alone, never
        // having opened a data page (the fixture is tiny; if this reached
        // pass 1 it would simply succeed, silently defeating the test).
        match preflight_with_memory_limit(
            &source,
            &options,
            hard_limit(1),
            false,
            &crate::diagnostics::Diagnostics::default(),
            None,
        ) {
            Err(
                err @ ConvertError::Pass1MemoryExceeded {
                    rows: 10,
                    estimated_bytes,
                    limit_bytes: 1,
                    coalesce_max_level_rows,
                    ..
                },
            ) => {
                assert_eq!(
                    estimated_bytes,
                    10 * super::super::convert::PASS1_BYTES_PER_ROW
                );
                assert_eq!(coalesce_max_level_rows, Some(options.coalesce_ceiling()));
                let msg = err.to_string();
                for want in [
                    "rows ×",
                    "cgroup hard memory limit",
                    "--coalesce-max-level-rows",
                    "--no-coalesce-lines",
                ] {
                    assert!(msg.contains(want), "missing {want:?}: {msg}");
                }
                assert!(
                    msg.contains(&format!(
                        "{}=true",
                        super::super::convert::SKIP_MEMORY_PREFLIGHT_ENV
                    )),
                    "{msg}"
                );
            }
            Err(err) => panic!("wrong error: {err}"),
            Ok(_) => panic!("10 rows must not fit a 1-byte mocked limit"),
        }

        // The escape hatch downgrades it to a warning.
        preflight_with_memory_limit(
            &source,
            &options,
            hard_limit(1),
            true,
            &crate::diagnostics::Diagnostics::default(),
            None,
        )
        .expect("the skip hatch must downgrade the hard error");

        // #543 review (S1-2): under a per-feature --bbox the footer count is
        // only an upper bound, so the same tiny hard limit only warns.
        let bbox_options = ConvertOptions {
            bbox: Some([-180.0, -90.0, 180.0, 90.0]),
            ..options.clone()
        };
        preflight_with_memory_limit(
            &source,
            &bbox_options,
            hard_limit(1),
            false,
            &crate::diagnostics::Diagnostics::default(),
            None,
        )
        .expect("a --bbox extract must never hard-error on an upper-bound row count");
    }

    // `Option` because every call site feeds an `Option<MemoryLimit>` parameter.
    #[expect(
        clippy::unnecessary_wraps,
        reason = "#543: test helper returns the optional memory-limit shape consumed by preflight"
    )]
    fn hard_limit(bytes: u64) -> Option<super::super::pipeline::MemoryLimit> {
        Some(super::super::pipeline::MemoryLimit {
            bytes,
            source: super::super::pipeline::MemoryLimitSource::CgroupMax,
        })
    }

    /// #543 review (S1-1): the production preflight must not touch
    /// `pipeline::available_memory_bytes` — its process-wide cache is meant
    /// to hold export-start headroom, and a pre-scan call would freeze a
    /// near-empty-cgroup figure for every later `auto` decision. Counted
    /// per thread, so parallel tests warming the cache cannot race this.
    #[test]
    fn preflight_does_not_touch_the_available_memory_cache() {
        let (_input, source, options) = preflight_fixture();

        let before = super::super::pipeline::available_memory_bytes_calls_on_this_thread();
        preflight(
            &source,
            &options,
            &crate::diagnostics::Diagnostics::default(),
            None,
        )
        .expect("10 rows fit any real box");
        assert_eq!(
            super::super::pipeline::available_memory_bytes_calls_on_this_thread(),
            before,
            "preflight must use the uncached probe"
        );
    }

    /// #543: a `--plan` replay never builds the pass-1 feature table (it
    /// re-addresses the saved 1-byte/row winner table instead — see
    /// `load_plan_state`), so the memory-floor preflight must not apply to
    /// it — checked here against an impossibly small mocked limit that would
    /// otherwise certainly fail.
    #[test]
    fn preflight_skips_memory_check_for_plan_replay() {
        let (_input, source, mut options) = preflight_fixture();
        options.plan = Some(std::path::PathBuf::from("/nonexistent/convert.plan"));

        preflight_with_memory_limit(
            &source,
            &options,
            hard_limit(1),
            false,
            &crate::diagnostics::Diagnostics::default(),
            None,
        )
        .expect("a --plan replay must skip the pass-1 memory preflight entirely");
    }

    fn run_pass1_for_test(path: &Path, options: &ConvertOptions, chunk_rows: usize) -> Pass1Output {
        let source = ConvertSource::resolve_path(path).unwrap();
        let diagnostics = crate::diagnostics::Diagnostics::default();
        let pre = preflight(&source, options, &diagnostics, None).unwrap();
        scan_fixture(&source, &pre, chunk_rows, &diagnostics).unwrap()
    }

    /// Two unit squares sharing the edge x = 1 (#802).
    fn two_squares(path: &Path) {
        use geo::polygon;
        let a = polygon![(x: 0., y: 0.), (x: 1., y: 0.), (x: 1., y: 1.), (x: 0., y: 1.)];
        let b = polygon![(x: 1., y: 0.), (x: 2., y: 0.), (x: 2., y: 1.), (x: 1., y: 1.)];
        let geoms = [Some(Geometry::Polygon(a)), Some(Geometry::Polygon(b))];
        write_input_with_f64(path, &geoms, "rank", &[1.0, 2.0]);
    }

    /// #802: pass 1 collects the junction pins only when polygons simplify.
    #[test]
    fn pass1_collects_junctions_only_when_polygons_simplify() {
        let file = tempfile::NamedTempFile::new().unwrap();
        two_squares(file.path());
        let pins = |options: ConvertOptions| {
            run_pass1_for_test(file.path(), &options, 1)
                .junctions
                .keys()
                .len()
        };
        let mut pinned = ConvertOptions::default();
        pinned.simplify.shared_nodes = true;
        assert!(pins(pinned.clone()) > 0);
        assert_eq!(pins(ConvertOptions::default()), 0, "off by default");
        let partitioning = ConvertOptions {
            mode: Mode::Partitioning,
            ..pinned.clone()
        };
        assert_eq!(pins(partitioning), 0);
        let mut unsimplified = pinned;
        unsimplified.simplify.factor = Some(0.0);
        assert_eq!(pins(unsimplified), 0);
    }

    /// #802: past the scan budget the pins are dropped with a typed warning,
    /// once, and the scan itself goes on. One row per batch, so the batches
    /// after the first find collection off.
    #[test]
    fn junction_pins_fall_back_under_a_tiny_budget() {
        let file = tempfile::NamedTempFile::new().unwrap();
        two_squares(file.path());
        let source = ConvertSource::resolve_path(file.path()).unwrap();
        let diagnostics = crate::diagnostics::Diagnostics::default();
        let mut options = ConvertOptions {
            read_batch_size: 1,
            ..Default::default()
        };
        options.simplify.shared_nodes = true;
        let mut pre = preflight(&source, &options, &diagnostics, None).unwrap();
        let roomy = scan_fixture(&source, &pre, 1, &diagnostics).unwrap();
        // Room for the feature table, not for one batch of occurrences.
        pre.budget = MemoryBudget::with_available(Some(roomy.features.allocated_bytes()));
        let scan = scan_fixture(&source, &pre, 1, &diagnostics).unwrap();
        assert_eq!(scan.features.len(), 2);
        assert!(scan.junctions.keys().is_empty());
        let unpinned = crate::diagnostics::Diagnostic::SharedBordersUnpinned { count: 1 };
        assert_eq!(diagnostics.count(&unpinned), 1);
        assert!(diagnostics.snapshot_for_plan().contains(&unpinned));
    }

    #[test]
    fn pass1_context_filters_bbox_for_both_sources() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let geoms = [
            Some(Geometry::Point(geo::Point::new(0.0, 0.0))),
            Some(Geometry::Point(geo::Point::new(40.0, 40.0))),
        ];
        write_input_with_f64(file.path(), &geoms, "rank", &[1.0, 2.0]);
        for streaming in [false, true] {
            let options = ConvertOptions {
                bbox: Some([-1.0, -1.0, 1.0, 1.0]),
                ..Default::default()
            };
            let scan = super::super::source::with_eager_input(!streaming, || {
                run_pass1_for_test(file.path(), &options, 1)
            });
            assert_eq!(
                scan.num_rows, 2,
                "both rows in the retained row group are scanned"
            );
            assert_eq!(scan.features.len(), 1);
            assert_eq!(scan.features.indices(), &[0]);
        }
    }

    fn scan_fixture(
        source: &ConvertSource,
        pre: &Preflight,
        chunk_rows: usize,
        diagnostics: &crate::diagnostics::Diagnostics,
    ) -> Result<Pass1Output, ConvertError> {
        let config = pre.options.validate()?;
        let memory = super::super::source::eager_input()
            .then(|| {
                MemorySource::load(
                    source,
                    pre.selected_row_groups.as_ref(),
                    pass1_read_tuning(pre.budget, &pre.options, 0, 0),
                )
            })
            .transpose()?;
        run_pass1_with_chunk_rows(
            &Pass1Ctx {
                source,
                reader: memory.as_ref().map_or(source as &dyn BatchSource, |m| m),
                descriptor: &pre.descriptor,
                config: &config,
                budget: &pre.budget,
                diagnostics,
                acc_cols: &pre.acc_cols,
                selected_row_groups: pre.selected_row_groups.as_ref(),
                bbox_query: pre.bbox_query.as_ref(),
                mask: pre.mask.as_ref(),
                bound_filter: pre.bound_filter.as_ref(),
                crs: pre.crs,
                assign: &pre.assign,
            },
            chunk_rows,
        )
    }

    /// Column-by-column [`FeatureTable`] comparison ([`FeatureTable`] has no
    /// `PartialEq` — it isn't needed outside tests). Every column the table
    /// holds is compared, which since #543 means the derived center and
    /// squared diagonal rather than the raw bbox they came from: those two
    /// ARE what assignment reads, so a difference in either is a difference
    /// the assignment would see.
    fn assert_features_eq(a: &FeatureTable, b: &FeatureTable) {
        assert_eq!(a.len(), b.len(), "feature count differs");
        for i in 0..a.len() {
            let (x, y) = (a.row(i), b.row(i));
            assert_eq!(x.index, y.index, "feature {i}: index differs");
            assert_eq!(x.center, y.center, "feature {i}: center differs");
            assert_eq!(x.diag_sq, y.diag_sq, "feature {i}: diag_sq differs");
            assert_eq!(x.kind, y.kind, "feature {i}: kind differs");
            assert_eq!(
                a.sort_key(i),
                b.sort_key(i),
                "feature {i}: sort_key differs"
            );
            assert_eq!(
                x.entry_level, y.entry_level,
                "feature {i}: entry_level differs"
            );
        }
    }

    /// Full [`Pass1Output`] equivalence: every field a caller of `run_pass1`
    /// depends on, EXCEPT `pass1_stage_secs` (wall-clock profiling data,
    /// expected to differ between a serial and a chunked/parallel run).
    fn assert_pass1_outputs_eq(a: &Pass1Output, b: &Pass1Output) {
        assert_eq!(a.num_rows, b.num_rows, "num_rows differs");
        assert_eq!(a.skipped_rows, b.skipped_rows, "skipped_rows differs");
        assert_eq!(a.geom_bytes, b.geom_bytes, "geom_bytes differs");
        assert_eq!(a.provenance, b.provenance, "ranking provenance differs");
        assert_eq!(a.acc_values, b.acc_values, "acc_values differ");
        // #449: the guard's two totals must not depend on how the scan was
        // chunked — they decide whether the output is coalesced at all.
        assert_eq!(a.line_tally, b.line_tally, "coalescing line tally differs");
        assert_features_eq(&a.features, &b.features);
        assert_eq!(a.areas, b.areas, "areas differ");
        match (&a.coalesce, &b.coalesce) {
            (None, None) => {}
            (Some(x), Some(y)) => {
                assert_eq!(x.rows, y.rows, "coalesce rows differ");
                assert_eq!(x.sort_keys, y.sort_keys, "coalesce sort_keys differ");
                assert_eq!(x.groups, y.groups, "coalesce groups differ");
                assert_eq!(x.geoms, y.geoms, "coalesce geoms differ");
            }
            _ => panic!("coalesce presence differs between serial and chunked runs"),
        }
    }

    /// #460: a chunk size of `usize::MAX` (one chunk per batch — the pre-#460
    /// shape, one big `scan_chunk` call) must produce byte-identical
    /// [`Pass1Output`] to a heavily chunked run (`chunk_rows: 7`, several
    /// chunks per batch, `read_batch_size: 7` too, so chunk AND batch
    /// boundaries both cut across the fixture repeatedly).
    #[test]
    fn pass1_parallel_matches_serial_on_fixture() {
        let geoms = mixed_geometries(23, 9, 7); // points, lines, polygons: 39 rows
        let n = geoms.len();
        let values: Vec<f64> = (0..n).map(|i| (n - i) as f64).collect();
        let opt_geoms: Vec<Option<Geometry<f64>>> = geoms.into_iter().map(Some).collect();

        let tin = tempfile::NamedTempFile::new().unwrap();
        write_input_with_f64(tin.path(), &opt_geoms, "rank", &values);

        // read_batch_size (16) > chunk_rows (5): every batch splits into
        // SEVERAL chunks. (#460 review: read_batch_size == chunk_rows made
        // every batch exactly one chunk on both sides of the comparison
        // below, comparing the chunked path to itself with zero multi-chunk
        // coverage of the two most order-sensitive merges — line coalesce
        // scratch and #384 areas — hence the `total_pass1_chunks` assertion
        // that pins this down.)
        const READ_BATCH_SIZE: usize = 16;
        const CHUNK_ROWS: usize = 5;
        let options = ConvertOptions {
            levels: LevelPlan::ZoomRange {
                min_zoom: 1,
                max_zoom: 9,
            },
            sort_key: Some("rank".to_string()),
            read_batch_size: READ_BATCH_SIZE,
            // #384 tiny-polygon accumulator: exercises the `want_areas` path
            // (per-feature polygon-area collection) through the chunked scan.
            simplify: SimplifyOptions {
                collapse: CollapseMode::Square,
                ..Default::default()
            },
            ..Default::default()
        };

        let serial = run_pass1_for_test(tin.path(), &options, usize::MAX);
        let chunked = run_pass1_for_test(tin.path(), &options, CHUNK_ROWS);

        assert_pass1_outputs_eq(&serial, &chunked);
        assert!(
            !serial.features.is_empty(),
            "fixture must produce at least one feature"
        );
        assert!(
            serial.coalesce.is_some(),
            "fixture's lines must produce a coalesce scratch (coalesce_lines defaults on)"
        );

        // Guard against the comparison above going vacuous: the chunked run
        // must actually have split every batch into more than one chunk, not
        // just matched the one-chunk-per-batch serial shape by coincidence.
        let serial_chunks = total_pass1_chunks(n, READ_BATCH_SIZE, usize::MAX);
        let chunked_chunks = total_pass1_chunks(n, READ_BATCH_SIZE, CHUNK_ROWS);
        assert!(
            chunked_chunks > serial_chunks,
            "chunk_rows={CHUNK_ROWS} must produce more chunks than \
             chunk_rows=usize::MAX (one per batch): serial={serial_chunks} \
             chunked={chunked_chunks} over {n} rows / {READ_BATCH_SIZE}-row \
             batches"
        );
    }

    /// #717: pass 1 reads through the same ordered parallel reader as pass 2,
    /// so `read_workers` must not change a byte of [`Pass1Output`]. The read
    /// batch size (7) divides neither the row-group size (25) nor the segment
    /// size, so every worker seam falls mid-batch and the merge has to splice
    /// the batches back together.
    #[test]
    fn pass1_parallel_read_matches_sequential_read() {
        // 16 copies of 39 mixed rows: 624 rows over 25 row groups.
        let geoms: Vec<Option<Geometry<f64>>> = (0..16)
            .flat_map(|_| mixed_geometries(23, 9, 7))
            .map(Some)
            .collect();
        let n = geoms.len();
        let values: Vec<f64> = (0..n).map(|i| (n - i) as f64).collect();
        let tin = tempfile::NamedTempFile::new().unwrap();
        write_input_with_f64_row_groups(tin.path(), &geoms, "rank", &values, Some(25));

        const READ_BATCH_SIZE: usize = 7;
        let options = |read_workers: usize| ConvertOptions {
            levels: LevelPlan::ZoomRange {
                min_zoom: 1,
                max_zoom: 9,
            },
            // A ranking column puts a second column in pass 1's projection.
            sort_key: Some("rank".to_string()),
            read_batch_size: READ_BATCH_SIZE,
            read_workers,
            simplify: SimplifyOptions {
                collapse: CollapseMode::Square,
                ..Default::default()
            },
            ..Default::default()
        };

        let source = ConvertSource::resolve_path(tin.path()).unwrap();
        let segments = super::super::read::parallel_read_segments(
            &source,
            None,
            ReadTuning {
                budget: MemoryBudget::with_available(Some(64 << 30)),
                batch_size: READ_BATCH_SIZE,
                workers: 4,
                avg_geom_bytes: None,
                footer: None,
                profile: MemoryProfile::Auto,
            },
        );
        assert!(
            segments >= 2,
            "the fixture must split across readers, or this compares the \
             sequential reader with itself ({segments} segment(s))"
        );

        let sequential = run_pass1_for_test(tin.path(), &options(1), 5);
        assert_eq!(
            sequential.features.len(),
            n,
            "every row must survive pass 1, or a dropped row could hide a misread"
        );
        for workers in [2usize, 4] {
            let parallel = run_pass1_for_test(tin.path(), &options(workers), 5);
            assert_pass1_outputs_eq(&sequential, &parallel);
        }
    }

    /// #717 review: pass 1 runs several readers, each with its own read-ahead
    /// queue, and the queue is sized from the per-row geometry weight. That
    /// weight is a footer fact, known before the first batch, so pass 1 must
    /// price its read-ahead with it. A 1 KiB guess under-counts heavy polygons
    /// by the ratio of their real size to the guess.
    #[test]
    fn pass1_read_ahead_is_priced_with_the_footer_geometry_weight() {
        let options = ConvertOptions {
            read_batch_size: 64,
            read_workers: 3,
            profile: MemoryProfile::Bounded,
            ..Default::default()
        };
        let tuning = pass1_read_tuning(MemoryBudget::with_available(None), &options, 40_000 * 9, 9);
        assert_eq!(tuning.avg_geom_bytes, Some(40_000));
        assert_eq!(tuning.batch_size, 64);
        assert_eq!(tuning.workers, 3);
        assert!(matches!(tuning.profile, MemoryProfile::Bounded));
        // Nothing selected: no average to take, so the fallback applies.
        assert_eq!(
            pass1_read_tuning(MemoryBudget::with_available(None), &options, 0, 0).avg_geom_bytes,
            None
        );
    }

    /// #449: pass 1 must stop collecting line geometries the moment the
    /// coalescing ceiling is exceeded and hand back NO scratch — the buffer
    /// it would otherwise carry to the post-hoc
    /// [`super::convert::coalesce_effective`] check is discarded there
    /// anyway, so building it is pure peak RSS (11.9 GiB on
    /// germany-segments, 19.2M lines).
    #[test]
    fn pass1_drops_line_scratch_when_row_ceiling_trips() {
        let geoms = mixed_geometries(3, 9, 2);
        let opt_geoms: Vec<Option<Geometry<f64>>> = geoms.into_iter().map(Some).collect();
        let tin = tempfile::NamedTempFile::new().unwrap();
        let values: Vec<f64> = (0..opt_geoms.len()).map(|i| i as f64).collect();
        write_input_with_f64(tin.path(), &opt_geoms, "rank", &values);

        let base = ConvertOptions {
            levels: LevelPlan::ZoomRange {
                min_zoom: 1,
                max_zoom: 9,
            },
            sort_key: Some("rank".to_string()),
            read_batch_size: 4, // several batches: the trip lands mid-stream
            ..Default::default()
        };

        let under = run_pass1_for_test(
            tin.path(),
            &ConvertOptions {
                coalesce_max_level_rows: Some(9), // exactly the line count: fits
                ..base.clone()
            },
            usize::MAX,
        );
        assert_eq!(
            under.coalesce.as_ref().map(|c| c.geoms.len()),
            Some(9),
            "a run inside the ceiling keeps every line geometry"
        );

        let over = run_pass1_for_test(
            tin.path(),
            &ConvertOptions {
                coalesce_max_level_rows: Some(8), // one line too many
                ..base.clone()
            },
            usize::MAX,
        );
        assert!(
            over.coalesce.is_none(),
            "pass 1 must free the line scratch as soon as the ceiling trips, \
             not hand it to the post-hoc guard: {:?}",
            over.coalesce.as_ref().map(|c| c.geoms.len())
        );
        // The rest of pass 1 is untouched by the trip.
        assert_features_eq(&under.features, &over.features);
        assert_eq!(under.num_rows, over.num_rows);
    }

    /// #569 review: the row-ceiling trip under a CLASS ranking — the path
    /// that also interns per-row coalescing groups, which stop (and are
    /// freed) at the trip while ranking keys keep streaming. The tripped run
    /// must still rank identically and hand back no scratch.
    #[test]
    fn pass1_drops_line_scratch_when_row_ceiling_trips_class_ranked() {
        let geoms: Vec<Option<Geometry<f64>>> =
            mixed_geometries(3, 9, 2).into_iter().map(Some).collect();
        let tin = tempfile::NamedTempFile::new().unwrap();
        // `write_input` carries a Utf8 `name` column ("f0", "f1", …): rank on
        // it as a class column so every row interns its own group.
        write_input(tin.path(), &geoms, false, None);

        let base = ConvertOptions {
            levels: LevelPlan::ZoomRange {
                min_zoom: 1,
                max_zoom: 9,
            },
            class_ranking: Some(ClassRanking {
                column: "name".to_string(),
                ranks: vec![
                    ("f4".to_string(), 3.0),
                    ("f7".to_string(), 2.0),
                    ("f10".to_string(), 1.0),
                ],
                unknown_rank: 0.0,
            }),
            read_batch_size: 4, // several batches: the trip lands mid-stream
            ..Default::default()
        };

        let under = run_pass1_for_test(
            tin.path(),
            &ConvertOptions {
                coalesce_max_level_rows: Some(9),
                ..base.clone()
            },
            usize::MAX,
        );
        let scratch = under
            .coalesce
            .as_ref()
            .expect("9 lines fit a 9-line ceiling");
        assert_eq!(scratch.geoms.len(), 9);
        assert_eq!(
            scratch.groups.as_ref().map(Vec::len),
            Some(9),
            "a class-ranked scratch carries one interned group per line"
        );

        let over = run_pass1_for_test(
            tin.path(),
            &ConvertOptions {
                coalesce_max_level_rows: Some(8),
                ..base.clone()
            },
            usize::MAX,
        );
        assert!(over.coalesce.is_none(), "the 8-line ceiling must trip");
        assert_eq!(over.provenance, under.provenance, "ranking tier unchanged");
        assert_features_eq(&under.features, &over.features);
        assert_eq!(
            under.line_tally, over.line_tally,
            "the tally is exact past the trip"
        );
        assert_eq!(over.line_tally.0, 9);
    }

    /// #569 review: a trip in the MIDDLE of a batch, between two of its scan
    /// chunks (`read_batch_size: 4`, `chunk_rows: 2` — the ninth line lands
    /// in the second chunk of the third batch). The chunked run must reach
    /// the same verdict and the same exact tally as the one-chunk-per-batch
    /// run, and neither may hand back a scratch.
    #[test]
    fn pass1_ceiling_trip_mid_batch_matches_unchunked() {
        let geoms: Vec<Option<Geometry<f64>>> =
            mixed_geometries(3, 9, 2).into_iter().map(Some).collect();
        let n = geoms.len();
        let tin = tempfile::NamedTempFile::new().unwrap();
        let values: Vec<f64> = (0..n).map(|i| i as f64).collect();
        write_input_with_f64(tin.path(), &geoms, "rank", &values);

        const READ_BATCH_SIZE: usize = 4;
        const CHUNK_ROWS: usize = 2;
        let options = ConvertOptions {
            levels: LevelPlan::ZoomRange {
                min_zoom: 1,
                max_zoom: 9,
            },
            sort_key: Some("rank".to_string()),
            read_batch_size: READ_BATCH_SIZE,
            coalesce_max_level_rows: Some(8),
            ..Default::default()
        };
        assert!(
            total_pass1_chunks(n, READ_BATCH_SIZE, CHUNK_ROWS)
                > total_pass1_chunks(n, READ_BATCH_SIZE, usize::MAX),
            "the fixture must split batches into several chunks"
        );

        let unchunked = run_pass1_for_test(tin.path(), &options, usize::MAX);
        let chunked = run_pass1_for_test(tin.path(), &options, CHUNK_ROWS);
        assert!(unchunked.coalesce.is_none() && chunked.coalesce.is_none());
        let line_bytes: u64 = (0..9)
            .map(|_| {
                collected_line_bytes(&Geometry::LineString(LineString::from(vec![
                    (0.0, 0.0),
                    (1.0, 0.0),
                    (2.0, 0.0),
                ])))
            })
            .sum();
        assert_eq!(chunked.line_tally, (9, line_bytes));
        assert_pass1_outputs_eq(&unchunked, &chunked);
    }

    /// #449: the ceiling's byte limb — a row count does not bound memory, so
    /// the guard also trips on the retained geometry bytes
    /// (`coalesce_max_level_rows × COALESCE_NOMINAL_BYTES_PER_LINE`).
    #[test]
    fn pass1_drops_line_scratch_when_byte_ceiling_trips() {
        // 8 lines of 400 vertices: 8 × (slot + 6400 B) ≈ 51 KiB retained.
        let opt_geoms: Vec<Option<Geometry<f64>>> = (0..8)
            .map(|i| {
                let base = 100.0 + i as f64 * 10.0;
                let coords: Vec<(f64, f64)> = (0..400)
                    .map(|k| (base + k as f64 * 0.001, (k % 7) as f64 * 0.001))
                    .collect();
                Some(Geometry::LineString(LineString::from(coords)))
            })
            .collect();
        let tin = tempfile::NamedTempFile::new().unwrap();
        let values: Vec<f64> = (0..opt_geoms.len()).map(|i| i as f64).collect();
        write_input_with_f64(tin.path(), &opt_geoms, "rank", &values);

        let base = ConvertOptions {
            levels: LevelPlan::ZoomRange {
                min_zoom: 1,
                max_zoom: 9,
            },
            sort_key: Some("rank".to_string()),
            read_batch_size: 3,
            ..Default::default()
        };

        // Row limb: 1000 rows, so only the byte limb (1000 × 512 = 500 KiB)
        // can bind — and 8 × ~6.5 KiB does not.
        let fits = run_pass1_for_test(
            tin.path(),
            &ConvertOptions {
                coalesce_max_level_rows: Some(1000),
                ..base.clone()
            },
            usize::MAX,
        );
        assert_eq!(
            fits.coalesce.as_ref().map(|c| c.geoms.len()),
            Some(8),
            "8 lines are far inside a 1000-row / 500 KiB ceiling"
        );

        // Same 8 lines, ceiling of 100 rows ⇒ 100 × 512 = 50 KiB of geometry:
        // the rows fit, the bytes do not.
        let over = run_pass1_for_test(
            tin.path(),
            &ConvertOptions {
                coalesce_max_level_rows: Some(100),
                ..base.clone()
            },
            usize::MAX,
        );
        assert!(
            over.coalesce.is_none(),
            "8 × 400-vertex lines exceed a 50 KiB geometry ceiling even though \
             8 rows fit a 100-row one"
        );
    }

    /// Peak RSS (MiB) reached while `f` runs, sampled from a polling thread
    /// — the phase-boundary `[rss]` logs cannot see a peak that lives and
    /// dies inside one phase, which is exactly where the #449 line buffer
    /// lives.
    ///
    /// #571: this is now a thin wrapper over the production [`RssSampler`]
    /// (a 2 ms interval, same as this helper used before promotion) rather
    /// than its own bespoke polling loop — the sampler that verified the
    /// pass-1 memory model to 1% below is the one now driving the profile
    /// dump, not a parallel reimplementation of it.
    fn peak_rss_during<T>(f: impl FnOnce() -> T) -> (T, f64) {
        let sampler =
            RssSampler::start_if_with_interval(true, "peak_rss_during", Duration::from_millis(2))
                .expect("profiling_on=true always starts a sampler");
        let out = f();
        let report = sampler.finish();
        (out, report.true_peak_mib)
    }

    /// #449 peak-RSS regression, `--ignored` (it writes and scans a ~1.2M-row
    /// fixture, and RSS sampling is machine-dependent):
    ///
    /// ```text
    /// cargo test -p tylertoo-core --lib --release \
    ///   overview::stream::tests::pass1_line_buffer_peak -- --ignored --nocapture
    /// ```
    ///
    /// The guard-tripped run must not pay for a buffer it cannot use. The
    /// tripped run goes FIRST so it cannot borrow a peak from the other
    /// run's freed arena.
    ///
    /// What it asserts is deliberately loose: the collecting run's peak must
    /// exceed the tripped run's by more than **40 %** of the modelled buffer
    /// (`observed > 0.4 × modelled`) — i.e. that a large share of the
    /// buffer is really released, not that the model matches RSS. RSS is
    /// allocator- and machine-dependent (and real two-point lines hold ~2.4×
    /// their modelled bytes), so the printed observed/modelled figures are
    /// informational; any closer agreement seen on one machine is not a
    /// checked property.
    #[test]
    #[ignore = "slow (1.2M-row fixture) + RSS sampling is machine-dependent"]
    fn pass1_line_buffer_peak_is_released_when_the_ceiling_trips() {
        const N: usize = 1_200_000;
        let opt_geoms: Vec<Option<Geometry<f64>>> = (0..N)
            .map(|i| {
                let x = (i % 4000) as f64 * 0.001;
                let y = (i / 4000) as f64 * 0.001;
                Some(Geometry::LineString(LineString::from(vec![
                    (x, y),
                    (x + 0.001, y),
                ])))
            })
            .collect();
        let tin = tempfile::NamedTempFile::new().unwrap();
        let values: Vec<f64> = (0..N).map(|i| (i % 97) as f64).collect();
        write_input_with_f64(tin.path(), &opt_geoms, "rank", &values);
        drop(opt_geoms);

        let base = ConvertOptions {
            levels: LevelPlan::ZoomRange {
                min_zoom: 0,
                max_zoom: 12,
            },
            sort_key: Some("rank".to_string()),
            ..Default::default()
        };

        let (tripped, tripped_peak) = peak_rss_during(|| {
            run_pass1_for_test(
                tin.path(),
                &ConvertOptions {
                    coalesce_max_level_rows: Some(1_000), // trips in the first batch
                    ..base.clone()
                },
                PASS1_CHUNK_ROWS,
            )
        });
        assert!(tripped.coalesce.is_none(), "the ceiling must have tripped");
        drop(tripped);

        let (kept, kept_peak) = peak_rss_during(|| {
            run_pass1_for_test(
                tin.path(),
                &ConvertOptions {
                    coalesce_max_level_rows: Some(usize::MAX),
                    ..base.clone()
                },
                PASS1_CHUNK_ROWS,
            )
        });
        assert_eq!(
            kept.coalesce.as_ref().map(|c| c.geoms.len()),
            Some(N),
            "the unguarded run must collect every line"
        );
        // What the collected buffer models: one `Geometry` slot + two
        // coordinates per line (`collected_line_bytes`).
        let modelled_mib = (N as f64
            * collected_line_bytes(&Geometry::LineString(LineString::from(vec![
                (0.0, 0.0),
                (1.0, 0.0),
            ]))) as f64)
            / (1024.0 * 1024.0);
        let observed_mib = kept_peak - tripped_peak;
        println!(
            "[#449] {N} lines: tripped peak {tripped_peak:.0} MiB, collecting peak \
             {kept_peak:.0} MiB — line buffer observed {observed_mib:.0} MiB, \
             modelled {modelled_mib:.0} MiB"
        );
        // A loose fraction of the model: RSS is allocator- and
        // machine-dependent, and the collecting run's buffer is partly
        // served from arena the tripped run also touched.
        assert!(
            observed_mib > modelled_mib * 0.4,
            "a guard-tripped pass 1 still paid for the line buffer: tripped \
             {tripped_peak:.0} MiB vs collecting {kept_peak:.0} MiB — only \
             {observed_mib:.0} MiB of the modelled {modelled_mib:.0} MiB was released"
        );
    }

    /// #571: `RssSampler::start_if(false, ...)` must spawn nothing — the
    /// profiling-off path costs zero threads, zero channels, zero polling.
    /// Deliberately drives the `bool` directly rather than the
    /// `TYLERTOO_PROFILE_JSON` env var: mutating process-global env state
    /// from a `#[test]` racing other tests in the same binary would be
    /// flaky, and the production call site
    /// (`profile_json_target().is_some()`) is a one-line, untestable-by-unit
    /// translation of the env var into exactly this `bool`.
    #[test]
    fn rss_sampler_not_spawned_when_profiling_is_off() {
        assert!(
            RssSampler::start_if(false, "pass1 scan").is_none(),
            "profiling off must start no sampler thread at all"
        );
        // Same contract on the convert-side wrapper: no sampler inside means
        // `enter_phase` and `finish_sampler` are no-ops, not panics.
        let mut tracker = RssTracker::new(false, "pass1 scan");
        tracker.enter_phase("assignment+budget (winner tables)"); // must not panic
        assert!(
            tracker.finish_sampler().is_none(),
            "profiling off must produce no sampler report"
        );
    }

    /// #627: every phase the run entered — including the LAST one, which
    /// only `finish` can close — carries a `/proc/self/status` breakdown of
    /// the resident set at its boundary, and a sampled anonymous peak. Without
    /// the closing snapshot in `finish`, `writer.finish`/`finalize` (where a
    /// job's `MaxRSS` most often lands) would be the one phase with no split.
    ///
    /// Linux-only assertion: everywhere else `read_proc_status` is `None` by
    /// construction and the report is legitimately empty.
    #[test]
    fn rss_sampler_reports_a_breakdown_for_every_phase_including_the_last() {
        let sampler = RssSampler::start_if_with_interval(true, "a", Duration::from_secs(30))
            .expect("profiling_on=true always starts a sampler");
        sampler.mark_phase("b");
        sampler.mark_phase("c");
        let report = sampler.finish();

        if read_proc_status().is_none() {
            assert!(report.phase_rss_breakdown.is_empty());
            assert!(report.phase_anon_peaks_mib.is_empty());
            assert_eq!(report.true_anon_peak_mib, None);
            return;
        }
        let phases: Vec<&str> = report
            .phase_rss_breakdown
            .iter()
            .map(|(p, _)| p.as_str())
            .collect();
        assert_eq!(
            phases,
            ["a", "b", "c"],
            "every entered phase, in execution order, must have a boundary breakdown"
        );
        let anon_phases: Vec<&str> = report
            .phase_anon_peaks_mib
            .iter()
            .map(|(p, _)| p.as_str())
            .collect();
        assert_eq!(anon_phases, ["a", "b", "c"]);
        for (phase, m) in &report.phase_rss_breakdown {
            let rss = m.rss_kib.expect("VmRSS is always printed");
            let anon = m.anon_kib.expect("RssAnon is printed since Linux 4.5");
            assert!(rss > 0 && anon > 0 && anon <= rss, "{phase}: {m:?}");
            // The sampled peak folds in the boundary snapshot, so it can
            // never be below it.
            let peak = report
                .phase_anon_peaks_mib
                .iter()
                .find(|(p, _)| p == phase)
                .map(|&(_, mib)| mib)
                .expect("a phase with a snapshot has an anon peak");
            assert!(
                peak >= anon as f64 / 1024.0,
                "{phase}: anon peak {peak} MiB below its own boundary snapshot {anon} KiB"
            );
        }
        let true_anon = report.true_anon_peak_mib.expect("sampled on Linux");
        assert!(report
            .phase_anon_peaks_mib
            .iter()
            .all(|&(_, mib)| mib <= true_anon));
    }

    /// Pass 2 prices a window batch by its fan-out: the output rows per
    /// input row over the levels it feeds. Every row here wins every level,
    /// so the buffered levels fan out once per level and the streamed finest
    /// level once.
    #[test]
    fn pass2_windows_are_priced_by_their_levels_fanout() {
        let logging = crate::test_log::install();
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("in.parquet");
        let geoms: Vec<Option<geo::Geometry<f64>>> = (0..8)
            .map(|i| {
                Some(geo::Geometry::Point(geo::Point::new(
                    f64::from(i) * 40.0 - 150.0,
                    0.0,
                )))
            })
            .collect();
        crate::overview::testutil::write_input(&input, &geoms, true, None);
        crate::test_log::take_thread_lines();
        crate::overview::convert::convert_to_overviews_strategy(
            &input,
            dir.path().join("out.parquet"),
            &crate::overview::convert::ConvertOptions {
                levels: crate::overview::convert::LevelPlan::ZoomRange {
                    min_zoom: 0,
                    max_zoom: 3,
                },
                ..Default::default()
            },
            Pass2Strategy::Pipelined,
        )
        .unwrap();
        if !logging {
            return;
        }
        let lines = crate::test_log::take_thread_lines();
        // (read-ahead batch bytes, window batch bytes) of each grant: the
        // buffered levels z0..=z2 first, then the streamed z3.
        let grants: Vec<(u64, u64)> = lines
            .iter()
            .filter(|l| l.starts_with("[convert] pass 2 grants"))
            .map(|l| {
                let bytes = |after: &str| -> u64 {
                    let tail = &l[l.find(after).expect(after) + after.len()..];
                    let tail = tail.split_once(" x ").expect("a count").1;
                    tail.split(' ').next().unwrap().parse().unwrap()
                };
                (bytes("read-ahead "), bytes("window "))
            })
            .collect();
        let [(batch, buffered), (_, finest)] = grants[..] else {
            panic!("{lines:#?}");
        };
        assert_eq!((buffered, finest), (4 * batch, 2 * batch), "{lines:#?}");
    }

    /// #715: a `bounded` run spills pass 2 as LZ4, and the profile dump's
    /// sink record names that codec. `TYLERTOO_PROFILE_JSON` is process
    /// environment, so the run happens in a child with it set.
    #[test]
    fn a_bounded_run_reports_its_lz4_spill_codec() {
        const CHILD: &str = "TYLERTOO_CODEC_TEST_JSON";
        let Some(json) = std::env::var_os(CHILD) else {
            let dir = tempfile::tempdir().unwrap();
            let json = dir.path().join("profile.jsonl");
            let (_, module) = module_path!().split_once("::").expect("crate::module path");
            let name = format!("{module}::a_bounded_run_reports_its_lz4_spill_codec");
            let out =
                std::process::Command::new(std::env::current_exe().expect("test binary path"))
                    .args([name.as_str(), "--exact", "--test-threads=1", "--nocapture"])
                    .env(CHILD, &json)
                    .env("TYLERTOO_PROFILE_JSON", &json)
                    .output()
                    .expect("re-run the test binary");
            let stdout = String::from_utf8_lossy(&out.stdout);
            assert!(
                out.status.success() && stdout.contains("1 passed"),
                "{name} failed in its own process:\n{stdout}\n{}",
                String::from_utf8_lossy(&out.stderr)
            );
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("in.parquet");
        let geoms: Vec<Option<geo::Geometry<f64>>> = (0..40)
            .map(|i| Some(geo::Geometry::Point(geo::Point::new(f64::from(i), 1.0))))
            .collect();
        crate::overview::testutil::write_input(&input, &geoms, true, None);
        crate::overview::convert::convert_to_overviews_strategy(
            &input,
            dir.path().join("out.parquet"),
            &crate::overview::convert::ConvertOptions {
                levels: crate::overview::convert::LevelPlan::ZoomRange {
                    min_zoom: 0,
                    max_zoom: 4,
                },
                profile: MemoryProfile::Bounded,
                ..Default::default()
            },
            Pass2Strategy::Pipelined,
        )
        .unwrap();
        let contents = std::fs::read_to_string(json).expect("the profile dump");
        let line: serde_json::Value =
            serde_json::from_str(contents.lines().next().expect("a convert line")).unwrap();
        assert_eq!(line["pass2"]["sink"]["spill_codec"], "lz4", "{line}");
    }

    /// #848: list properties whose row groups hold more repeated values than
    /// one decoded batch may (Overture segments: 86 list leaves) must not
    /// read pass 2 one row per batch. Each one-row output batch carries the
    /// schema's whole fixed Arrow overhead, so a 38 MB input buffered 55 KB
    /// per row (262 KB resident) and was OOM-killed at 118 GB. Dense
    /// coalescing lines, the issue's shape; the decode ceiling is scaled
    /// down (`TYLERTOO_BYTE_ARRAY_LIMIT_BYTES`) and the batches are counted
    /// in the profile dump, both process environment, so the run happens in
    /// a child.
    #[cfg(feature = "testing")]
    #[test]
    fn list_heavy_lines_are_not_buffered_one_row_per_batch() {
        use arrow_array::builder::{Int64Builder, ListBuilder};
        const CHILD: &str = "TYLERTOO_848_TEST_JSON";
        let Some(json) = std::env::var_os(CHILD) else {
            let dir = tempfile::tempdir().unwrap();
            let (_, module) = module_path!().split_once("::").expect("crate::module path");
            let name = format!("{module}::list_heavy_lines_are_not_buffered_one_row_per_batch");
            let out =
                std::process::Command::new(std::env::current_exe().expect("test binary path"))
                    .args([name.as_str(), "--exact", "--test-threads=1", "--nocapture"])
                    .env(CHILD, dir.path().join("profile.jsonl"))
                    .env("TYLERTOO_PROFILE_JSON", dir.path().join("profile.jsonl"))
                    .env("TYLERTOO_BYTE_ARRAY_LIMIT_BYTES", "16384")
                    .output()
                    .expect("re-run the test binary");
            let stdout = String::from_utf8_lossy(&out.stdout);
            assert!(
                out.status.success() && stdout.contains("1 passed"),
                "{name} failed in its own process:\n{stdout}\n{}",
                String::from_utf8_lossy(&out.stderr)
            );
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("in.parquet");
        // 40 roads of 50 two-point segments end to end: every segment chains.
        let geoms: Vec<Option<geo::Geometry<f64>>> = (0..40)
            .flat_map(|road| {
                (0..50).map(move |s| {
                    let (x, y) = (f64::from(s) * 0.01, f64::from(road) * 0.1);
                    Some(geo::Geometry::LineString(geo::LineString::from(vec![
                        (x, y),
                        (x + 0.01, y),
                    ])))
                })
            })
            .collect();
        // 8 values per row: 144 KB of repeated values in the one row group,
        // past the 32 KiB the scaled ceiling lets one batch decode.
        let mut tags = ListBuilder::new(Int64Builder::new());
        for i in 0..geoms.len() as i64 {
            tags.values().append_slice(&[i; 8]);
            tags.append(true);
        }
        let tags = tags.finish();
        crate::overview::testutil::write_input_columns(
            &input,
            &geoms,
            true,
            vec![(
                Field::new("tags", tags.data_type().clone(), true),
                Arc::new(tags),
            )],
        );
        crate::overview::convert::convert_to_overviews(
            &input,
            dir.path().join("out.parquet"),
            &crate::overview::convert::ConvertOptions {
                levels: crate::overview::convert::LevelPlan::ZoomRange {
                    min_zoom: 0,
                    max_zoom: 14,
                },
                ..Default::default()
            },
        )
        .unwrap();
        let contents = std::fs::read_to_string(json).expect("the profile dump");
        let line: serde_json::Value =
            serde_json::from_str(contents.lines().next().expect("a convert line")).unwrap();
        // Decoded one row at a time, joined up to the scaled 16 KiB byte
        // bound: 86 batches. Yielded one row per batch, it was 2,000.
        let batches = line["pass2"]["windows"]["batches"].as_u64().unwrap();
        assert!(
            batches <= 200,
            "{batches} pass-2 batches for 2,000 rows: {line}"
        );
    }

    /// Runs the named test of this module alone in a child process. Returns
    /// `true` inside that child, where the caller runs its body, and `false`
    /// in the parent once the child has passed.
    ///
    /// RSS is per process. `cargo test --lib` (the Check job) runs every lib
    /// test as a thread of one process, so another test that frees memory
    /// mid-window shrinks the gap between a boundary sample and the sampled
    /// peak below the margin these tests assert (#651). Process CPU time
    /// has the same problem: other tests' threads count toward a phase's
    /// `effective_cores` (#810). nextest already
    /// gives each test its own process; the re-exec is harmless there.
    fn run_alone(test: &str) -> bool {
        run_alone_in(module_path!(), test)
    }

    /// [`run_alone`] for a test of another module: `module` is its
    /// `module_path!()`.
    pub(in crate::overview) fn run_alone_in(module: &str, test: &str) -> bool {
        const CHILD: &str = "TYLERTOO_RSS_TEST_CHILD";
        if std::env::var_os(CHILD).is_some() {
            return true;
        }
        let (_, module) = module.split_once("::").expect("crate::module path");
        let name = format!("{module}::{test}");
        let out = std::process::Command::new(std::env::current_exe().expect("test binary path"))
            .args([name.as_str(), "--exact", "--test-threads=1", "--nocapture"])
            .env(CHILD, "1")
            .output()
            .expect("re-run the test binary");
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            out.status.success() && stdout.contains("1 passed"),
            "{name} failed in its own process:\n{stdout}\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
        false
    }

    /// #627: the anonymous peak is SAMPLED, not a boundary snapshot. An
    /// allocation that lives and dies inside one phase is invisible to the
    /// end-of-phase breakdown but must show in `phase_anon_peaks_mib` —
    /// the number an operator sizes a job from.
    #[test]
    fn rss_sampler_anon_peak_catches_an_allocation_the_boundary_snapshot_misses() {
        if !run_alone("rss_sampler_anon_peak_catches_an_allocation_the_boundary_snapshot_misses") {
            return;
        }
        if read_proc_status().and_then(|m| m.anon_kib).is_none() {
            return; // no RssAnon on this platform
        }
        let sampler = RssSampler::start_if_with_interval(true, "phase-a", Duration::from_millis(5))
            .expect("profiling_on=true always starts a sampler");
        const ALLOC_MIB: usize = 200;
        let mut buf = vec![0u8; ALLOC_MIB * 1024 * 1024];
        for chunk in buf.chunks_mut(4096) {
            chunk[0] = 1;
        }
        std::thread::sleep(Duration::from_millis(60));
        drop(buf);
        std::thread::sleep(Duration::from_millis(20));
        sampler.mark_phase("phase-b");
        let report = sampler.finish();

        let peak = report
            .phase_anon_peaks_mib
            .iter()
            .find(|(p, _)| p == "phase-a")
            .map(|&(_, mib)| mib)
            .expect("phase-a has an anon peak");
        let snapshot_mib = report
            .phase_rss_breakdown
            .iter()
            .find(|(p, _)| p == "phase-a")
            .and_then(|(_, m)| m.anon_kib)
            .expect("phase-a has a boundary snapshot") as f64
            / 1024.0;
        // glibc returns a 200 MiB block with munmap, so the end-of-phase
        // snapshot no longer holds it.
        assert!(
            snapshot_mib < peak - 150.0,
            "boundary snapshot ({snapshot_mib:.0} MiB anon) should sit well below the \
             sampled anon peak ({peak:.0} MiB): the snapshot alone would have missed it"
        );
        assert!(report.true_anon_peak_mib.is_some_and(|t| t >= peak));
    }

    /// #627: a phase closed twice (`mark_phase` with the phase unchanged)
    /// keeps ONE entry per phase in every per-phase list — not a duplicate
    /// key that would collide in the JSON object.
    #[test]
    fn rss_sampler_keeps_one_entry_per_phase_when_a_phase_is_closed_twice() {
        let sampler = RssSampler::start_if_with_interval(true, "a", Duration::from_secs(30))
            .expect("profiling_on=true always starts a sampler");
        sampler.mark_phase("a");
        sampler.mark_phase("a");
        sampler.mark_phase("b");
        let report = sampler.finish();

        fn names<T>(list: &[(String, T)]) -> Vec<&str> {
            list.iter().map(|(p, _)| p.as_str()).collect()
        }
        if read_proc_status().is_some() {
            assert_eq!(names(&report.phase_rss_breakdown), ["a", "b"]);
            assert_eq!(names(&report.phase_anon_peaks_mib), ["a", "b"]);
        }
        if read_cgroup_mem().is_some() {
            assert_eq!(names(&report.phase_cgroup), ["a", "b"]);
        } else {
            assert!(report.phase_cgroup.is_empty(), "no v2 cgroup, no entries");
        }
    }

    /// #627: the sampler's JSON carries the sampled anonymous peaks, the
    /// boundary breakdown and the cgroup figures under their documented keys
    /// — always as objects (empty at worst), never as nulls or zeroes.
    #[test]
    fn rss_sampler_json_carries_the_627_keys() {
        let sampler =
            RssSampler::start_if_with_interval(true, "pass1 scan", Duration::from_secs(30))
                .expect("profiling_on=true always starts a sampler");
        sampler.mark_phase("pass2 (output sink)");
        let report = sampler.finish();
        let have_status = !report.phase_rss_breakdown.is_empty();
        let have_cgroup = !report.phase_cgroup.is_empty();
        let v = rss_sampler_json(&Some(report));

        for key in [
            "phase_anon_peaks_mib",
            "phase_rss_breakdown",
            "phase_cgroup",
        ] {
            assert!(v[key].is_object(), "{key} must always be an object: {v}");
        }
        assert!(
            v.as_object().unwrap().contains_key("true_anon_peak_mib"),
            "true_anon_peak_mib must be present (null when unknown): {v}"
        );
        if have_status {
            let b = &v["phase_rss_breakdown"]["pass1 scan"];
            for key in ["rss_kib", "anon_kib", "file_kib", "shmem_kib", "swap_kib"] {
                assert!(b.as_object().unwrap().contains_key(key), "{key}: {v}");
            }
            assert!(v["phase_anon_peaks_mib"]["pass1 scan"].as_f64().is_some());
            assert!(v["true_anon_peak_mib"].as_f64().is_some());
        } else {
            assert!(v["phase_rss_breakdown"].as_object().unwrap().is_empty());
            assert!(v["true_anon_peak_mib"].is_null());
        }
        if have_cgroup {
            let c = &v["phase_cgroup"]["pass1 scan"];
            for key in [
                "memory_current_bytes",
                "memory_peak_bytes",
                "anon_bytes",
                "file_bytes",
                "file_dirty_bytes",
                "file_writeback_bytes",
                "shmem_bytes",
            ] {
                assert!(c.as_object().unwrap().contains_key(key), "{key}: {v}");
            }
        } else {
            assert!(v["phase_cgroup"].as_object().unwrap().is_empty());
        }
    }

    /// Fixed CPU work (not a timed spin), so a descheduled thread does the
    /// same work later instead of less of it.
    fn spin(units: u64) -> u64 {
        let mut x = 0u64;
        for i in 0..units * 1_000_000 {
            x = x.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(i);
        }
        std::hint::black_box(x)
    }

    fn usage<'r>(report: &'r RssSamplerReport, phase: &str) -> &'r PhaseUsage {
        &report
            .phase_usage
            .iter()
            .find(|(p, _)| p == phase)
            .unwrap_or_else(|| panic!("no usage entry for {phase}"))
            .1
    }

    /// Convert's `peak_rss_mib` includes a spike that rises and falls
    /// between two boundaries, which the boundary samples cannot see.
    #[cfg(target_os = "linux")]
    #[test]
    fn convert_peak_rss_includes_a_spike_between_boundaries() {
        if !run_alone("convert_peak_rss_includes_a_spike_between_boundaries") {
            return;
        }
        let rss = RssTracker::new(true, "spike");
        if !rss.hwm_reset {
            return; // VmHWM not restartable here: only the sampler sees spikes.
        }
        let before = super::super::procmem::read_proc_status()
            .and_then(|m| m.rss_kib)
            .expect("Linux reports RSS") as f64
            / 1024.0;
        let spike = vec![1u8; 256 << 20];
        std::hint::black_box(&spike);
        drop(spike);
        let (peak, _) = finish_convert_rss(rss);
        let peak = peak.expect("Linux reports a peak");
        assert!(
            peak >= before + 200.0,
            "peak {peak} MiB misses a 256 MiB spike over {before} MiB"
        );
    }

    /// Without a reset of this run's `VmHWM`, convert's peak ignores it: the
    /// process's earlier peak is not this conversion's.
    #[test]
    fn convert_peak_rss_ignores_a_vmhwm_it_did_not_reset() {
        let mut rss = RssTracker::with_sampler(None);
        rss.boundary_peak_mib = Some(1.0);
        assert_eq!(finish_convert_rss(rss).0, Some(1.0));
    }

    /// #810: every phase gets its CPU and wall deltas from the boundaries,
    /// in run order, and the tick records a timeline.
    #[test]
    fn rss_sampler_reports_per_phase_cpu_and_a_timeline() {
        if !run_alone("rss_sampler_reports_per_phase_cpu_and_a_timeline") {
            return;
        }
        let sampler = RssSampler::start_if_with_interval(true, "spin", Duration::from_millis(10))
            .expect("profiling_on=true always starts a sampler");
        spin(100);
        sampler.mark_phase("sleep");
        std::thread::sleep(Duration::from_millis(150));
        let report = sampler.finish();

        let names: Vec<&str> = report.phase_usage.iter().map(|(p, _)| p.as_str()).collect();
        assert_eq!(names, ["spin", "sleep"]);
        let (spun, slept) = (usage(&report, "spin"), usage(&report, "sleep"));
        assert!(spun.wall_secs > 0.0 && slept.wall_secs >= 0.15);
        if cfg!(unix) {
            assert!(spun.cpu_secs().unwrap() > 0.0);
            // Relative, not a fixed floor: a loaded CI runner can preempt the
            // spinning thread for half the phase (macOS: 0.61 CPU s in 1.26 s).
            assert!(
                spun.effective_cores().unwrap() > slept.effective_cores().unwrap(),
                "a spinning thread keeps more cores busy than a sleeping one: {spun:?} vs {slept:?}"
            );
            assert!(
                slept.effective_cores().unwrap() < 0.5,
                "a sleeping thread is ~0 cores busy: {slept:?}"
            );
        }
        assert_eq!(spun.io.is_some(), read_proc_io().is_some());

        assert!(report.timeline.len() >= 2, "{:?}", report.timeline.len());
        for w in report.timeline.windows(2) {
            assert!(w[1].t_secs >= w[0].t_secs, "timeline t must not go back");
            if let (Some(a), Some(b)) = (w[0].cpu_secs, w[1].cpu_secs) {
                assert!(b >= a, "timeline CPU must not go back");
            }
        }
    }

    /// #810 injected regression: the same CPU work run on a 1-thread pool
    /// instead of a wide one shows up as a drop in the phase's
    /// `effective_cores`, the signal the effective-cores gate reads.
    ///
    /// Load-independent where it can be: a 1-thread pool never keeps more
    /// than one core busy, and it does keep some busy, whatever else runs.
    /// The pool's CPU time must match the same work done on this thread
    /// (CPU time, unlike wall, does not depend on load), which catches a
    /// counter that misses the pool's threads. Only the wide-vs-serial
    /// comparison needs spare cores, so it runs only with 4+ of them, and
    /// only asks that wide beat serial.
    #[test]
    fn effective_cores_drop_when_work_is_serialized() {
        if !cfg!(unix) {
            eprintln!("Skipping: needs getrusage");
            return;
        }
        if !run_alone("effective_cores_drop_when_work_is_serialized") {
            return;
        }
        let cores = std::thread::available_parallelism().map_or(1, std::num::NonZero::get);
        let width = cores.clamp(2, 4);
        let work = |threads: usize| {
            let pool = rayon::ThreadPoolBuilder::new()
                .num_threads(threads)
                .build()
                .expect("pool");
            pool.install(|| {
                (0..width * 4)
                    .into_par_iter()
                    .map(|_| spin(25))
                    .reduce(|| 0, u64::wrapping_add)
            });
        };
        let sampler = RssSampler::start_if_with_interval(true, "here", Duration::from_secs(30))
            .expect("profiling_on=true always starts a sampler");
        (0..width * 4).for_each(|_| {
            spin(25);
        });
        sampler.mark_phase("wide");
        work(width);
        sampler.mark_phase("serial");
        work(1);
        let report = sampler.finish();
        let here_cpu = usage(&report, "here").cpu_secs().unwrap();
        let serial_cpu = usage(&report, "serial").cpu_secs().unwrap();
        assert!(
            serial_cpu > 0.5 * here_cpu,
            "the pool's CPU ({serial_cpu:.2}s) must count like the same work on this \
             thread ({here_cpu:.2}s)"
        );
        let wide = usage(&report, "wide").effective_cores().unwrap();
        let serial = usage(&report, "serial").effective_cores().unwrap();
        assert!(
            serial > 0.0 && serial <= 1.2,
            "a 1-thread pool keeps between 0 and 1 core busy: serial {serial:.2}"
        );
        if cores >= 4 {
            assert!(
                wide > serial,
                "serializing the work must lower effective_cores: wide {wide:.2}, \
                 serial {serial:.2}"
            );
        }
    }

    /// #810: the JSON carries the per-phase saturation fields in run order,
    /// with stage core-seconds credited to their phase.
    #[test]
    fn rss_sampler_json_carries_the_810_keys() {
        let sampler =
            RssSampler::start_if_with_interval(true, "pass1 scan", Duration::from_millis(5))
                .expect("profiling_on=true always starts a sampler");
        spin(30);
        sampler.mark_phase("pass2 (output sink)");
        spin(10);
        let mut report = sampler.finish();
        let cpu = usage(&report, "pass1 scan").cpu_secs();
        report.credit_stage_secs("pass1 scan", 0.001);
        report.credit_stage_secs("no such phase", 5.0);
        let v = rss_sampler_json(&Some(report));

        assert_eq!(
            v["phase_order"],
            serde_json::json!(["pass1 scan", "pass2 (output sink)"])
        );
        let p = &v["phases"]["pass1 scan"];
        for key in [
            "wall_secs",
            "cpu_user_secs",
            "cpu_sys_secs",
            "effective_cores",
            "utilization",
            "stage_secs",
            "unattributed_core_secs",
            "read_bytes",
            "write_bytes",
        ] {
            assert!(p.as_object().unwrap().contains_key(key), "{key}: {v}");
        }
        assert_eq!(p["stage_secs"], 0.001);
        assert_eq!(v["phases"]["pass2 (output sink)"]["stage_secs"], 0.0);
        if let Some(cpu) = cpu {
            let un = p["unattributed_core_secs"].as_f64().unwrap();
            assert!((un - (cpu - 0.001)).abs() < 1e-9, "{v}");
            let eff = p["effective_cores"].as_f64().unwrap();
            let threads = rayon::current_num_threads() as f64;
            assert!((p["utilization"].as_f64().unwrap() - eff / threads).abs() < 1e-9);
        }
        let row = &v["timeline"][0];
        // #876 added the tile trace's busy column (null when untraced).
        assert_eq!(row.as_array().map(Vec::len), Some(7), "{v}");
    }

    /// #810: each stage sum counts every disjoint stage exactly once. Each
    /// stage gets its own power of two, so a stage counted twice, or one
    /// left out, changes the sum. `fill_encode` (inside `encode`'s window)
    /// and `group_commit_wait` (waiting, not work) must not count at all.
    #[test]
    fn stage_core_secs_count_each_stage_once() {
        let p = |i: i32| 2f64.powi(i);
        let pass1 = Pass1StageSecs {
            read: p(0),
            decode: p(1),
            scan: p(2),
            keys: p(3),
            assemble: p(4),
            junctions: p(5),
        };
        assert_eq!(pass1.core_secs(), p(6) - 1.0);
        let pass2 = Pass2StageSecs {
            read: p(0),
            decode: p(1),
            simplify: p(2),
            build: p(3),
            drain: p(4),
            spill_write: p(5),
            writer_busy: p(6),
        };
        assert_eq!(pass2.core_secs(), p(7) - 1.0);
        let export = ExportStageSecs {
            band_read: p(0),
            decode: p(1),
            clip: p(2),
            encode: p(3),
            spill_write: p(4),
            spill_read: p(5),
            spool_write: p(6),
            checkpoint: p(7),
            scan_read: p(8),
            scan_decode: p(9),
            scan_size: p(10),
            fill_seed: p(11),
            fill_simplify: p(12),
            fill_union: p(13),
            fill_squares: p(14),
            fill_encode: p(15),
            group_commit_wait: p(16),
        };
        assert_eq!(export.core_secs(), p(15) - 1.0);
    }

    /// #810: a long run's timeline stays bounded: past the cap, every other
    /// sample is dropped and the stride doubles.
    #[test]
    fn timeline_decimates_past_its_cap() {
        let mut tl = Timeline::default();
        let sample = |t| TimelineSample {
            t_secs: t,
            cpu_secs: None,
            rss_bytes: None,
            io: None,
            busy: None,
        };
        for i in 0..TIMELINE_CAP * 3 {
            tl.push(sample(i as f64));
        }
        assert!(tl.samples.len() <= TIMELINE_CAP);
        assert!(tl.samples.len() >= TIMELINE_CAP / 2);
        assert_eq!(tl.samples[0].t_secs, 0.0);
        let step = tl.samples[1].t_secs - tl.samples[0].t_secs;
        assert!(tl
            .samples
            .windows(2)
            .all(|w| w[1].t_secs - w[0].t_secs == step));
    }

    /// #571 review: stopping the sampler must not wait out a full poll
    /// interval. `finish` (and `Drop`, on an early `?` return) joins the
    /// thread; a thread parked in a plain `sleep(interval)` held every
    /// profiled convert and export up to 250 ms past its last phase, time
    /// that also leaked into the run's own `duration_secs`.
    #[test]
    fn rss_sampler_stops_without_waiting_out_the_interval() {
        let long = Duration::from_secs(30);
        let sampler = RssSampler::start_if_with_interval(true, "a", long)
            .expect("profiling_on=true always starts a sampler");
        std::thread::sleep(Duration::from_millis(20));
        let t = Instant::now();
        let _ = sampler.finish();
        assert!(
            t.elapsed() < Duration::from_secs(2),
            "finish took {:?}: it waited out the {long:?} poll interval",
            t.elapsed()
        );

        let sampler = RssSampler::start_if_with_interval(true, "a", long)
            .expect("profiling_on=true always starts a sampler");
        std::thread::sleep(Duration::from_millis(20));
        let t = Instant::now();
        drop(sampler);
        assert!(
            t.elapsed() < Duration::from_secs(2),
            "drop took {:?}: it waited out the {long:?} poll interval",
            t.elapsed()
        );
    }

    /// #571 review: every phase the run entered must appear in
    /// `phase_peaks_mib`, even one shorter than the poll interval. Before
    /// the fix a phase got an entry only if a background tick happened to
    /// land inside it, so a sub-interval phase (every phase of a small run,
    /// or a quick `writer.finish`) silently vanished from the dump.
    #[test]
    fn rss_sampler_reports_every_entered_phase_even_when_shorter_than_the_interval() {
        let sampler = RssSampler::start_if_with_interval(true, "a", Duration::from_secs(30))
            .expect("profiling_on=true always starts a sampler");
        sampler.mark_phase("b");
        sampler.mark_phase("c");
        let report = sampler.finish();
        if current_rss_mib().is_none() {
            return; // platform cannot report RSS: nothing is sampled at all
        }
        let phases: Vec<&str> = report
            .phase_peaks_mib
            .iter()
            .map(|(p, _)| p.as_str())
            .collect();
        assert_eq!(phases, ["a", "b", "c"]);
        let max = report
            .phase_peaks_mib
            .iter()
            .map(|&(_, m)| m)
            .fold(0.0, f64::max);
        assert_eq!(
            report.true_peak_mib, max,
            "the true peak is the max over every phase's samples"
        );
    }

    /// #571 review: the continuous sampler's `true_peak_mib` must never
    /// sit below the boundary-sampled `peak_rss_mib` it is reported next to.
    /// Before the fix the two sample sets were disjoint: a boundary sample
    /// taken between two background ticks (any run shorter than the
    /// interval, or a spike the boundary happened to land on) could exceed
    /// the "true" peak, and `context/PROFILING.md` had to tell readers the two
    /// numbers were not comparable.
    #[test]
    fn rss_tracker_true_peak_is_never_below_the_boundary_peak() {
        let sampler = RssSampler::start_if_with_interval(true, "a", Duration::from_secs(30))
            .expect("profiling_on=true always starts a sampler");
        // Let the spawn-time tick land first, so the allocation below
        // happens strictly between background samples.
        std::thread::sleep(Duration::from_millis(50));
        let mut tracker = RssTracker::with_sampler(Some(sampler));

        const ALLOC_MIB: usize = 200;
        let mut buf = vec![0u8; ALLOC_MIB * 1024 * 1024];
        for chunk in buf.chunks_mut(4096) {
            chunk[0] = 1;
        }
        tracker.log_phase("a"); // boundary sample sees the buffer
        drop(buf);

        let boundary = tracker.boundary_peak_mib;
        let report = tracker
            .finish_sampler()
            .expect("a started sampler always reports");
        if let Some(boundary) = boundary {
            assert!(
                report.true_peak_mib >= boundary,
                "true_peak_mib ({:.0} MiB) fell below the boundary peak \
                 ({boundary:.0} MiB)",
                report.true_peak_mib
            );
        }
    }

    /// #571: the background sampler must observe a peak that lives and dies
    /// entirely BETWEEN two phase boundaries — exactly the gap that made
    /// `[rss] convert peak` under-report the #449 coalescing peak by ~3 GiB
    /// on a real run. Uses a short poll interval (the test seam) so a
    /// deliberate ~200 MiB allocation, held only briefly, is reliably
    /// sampled without waiting out the production 250 ms cadence.
    #[test]
    fn rss_sampler_catches_a_peak_that_lives_and_dies_inside_one_phase() {
        if !run_alone("rss_sampler_catches_a_peak_that_lives_and_dies_inside_one_phase") {
            return;
        }
        let sampler = RssSampler::start_if_with_interval(true, "phase-a", Duration::from_millis(5))
            .expect("profiling_on=true always starts a sampler");

        // What a BOUNDARY sample taken right before the allocation would see.
        let before_mib = current_rss_mib();

        // A single large allocation, touched (not just zeroed-and-lazily-
        // mapped) so it is real committed RSS, held just long enough for
        // several 5ms samples to land, then dropped before the phase ends —
        // i.e. it never crosses a boundary sample on either side.
        const ALLOC_MIB: usize = 200;
        let mut buf = vec![0u8; ALLOC_MIB * 1024 * 1024];
        for chunk in buf.chunks_mut(4096) {
            chunk[0] = 1;
        }
        std::thread::sleep(Duration::from_millis(60));
        drop(buf);
        std::thread::sleep(Duration::from_millis(20)); // let RSS settle back down

        // What a BOUNDARY sample taken right after would see — the buffer is
        // already freed.
        let after_mib = current_rss_mib();

        sampler.mark_phase("phase-b");
        let report = sampler.finish();
        let phase_a_peak = report
            .phase_peaks_mib
            .iter()
            .find(|(p, _)| p == "phase-a")
            .map(|&(_, mib)| mib)
            .expect("phase-a must have at least one sample");

        if let (Some(before), Some(after)) = (before_mib, after_mib) {
            // The two "boundary" samples bracket the allocation but never see
            // it — this is the exact defect #571 fixes.
            assert!(
                before < phase_a_peak - 50.0,
                "before-allocation sample ({before:.0} MiB) should sit well \
                 below the sampler's phase-a peak ({phase_a_peak:.0} MiB)"
            );
            // Whether the freed pages leave RSS at once is the allocator's
            // call, not the sampler's: glibc returns a 200 MiB block with
            // munmap, but macOS's allocator keeps it resident (CI saw the
            // after-free sample still at the peak). Asserted only on Linux.
            if cfg!(target_os = "linux") {
                assert!(
                    after < phase_a_peak - 50.0,
                    "after-free sample ({after:.0} MiB) should sit well below \
                     the sampler's phase-a peak ({phase_a_peak:.0} MiB) — \
                     boundary sampling alone would have missed the whole \
                     allocation"
                );
            }
        }
        assert!(
            report.true_peak_mib >= phase_a_peak,
            "the whole-run true peak must be at least the one phase's peak"
        );
    }

    /// #460: nulls, non-finite geometries, and attribute-filtered rows are
    /// interleaved so at least one of every skip category lands in the
    /// middle of a chunk (`chunk_rows: 3`) as well as straddling a chunk
    /// boundary and a batch boundary (`read_batch_size: 5`). Every kept
    /// feature's global row `index` — the thing `Priority::beats`'s
    /// `stable_hash(index)` tie-break depends on — must match the serial
    /// (`usize::MAX` chunk) run exactly.
    #[test]
    fn pass1_chunking_preserves_row_indices_with_skipped_geometries() {
        let mut geoms: Vec<Option<Geometry<f64>>> = Vec::new();
        let mut values: Vec<f64> = Vec::new();
        for i in 0..24 {
            match i % 6 {
                // Null geometry: skipped (H4), row index still advances.
                0 => {
                    geoms.push(None);
                    values.push(10.0);
                }
                // Non-finite coordinate: `scan_feature` rejects it, skipped.
                1 => {
                    geoms.push(Some(Geometry::Point(Point::new(f64::NAN, 1.0))));
                    values.push(10.0);
                }
                // Valid geometry, but the attribute filter drops it (rank <=
                // 5): NOT counted in `skipped_rows`, but still no feature.
                2 => {
                    geoms.push(Some(Geometry::Point(Point::new(i as f64, i as f64 * 0.5))));
                    values.push(1.0);
                }
                // Valid, kept.
                _ => {
                    geoms.push(Some(Geometry::Point(Point::new(
                        i as f64 * 2.0,
                        -(i as f64),
                    ))));
                    values.push(10.0);
                }
            }
        }

        let tin = tempfile::NamedTempFile::new().unwrap();
        write_input_with_f64(tin.path(), &geoms, "rank", &values);

        const READ_BATCH_SIZE: usize = 5;
        const CHUNK_ROWS: usize = 3;
        let options = ConvertOptions {
            levels: LevelPlan::ZoomRange {
                min_zoom: 1,
                max_zoom: 8,
            },
            filter: Some("rank > 5.0".to_string()),
            read_batch_size: READ_BATCH_SIZE,
            ..Default::default()
        };

        let n = geoms.len();
        let serial = run_pass1_for_test(tin.path(), &options, usize::MAX);
        let chunked = run_pass1_for_test(tin.path(), &options, CHUNK_ROWS);

        assert_pass1_outputs_eq(&serial, &chunked);

        // Sanity: the fixture actually exercises all three skip categories,
        // so the equivalence assertion above is meaningful, not vacuous.
        assert!(
            serial.skipped_rows > 0,
            "fixture must include null/non-finite rows"
        );
        assert!(
            serial.features.len() + serial.skipped_rows < serial.num_rows,
            "fixture must also include attribute-filtered rows (not counted \
             in skipped_rows)"
        );

        // Guard against the comparison above going vacuous (#460 review).
        let serial_chunks = total_pass1_chunks(n, READ_BATCH_SIZE, usize::MAX);
        let chunked_chunks = total_pass1_chunks(n, READ_BATCH_SIZE, CHUNK_ROWS);
        assert!(
            chunked_chunks > serial_chunks,
            "chunk_rows={CHUNK_ROWS} must produce more chunks than \
             chunk_rows=usize::MAX (one per batch): serial={serial_chunks} \
             chunked={chunked_chunks} over {n} rows / {READ_BATCH_SIZE}-row \
             batches"
        );
    }
    /// Hand-built GeoParquet with a WKB geometry column whose value at
    /// `bad_row` is a zero-length (undecodable) payload and whose every other
    /// row is a valid point — the only way to force a geometry DECODE error
    /// at a chosen row index (the geoarrow builder `write_input*` uses cannot
    /// emit a corrupt value). Mirrors `hostile::empty_wkb_value_errors_typed`.
    fn write_input_with_corrupt_wkb(path: &Path, n: usize, bad_row: usize) {
        use arrow_array::{BinaryArray, Int64Array};
        use arrow_schema::DataType;
        use std::sync::Arc;
        use tylertoo_io::test_support::ArrowWriter;
        use tylertoo_io::KeyValue;

        fn point_wkb(x: f64, y: f64) -> Vec<u8> {
            let mut v = Vec::with_capacity(21);
            v.push(1u8); // little-endian
            v.extend_from_slice(&1u32.to_le_bytes()); // wkbPoint
            v.extend_from_slice(&x.to_le_bytes());
            v.extend_from_slice(&y.to_le_bytes());
            v
        }

        let payloads: Vec<Vec<u8>> = (0..n)
            .map(|i| {
                if i == bad_row {
                    Vec::new()
                } else {
                    point_wkb((i % 179) as f64 * 0.5 - 40.0, (i % 83) as f64 * 0.5 - 20.0)
                }
            })
            .collect();

        let mut md = std::collections::HashMap::new();
        md.insert(
            "ARROW:extension:name".to_string(),
            "geoarrow.wkb".to_string(),
        );
        let geom_field = Field::new("geometry", DataType::Binary, true).with_metadata(md);
        let schema = Arc::new(Schema::new(vec![
            Arc::new(Field::new("id", DataType::Int64, false)),
            Arc::new(geom_field),
        ]));
        let batch = RecordBatch::try_new(
            schema.clone(),
            vec![
                Arc::new(Int64Array::from((0..n as i64).collect::<Vec<_>>())),
                Arc::new(BinaryArray::from_iter_values(payloads.iter())),
            ],
        )
        .unwrap();

        let file = std::fs::File::create(path).unwrap();
        let mut writer = ArrowWriter::try_new(file, schema, None).unwrap();
        writer.write(&batch).unwrap();
        writer.append_key_value_metadata(KeyValue::new(
            "geo".to_string(),
            r#"{"version":"1.1.0","primary_column":"geometry","columns":{"geometry":{"encoding":"WKB","geometry_types":[]}}}"#
                .to_string(),
        ));
        writer.close().unwrap();
    }

    /// #460 review (S3-a): a geometry decode failure must name the row range
    /// it came from in GLOBAL row terms. `scan_chunk` sees a sliced column,
    /// so the index `batch_processor` formats is chunk-local — row 1500 of a
    /// 3000-row input reported as "index 476" (1024 + 476) before the fix,
    /// which sends a user looking at the wrong row of their file.
    #[test]
    fn pass1_decode_error_names_global_row_range() {
        const N: usize = 3000;
        const BAD_ROW: usize = 1500;
        const CHUNK_ROWS: usize = 1024;

        let tin = tempfile::NamedTempFile::new().unwrap();
        write_input_with_corrupt_wkb(tin.path(), N, BAD_ROW);

        let options = ConvertOptions {
            levels: LevelPlan::ZoomRange {
                min_zoom: 1,
                max_zoom: 6,
            },
            read_batch_size: 8192, // one batch: the chunk base is the only offset
            ..Default::default()
        };
        let source = ConvertSource::resolve_path(tin.path()).unwrap();
        let pre = preflight(
            &source,
            &options,
            &crate::diagnostics::Diagnostics::default(),
            None,
        )
        .unwrap();
        let res = scan_fixture(
            &source,
            &pre,
            CHUNK_ROWS,
            &crate::diagnostics::Diagnostics::default(),
        );
        let err = match res {
            Err(e) => e,
            Ok(_) => panic!("a zero-length WKB value must fail the pass-1 decode"),
        };
        let msg = err.to_string();

        // The chunk holding row 1500 is rows 1024..2048 of the file.
        let lo = BAD_ROW - BAD_ROW % CHUNK_ROWS;
        let hi = (lo + CHUNK_ROWS).min(N);
        assert!(
            msg.contains(&format!("rows {lo}..{hi}")),
            "decode error must name the global row range {lo}..{hi}; got: {msg}"
        );
        // The range must actually localize the failure (one chunk, and the
        // bad row inside it) — "rows 0..3000" would satisfy the substring
        // above while telling the user nothing.
        assert!(hi - lo <= CHUNK_ROWS && (lo..hi).contains(&BAD_ROW));
        // The chunk-local index the underlying decoder reports is left as-is
        // on purpose (rebasing it would put row arithmetic back inside
        // `scan_chunk`); the range prefix is what makes it interpretable.
        assert!(
            msg.contains(&format!("index {}", BAD_ROW - lo)),
            "expected the (chunk-local) decoder index to survive the wrap; got: {msg}"
        );
    }

    fn ranking_provenance() -> RankingProvenance {
        RankingProvenance {
            mode: "size-fallback".to_string(),
            column: None,
            ranks: None,
            unknown_rank: None,
        }
    }

    fn three_levels() -> Vec<LevelSpec> {
        vec![
            LevelSpec::new(100.0, Some(2)),
            LevelSpec::new(50.0, Some(4)),
            LevelSpec::new(10.0, Some(6)),
        ]
    }

    /// #507: when the projected row-group count already fits the ceiling,
    /// `--row-group-size` passes through unchanged.
    #[test]
    fn build_writer_options_leaves_cap_alone_when_it_fits() {
        let options = ConvertOptions::default();
        let counts = [10usize, 10, 10];
        let opts = build_writer_options_with_ceiling(
            three_levels(),
            &[100.0, 50.0, 10.0],
            &counts,
            WriterProvenance {
                ranking_provenance: ranking_provenance(),
                renames: &[],
            },
            &options,
            32_000,
            &crate::diagnostics::Diagnostics::default(),
        )
        .unwrap();
        assert_eq!(opts.max_row_group_size, options.max_row_group_size);
    }

    /// #507's core scenario: a base cap that would blow the (mocked, tiny)
    /// ceiling is auto-scaled up instead of being carried through to the
    /// writer verbatim, where it would eventually fail mid-write hours in.
    #[test]
    fn build_writer_options_autoscales_cap_past_a_tiny_ceiling() {
        let options = ConvertOptions {
            max_row_group_size: 1,
            ..ConvertOptions::default()
        };
        let counts = [20usize, 20, 20]; // 60 row groups at cap 1
        let ceiling = 5;
        let opts = build_writer_options_with_ceiling(
            three_levels(),
            &[100.0, 50.0, 10.0],
            &counts,
            WriterProvenance {
                ranking_provenance: ranking_provenance(),
                renames: &[],
            },
            &options,
            ceiling,
            &crate::diagnostics::Diagnostics::default(),
        )
        .unwrap();
        assert!(
            opts.max_row_group_size > 1,
            "cap should have been raised, got {}",
            opts.max_row_group_size
        );
        let level_zooms: Vec<Option<u8>> = opts.levels.iter().map(|l| l.zoom).collect();
        let finest_zoom = opts.levels.last().and_then(|l| l.zoom);
        let projected = super::super::writer::projected_row_groups(
            &counts,
            opts.max_row_group_size,
            opts.row_group_size_policy,
            &level_zooms,
            finest_zoom,
        );
        assert!(
            projected <= ceiling,
            "projected {projected} > ceiling {ceiling}"
        );
    }

    /// #507: when even an unbounded cap can't help (more non-empty levels
    /// than the ceiling allows), the preflight errors out before pass 2
    /// opens the output file instead of writing a file the parquet crate
    /// will later reject.
    #[test]
    fn build_writer_options_errors_when_autoscaling_cannot_fit() {
        let options = ConvertOptions::default();
        let counts = [1usize, 1, 1];
        let ceiling = 1; // 3 non-empty levels > ceiling of 1
        let err = build_writer_options_with_ceiling(
            three_levels(),
            &[100.0, 50.0, 10.0],
            &counts,
            WriterProvenance {
                ranking_provenance: ranking_provenance(),
                renames: &[],
            },
            &options,
            ceiling,
            &crate::diagnostics::Diagnostics::default(),
        )
        .unwrap_err();
        assert!(matches!(
            err,
            ConvertError::RowGroupCeilingUnreachable {
                levels: 3,
                ceiling: 1
            }
        ));
    }

    // ========================================================================
    // #422: direct tests for the default engine's concurrency, pruning, and
    // fault-path machinery.
    // ========================================================================

    use super::super::convert::{
        IN_FLIGHT_BATCHES_AUTO, IN_FLIGHT_BATCHES_MAX, IN_FLIGHT_BATCHES_MIN,
    };
    use super::super::level::MemoryProfile;
    use super::super::testutil::{write_multi_rg_attr_input, write_multi_rg_input, AttrRow};
    use super::super::writer::{EncodeFaults, WriterError};

    /// Guard against the failure mode under test being an *indefinite hang*:
    /// run `f` on a helper thread and fail the test if it does not finish.
    /// Mirrors `pipe.rs`'s `within()`; the budget is larger here because the
    /// closures write real parquet through the real reader.
    fn within<R: Send + 'static>(what: &str, f: impl FnOnce() -> R + Send + 'static) -> R {
        use crossbeam_channel::RecvTimeoutError;
        let (done_tx, done_rx) = crossbeam_channel::bounded::<R>(1);
        std::thread::spawn(move || {
            let _ = done_tx.send(f());
        });
        match done_rx.recv_timeout(Duration::from_secs(60)) {
            Ok(r) => r,
            Err(RecvTimeoutError::Timeout) => {
                panic!("{what}: deadlocked (no result within 60s)")
            }
            // The helper thread unwound before sending: its own panic message
            // is on stderr and is the real failure.
            Err(RecvTimeoutError::Disconnected) => {
                panic!("{what}: the guarded closure panicked (see above)")
            }
        }
    }

    /// `resolve_and_log_in_flight_batches` is the one place both passes take
    /// their channel depth from (#264 / #460). The table pins its contract:
    /// `IN_FLIGHT_BATCHES_AUTO` sizes from the detected core count clamped to
    /// `[MIN, MAX]`, every explicit value passes through verbatim (below the
    /// floor, at either clamp, and above the ceiling — the caller opted into
    /// the memory cost), and the `phase` label is logging only.
    #[test]
    fn resolve_and_log_in_flight_batches_table() {
        let cores = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(IN_FLIGHT_BATCHES_MIN);
        let auto_expected = cores.clamp(IN_FLIGHT_BATCHES_MIN, IN_FLIGHT_BATCHES_MAX);
        let cases: [(&str, usize, usize); 7] = [
            (
                "auto sizes from the core count",
                IN_FLIGHT_BATCHES_AUTO,
                auto_expected,
            ),
            ("explicit 1 (no read-ahead)", 1, 1),
            (
                "explicit below the auto floor",
                IN_FLIGHT_BATCHES_MIN - 1,
                IN_FLIGHT_BATCHES_MIN - 1,
            ),
            (
                "explicit at the auto floor",
                IN_FLIGHT_BATCHES_MIN,
                IN_FLIGHT_BATCHES_MIN,
            ),
            (
                "explicit between the clamps",
                IN_FLIGHT_BATCHES_MIN + 3,
                IN_FLIGHT_BATCHES_MIN + 3,
            ),
            (
                "explicit at the auto ceiling",
                IN_FLIGHT_BATCHES_MAX,
                IN_FLIGHT_BATCHES_MAX,
            ),
            (
                "explicit above the auto ceiling",
                IN_FLIGHT_BATCHES_MAX + 100,
                IN_FLIGHT_BATCHES_MAX + 100,
            ),
        ];
        for phase in ["pass 1", "pass 2"] {
            for (name, requested, expected) in cases {
                assert_eq!(
                    resolve_and_log_in_flight_batches(phase, requested, |n| n),
                    expected,
                    "{phase}: {name} (requested {requested})"
                );
            }
        }
        // The auto depth is never outside the clamps, whatever the box, and
        // tracks the core count exactly when that count lies inside them.
        let auto = resolve_and_log_in_flight_batches("pass 1", IN_FLIGHT_BATCHES_AUTO, |n| n);
        assert!(
            (IN_FLIGHT_BATCHES_MIN..=IN_FLIGHT_BATCHES_MAX).contains(&auto),
            "auto depth {auto} outside [{IN_FLIGHT_BATCHES_MIN}, {IN_FLIGHT_BATCHES_MAX}]"
        );
        if (IN_FLIGHT_BATCHES_MIN..=IN_FLIGHT_BATCHES_MAX).contains(&cores) {
            assert_eq!(
                auto, cores,
                "auto must follow the core count inside the clamps"
            );
        }
        // Auto and an explicit request for the same depth resolve identically:
        // the sentinel adds nothing a caller could not have asked for.
        assert_eq!(
            resolve_and_log_in_flight_batches("pass 2", auto, |n| n),
            auto,
            "an explicit request for the auto depth must resolve to itself"
        );
    }

    /// The auto clamp itself, over core counts a single box cannot produce:
    /// a small box is lifted to the floor (a few cores stay fed, #213), a big
    /// one is held at the ceiling (depth past it bought no throughput in the
    /// #648 sweep, so more in flight only grows the resident batch set), and in
    /// between the depth IS the core count. Explicit requests ignore the core
    /// count entirely. Driven through the core-count seam, since the real
    /// count on the box running this is one fixed point of the table.
    #[test]
    fn auto_in_flight_batches_clamp_to_the_core_count_range() {
        use super::super::convert::resolve_in_flight_batches_with_cores as resolve;
        let cases: [(&str, usize, usize); 7] = [
            ("single core lifts to the floor", 1, IN_FLIGHT_BATCHES_MIN),
            (
                "just below the floor lifts to it",
                IN_FLIGHT_BATCHES_MIN - 1,
                IN_FLIGHT_BATCHES_MIN,
            ),
            ("at the floor", IN_FLIGHT_BATCHES_MIN, IN_FLIGHT_BATCHES_MIN),
            (
                "inside the range is the core count",
                IN_FLIGHT_BATCHES_MIN + 2,
                IN_FLIGHT_BATCHES_MIN + 2,
            ),
            (
                "at the ceiling",
                IN_FLIGHT_BATCHES_MAX,
                IN_FLIGHT_BATCHES_MAX,
            ),
            (
                "just above the ceiling holds at it",
                IN_FLIGHT_BATCHES_MAX + 1,
                IN_FLIGHT_BATCHES_MAX,
            ),
            (
                "a huge box holds at the ceiling",
                1024,
                IN_FLIGHT_BATCHES_MAX,
            ),
        ];
        for (name, cores, expected) in cases {
            assert_eq!(
                resolve(IN_FLIGHT_BATCHES_AUTO, cores),
                expected,
                "auto on {cores} core(s): {name}"
            );
            // An explicit request never consults the core count.
            for explicit in [1, IN_FLIGHT_BATCHES_MIN, IN_FLIGHT_BATCHES_MAX + 100] {
                assert_eq!(
                    resolve(explicit, cores),
                    explicit,
                    "explicit {explicit} on {cores} core(s) must pass through"
                );
            }
        }
        // The seam and the production entry point agree on this box.
        let cores = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(IN_FLIGHT_BATCHES_MIN);
        assert_eq!(
            resolve(IN_FLIGHT_BATCHES_AUTO, cores),
            resolve_and_log_in_flight_batches("pass 1", IN_FLIGHT_BATCHES_AUTO, |n| n)
        );
    }

    // ------------------------------------------------------------------------
    // Fault-injected writer: the pass-2 producer→writer channel.
    // ------------------------------------------------------------------------

    fn point_geoms(n: usize) -> Vec<Option<Geometry<f64>>> {
        (0..n)
            .map(|i| {
                Some(Geometry::Point(Point::new(
                    (i % 179) as f64 * 0.5 - 40.0,
                    (i % 83) as f64 * 0.5 - 20.0,
                )))
            })
            .collect()
    }

    /// Stream one verbatim level through [`write_level_streaming`] into a
    /// writer whose detached encode task is armed to fail (#426's seam), with
    /// a channel depth of 1 and far more read batches than the writer gets
    /// through before it errors — so the producer is blocked in `send` when
    /// the consumer fails, the #362 deadlock shape. Returns the error message
    /// `write_level_streaming` surfaced.
    fn stream_level_into_faulty_writer(faults: EncodeFaults) -> String {
        let tin = tempfile::NamedTempFile::new().unwrap();
        write_input(tin.path(), &point_geoms(STREAMED_ROWS), true, None);
        let (streamed, writer) = stream_level(tin.path(), faults);
        let message = match streamed {
            // The row-group stage reports its caught panic as a parquet
            // error, the WKB stage as a geoparquet-encoder one; both are the
            // writer's own typed error, which is the contract here.
            Err(ConvertError::Writer(
                e @ (WriterError::Parquet(_) | WriterError::GeoParquet(_)),
            )) => e.to_string(),
            Err(other) => panic!("expected the writer's typed error, got: {other}"),
            Ok((outcome, rows, _, _)) => {
                panic!("a failing writer must not report success ({outcome:?}, {rows} rows)")
            }
        };
        assert!(writer.finish().is_err(), "the failed writer stayed usable");
        message
    }

    const STREAMED_ROWS: usize = 400;

    /// What [`write_level_streaming`] returns.
    type Streamed = Result<(LevelWriteOutcome, usize, usize, Pass2Timers), ConvertError>;

    /// [`write_level_streaming`] of `input`'s rows as one verbatim level, in
    /// 8-row read batches, into a writer armed with `faults`; the result and
    /// the writer.
    fn stream_level(
        input: &Path,
        faults: EncodeFaults,
    ) -> (Streamed, OverviewWriter<std::fs::File>) {
        const ROWS: usize = STREAMED_ROWS;
        let tout = tempfile::NamedTempFile::new().unwrap();

        let source = ConvertSource::resolve_path(input).unwrap();
        let options = ConvertOptions {
            mode: Mode::Duplicating,
            // Plain columns only: no cluster / coalesce columns to append, so
            // the level context below is the minimal one.
            cluster: false,
            coalesce_lines: false,
            ..ConvertOptions::default()
        };
        // As the production driver does before any schema index is derived
        // (#386): narrow the source to the selected property columns, which
        // drops the input's own bbox covering from the read.
        super::super::convert::apply_property_selection(
            &source,
            &options,
            &crate::diagnostics::Diagnostics::default(),
        )
        .unwrap();
        let geom_idx = source
            .resolved_schema()
            .unwrap()
            .geometry_index()
            .expect("fixture has a geometry column");
        let crs = Crs::Epsg4326;
        let (source_schema, cluster_schema, out_schema) =
            build_level_schemas(source.resolved_schema().unwrap(), &options, None);

        // Tiny row groups + concurrency 2: the first row-group encode is
        // submitted after 4 rows and drained (surfacing the injected panic)
        // when the third is submitted — a dozen rows into a 400-row level.
        let mut writer_opts = build_writer_options(
            vec![LevelSpec::new(10.0, Some(10))],
            &[10.0],
            &[ROWS],
            source.resolved_schema().unwrap(),
            ranking_provenance(),
            &options,
            &crate::diagnostics::Diagnostics::default(),
        )
        .unwrap();
        writer_opts.max_row_group_size = 4;
        writer_opts.encode_concurrency = 2;
        let mut writer = OverviewWriter::create(tout.path(), &out_schema, writer_opts).unwrap();
        writer.set_encode_faults(faults);

        // Every row is a member of the single (verbatim, canonical) level.
        let min_levels = vec![0u8; ROWS];
        let non_geom_cols: Vec<usize> = (0..source_schema.fields().len())
            .filter(|&c| c != geom_idx)
            .collect();
        let diagnostics = crate::diagnostics::Diagnostics::default();
        let ctx = LevelStreamCtx {
            diagnostics: &diagnostics,
            source_schema: &source_schema,
            cluster_schema: &cluster_schema,
            out_schema: &out_schema,
            non_geom_cols: &non_geom_cols,
            geom_idx,
            min_levels: &min_levels,
            orig_level: 0,
            duplicating: true,
            verbatim: true,
            gsd_m: 10.0,
            zoom: None,
            repr: Representation::Geometry,
            crs,
            simplify: &options.simplify,
            cluster_enabled: false,
            cluster_table: None,
            acc_cols: &[],
            category_col: None,
            coalesce_enabled: false,
            kinds: None,
            coalesce_table: None,
            cascade_chain: &[],
            carriers: &CarrierRows::Narrow(Vec::new()),
            pins: None,
        };
        let tuning = ReadTuning {
            budget: MemoryBudget::with_available(None),
            batch_size: 8, // 50 read batches for the producer to push
            workers: 1,
            avg_geom_bytes: None,
            footer: None,
            profile: MemoryProfile::Speed,
        };
        let streamed = write_level_streaming(
            &mut writer,
            0,
            ROWS,
            StreamRead {
                source: &source,
                read_tuning: tuning,
                in_flight: 1,
                window: 1,
                row_groups: None,
            },
            &ctx,
        );
        (streamed, writer)
    }

    /// Codex review of #852 F3: a producer failure on the streamed finest
    /// level (a row that does not decode, behind rows that did) ends the
    /// level unwritten. The writer used to finish the level with the rows
    /// before the failure and stay usable, so the file could be finished.
    #[test]
    fn a_streamed_level_whose_producer_fails_is_not_finished() {
        let tin = tempfile::NamedTempFile::new().unwrap();
        write_input_with_corrupt_wkb(tin.path(), STREAMED_ROWS, 200);
        let (streamed, writer) = within("a_streamed_level_whose_producer_fails", move || {
            let (streamed, writer) = stream_level(tin.path(), EncodeFaults::default());
            (streamed.map(|_| ()).map_err(|e| e.to_string()), writer)
        });
        let err = streamed.expect_err("the level must fail");
        assert!(!err.contains("poisoned"), "the producer's own error: {err}");
        assert!(writer.finish().is_err(), "the short level was finished");
    }

    /// The finest-level stream (`write_level_streaming`): when the writer —
    /// the channel's consumer — fails mid-level, the error must come back
    /// typed (`ConvertError::Writer`) and promptly. The producer is blocked
    /// in `tx.send` at that moment; it must observe the hang-up
    /// (`ReadFlow::Stop`, not an error of its own that would mask the
    /// writer's) and the scoped join must complete. Both encode stages are
    /// covered, since each is its own detached task with its own drain.
    #[test]
    fn writer_failure_mid_level_surfaces_typed_error_without_deadlock() {
        for (stage, faults, expect) in [
            (
                "row-group encode",
                EncodeFaults {
                    row_group: true,
                    wkb: false,
                },
                "injected row-group encode panic",
            ),
            (
                "WKB encode",
                EncodeFaults {
                    row_group: false,
                    wkb: true,
                },
                "injected WKB encode panic",
            ),
        ] {
            for on_pool in [false, true] {
                let msg = within(
                    "writer_failure_mid_level_surfaces_typed_error_without_deadlock",
                    move || {
                        if on_pool {
                            rayon::ThreadPoolBuilder::new()
                                .num_threads(1)
                                .build()
                                .unwrap()
                                .install(|| stream_level_into_faulty_writer(faults))
                        } else {
                            stream_level_into_faulty_writer(faults)
                        }
                    },
                );
                assert!(
                    msg.contains(expect),
                    "{stage}: the writer's own failure must be what surfaces, got: {msg}"
                );
            }
        }
    }

    /// The same guarantee end to end through the production driver
    /// (`run_stages`, pipelined engine): a sink that rejects
    /// every write (`/dev/full`, ENOSPC) fails the conversion with the
    /// writer's typed error instead of hanging a producer on a full channel
    /// or reporting a truncated file as success. Linux only: no other CI
    /// platform has an always-full device.
    #[cfg(target_os = "linux")]
    #[test]
    fn pipelined_convert_surfaces_a_sink_write_failure_without_deadlock() {
        let sink = Path::new("/dev/full");
        if !sink.exists() {
            eprintln!("Skipping: {} is not present on this box", sink.display());
            return;
        }
        let msg = within(
            "pipelined_convert_surfaces_a_sink_write_failure_without_deadlock",
            move || {
                let tin = tempfile::NamedTempFile::new().unwrap();
                write_input(tin.path(), &point_geoms(3000), true, None);
                let options = ConvertOptions {
                    mode: Mode::Duplicating,
                    levels: LevelPlan::ZoomRange {
                        min_zoom: 2,
                        max_zoom: 8,
                    },
                    read_batch_size: 64,
                    in_flight_batches: 1,
                    ..ConvertOptions::default()
                };
                match super::super::convert::convert_to_overviews_strategy(
                    tin.path(),
                    sink,
                    &options,
                    Pass2Strategy::Pipelined,
                ) {
                    Err(e @ ConvertError::Writer(_)) => e.to_string(),
                    Err(other) => panic!("expected the writer's typed error, got: {other}"),
                    Ok(report) => panic!(
                        "a conversion into /dev/full must not succeed ({} level(s) reported)",
                        report.levels.len()
                    ),
                }
            },
        );
        assert!(
            msg.contains("No space left on device"),
            "the sink's ENOSPC must be what surfaces, got: {msg}"
        );
    }

    /// #938: a window batch is the batch the reader delivers, so its input is
    /// priced as the read-ahead's is: at most the reader's byte cap, or one
    /// row where that is larger, never `read_batch_size` such rows.
    #[test]
    fn the_window_prices_a_batch_the_reader_can_deliver() {
        let window_unit = |row_bytes: u64| {
            let mut budget = MemoryBudget::with_available(Some(64 << 30));
            let tuning = ReadTuning {
                budget,
                batch_size: 8192,
                workers: 1,
                avg_geom_bytes: None,
                footer: Some(FooterPrice {
                    row_bytes,
                    group_rows: 1,
                }),
                profile: MemoryProfile::Auto,
            };
            grant_pass2_read(&mut budget, tuning, 2, 3.0, 4)
                .window
                .unit_bytes
        };
        let cap = tylertoo_io::decoded_batch_limit();
        assert_eq!(window_unit(100), 8192 * 100 * 4, "below the cap: the rows");
        assert_eq!(window_unit(51_020), cap * 4, "past it: the cap");
        assert_eq!(window_unit(2 * cap), 2 * cap * 4, "one oversized row");
    }

    // ------------------------------------------------------------------------
    // Row-group pruning: pruned groups are never read.
    // ------------------------------------------------------------------------

    /// Read everything `read_in_order` delivers for `selection` — the exact
    /// call both passes make — and return the `id` values in delivery order
    /// plus the number of batches delivered. The fixtures hold one row per
    /// row group with `id` = row-group index, so the ids ARE the row groups
    /// the reader touched.
    fn ids_read_in_order(
        source: &ConvertSource,
        selection: Option<&RowGroupSelection>,
        workers: usize,
    ) -> (Vec<i64>, usize) {
        use arrow_array::cast::AsArray;
        let mut ids: Vec<i64> = Vec::new();
        let mut batches = 0usize;
        read_in_order(
            source,
            selection,
            None,
            ReadTuning {
                budget: MemoryBudget::with_available(None),
                batch_size: 1,
                workers,
                avg_geom_bytes: None,
                footer: None,
                profile: MemoryProfile::Speed,
            },
            |batch, offset, _| {
                batches += 1;
                assert_eq!(
                    offset,
                    ids.len(),
                    "row offsets must be contiguous over the delivered rows"
                );
                let col = batch
                    .column(batch.schema().index_of("id").unwrap())
                    .as_primitive::<arrow_array::types::Int64Type>();
                ids.extend(col.iter().flatten());
                Ok(ReadFlow::Continue)
            },
        )
        .unwrap();
        (ids, batches)
    }

    /// Pruned row groups are pruned all the way down: what
    /// `select_row_groups_streaming` drops by footer statistics (bbox
    /// covering, #102) never reaches `read_in_order`, in either reader
    /// shape. The counting reader sees exactly the selected groups' rows —
    /// one per group here — and nothing from a pruned one.
    #[test]
    fn pruned_row_groups_are_never_read() {
        // Four row groups: (0,0), (10,10), (20,20), (30,30); id = group.
        let coords = [(0.0, 0.0), (10.0, 10.0), (20.0, 20.0), (30.0, 30.0)];
        let tin = tempfile::NamedTempFile::new().unwrap();
        write_multi_rg_input(tin.path(), &coords, true);
        let source = ConvertSource::resolve_path(tin.path()).unwrap();

        // No pruning active: no selection, and the reader delivers every group.
        assert!(
            select_row_groups_streaming(&source, None, None, None, None)
                .unwrap()
                .is_none(),
            "no bbox, filter, or shard means no selection at all"
        );
        for workers in [1, 4] {
            let (ids, batches) = ids_read_in_order(&source, None, workers);
            assert_eq!(ids, vec![0, 1, 2, 3], "workers={workers}: unpruned read");
            assert_eq!(batches, 4, "workers={workers}");
        }

        // bbox around (10,10): only row group 1 can intersect it.
        let bbox = [9.0, 9.0, 11.0, 11.0];
        let sel =
            select_row_groups_streaming(&source, Some(&BboxQuery::new(&bbox)), None, None, None)
                .unwrap()
                .expect("a bbox always yields a selection");
        assert_eq!(
            sel.parts(),
            &[vec![1usize]],
            "bbox pruning by covering stats"
        );
        assert_eq!(sel.total_selected(), 1);
        for workers in [1, 4] {
            let (ids, batches) = ids_read_in_order(&source, Some(&sel), workers);
            assert_eq!(ids, vec![1], "workers={workers}: a pruned group was read");
            assert_eq!(batches, 1, "workers={workers}");
        }

        // bbox that misses every group: an empty selection reads nothing —
        // no batch is even delivered.
        let nowhere = [100.0, 100.0, 101.0, 101.0];
        let sel =
            select_row_groups_streaming(&source, Some(&BboxQuery::new(&nowhere)), None, None, None)
                .unwrap()
                .unwrap();
        assert_eq!(sel.total_selected(), 0);
        let (ids, batches) = ids_read_in_order(&source, Some(&sel), 1);
        assert!(
            ids.is_empty(),
            "an empty selection must read no rows: {ids:?}"
        );
        assert_eq!(batches, 0);
    }

    /// The attribute-filter pushdown (#315) and its intersection with the
    /// bbox pruning: the combined selection is what the reader honours, and
    /// the two prunings compose by intersection rather than either winning.
    #[test]
    fn filter_and_bbox_pruning_compose_and_pruned_groups_are_never_read() {
        use super::super::filter::{parse_filter, BoundFilter};

        // Rows: (0,0)/0.1, (10,10)/0.9, (20,20)/0.85, (30,30)/null; id = group.
        let rows: Vec<AttrRow> = vec![
            ((0.0, 0.0), Some(0.1), Some("soy")),
            ((10.0, 10.0), Some(0.9), Some("corn")),
            ((20.0, 20.0), Some(0.85), Some("soy")),
            ((30.0, 30.0), None, Some("rice")),
        ];
        let tin = tempfile::NamedTempFile::new().unwrap();
        write_multi_rg_attr_input(tin.path(), &rows);
        let source = ConvertSource::resolve_path(tin.path()).unwrap();
        let schema = source.schema().unwrap();
        let expr = parse_filter("confidence > 0.8").unwrap();
        let filter = BoundFilter::bind(&expr, &schema, &[]).unwrap();

        // Filter alone: group 0 (0.1) and group 3 (all null) are provably
        // non-matching by their column statistics.
        let sel = select_row_groups_streaming(&source, None, None, Some(&filter), None)
            .unwrap()
            .expect("a filter always yields a selection");
        assert_eq!(sel.parts(), &[vec![1usize, 2]], "statistics pushdown");
        let (ids, _) = ids_read_in_order(&source, Some(&sel), 1);
        assert_eq!(ids, vec![1, 2], "a filter-pruned group was read");

        // bbox ∩ filter: the bbox keeps group 2 only, the filter keeps 1 and
        // 2 — their intersection is group 2.
        let bbox = [19.0, 19.0, 21.0, 21.0];
        let sel = select_row_groups_streaming(
            &source,
            Some(&BboxQuery::new(&bbox)),
            None,
            Some(&filter),
            None,
        )
        .unwrap()
        .unwrap();
        assert_eq!(sel.parts(), &[vec![2usize]], "bbox ∩ filter");
        let (ids, batches) = ids_read_in_order(&source, Some(&sel), 1);
        assert_eq!(ids, vec![2]);
        assert_eq!(batches, 1);

        // Disjoint prunings: the bbox keeps group 0, which the filter
        // rejects — nothing survives and nothing is read.
        let bbox = [-1.0, -1.0, 1.0, 1.0];
        let sel = select_row_groups_streaming(
            &source,
            Some(&BboxQuery::new(&bbox)),
            None,
            Some(&filter),
            None,
        )
        .unwrap()
        .unwrap();
        assert_eq!(sel.total_selected(), 0, "{:?}", sel.parts());
        let (ids, batches) = ids_read_in_order(&source, Some(&sel), 1);
        assert!(ids.is_empty(), "{ids:?}");
        assert_eq!(batches, 0);
    }

    /// #546 review: a feature at lng 179.9 is drawn at -180.1, inside the
    /// buffer of the west-edge tiles, so the west-edge shard must read it.
    /// Clamping the read margin at -180 lost that side of the wrap.
    #[test]
    fn shard_selection_keeps_its_read_margin_past_the_antimeridian() {
        let coords = [(10.0, 10.0), (179.9, 10.0)];
        let tin = tempfile::NamedTempFile::new().unwrap();
        write_multi_rg_input(tin.path(), &coords, true);
        let source = ConvertSource::resolve_path(tin.path()).unwrap();
        // z8 tile x=0 spans lng -180..-178.6; its nine-tile read margin
        // (#768) reaches -192.7 in the west and -166 in the east.
        let id = crate::pmtiles_writer::tile_id(8, 0, 120);
        let range = crate::shard::TileRange::new(8, id, id).unwrap();
        let sel = select_row_groups_streaming(
            &source,
            None,
            None,
            None,
            Some(crate::shard::ShardRead::wide(range)),
        )
        .unwrap()
        .expect("a shard always yields a selection");
        assert_eq!(sel.parts(), &[vec![1usize]]);
    }

    /// #643: export draws a 0..360 feature stored at lng 200 at lng -160
    /// (#342), so the data shard whose tile range covers -160 must read its
    /// row group. Comparing the shard's ±180 read bounds with the stored
    /// coordinates dropped it from every shard.
    #[test]
    fn shard_selection_reads_row_groups_one_wrap_away() {
        // Row groups: id 0 at lng 10, id 1 at lng 200 (drawn at -160), id 2
        // at lng 350 (drawn at -10).
        let coords = [(10.0, 10.0), (200.0, 10.0), (350.0, 10.0)];
        let tin = tempfile::NamedTempFile::new().unwrap();
        write_multi_rg_input(tin.path(), &coords, true);
        let source = ConvertSource::resolve_path(tin.path()).unwrap();

        // z8 tile x=14 spans lng -160.3..-158.9; with its nine-tile read
        // margin (#768) the bounds stay west of -140, so only the wrapped
        // group reaches it.
        let id = crate::pmtiles_writer::tile_id(8, 14, 120);
        let range = crate::shard::TileRange::new(8, id, id).unwrap();
        let read = range.read_bounds();
        assert!(read.lng_min <= -160.0 && read.lng_max < -10.0, "{read:?}");

        let sel = select_row_groups_streaming(
            &source,
            None,
            None,
            None,
            Some(crate::shard::ShardRead::wide(range)),
        )
        .unwrap()
        .expect("a shard always yields a selection");
        assert_eq!(
            sel.parts(),
            &[vec![1usize]],
            "the shard reads the wrapped group"
        );
    }

    // ------------------------------------------------------------------------
    // #407 regression: the accumulator's placeholder threshold.
    // ------------------------------------------------------------------------

    /// Ten 400 m fields (160,000 m² each) in one accumulation patch, all
    /// non-members of level 0 — the `accumulate::tests` shape, driven through
    /// the streaming path's own carrier resolution (`build_carriers`) so
    /// the options → threshold wiring is what is under test.
    fn ten_dropped_fields() -> (Vec<AssignFeature>, Vec<u8>, Vec<f32>) {
        let feats: Vec<AssignFeature> = (0..10)
            .map(|i| AssignFeature {
                index: i,
                bbox: [10.0 + i as f64 * 5.0, 10.0, 410.0 + i as f64 * 5.0, 410.0],
                kind: FeatureKind::Polygon,
                sort_key: None,
                entry_level: None,
            })
            .collect();
        (feats, vec![1u8; 10], vec![160_000.0f32; 10])
    }

    /// Carriers for a two-level plan (1000 m accumulating, 10 m canonical)
    /// under `--collapse-square` with the given simplify factor.
    fn carriers_for_factor(factor: f64) -> Vec<CarrierRows> {
        let (_, _, areas) = ten_dropped_fields();
        carriers_for(factor, areas)
    }

    /// [`carriers_for_factor`] with explicit per-field areas (m²).
    fn carriers_for(factor: f64, areas: Vec<f32>) -> Vec<CarrierRows> {
        let (feats, min_levels, _) = ten_dropped_fields();
        carriers_of(factor, &feats, &min_levels, areas)
    }

    fn carriers_of(
        factor: f64,
        feats: &[AssignFeature],
        min_levels: &[u8],
        areas: Vec<f32>,
    ) -> Vec<CarrierRows> {
        let options = ConvertOptions {
            mode: Mode::Duplicating,
            simplify: SimplifyOptions {
                factor: Some(factor),
                collapse: CollapseMode::Square,
                ..SimplifyOptions::default()
            },
            ..ConvertOptions::default()
        };
        build_carriers(
            &options,
            &table(feats),
            min_levels,
            areas,
            &[(1000.0, None), (10.0, None)],
            &[Representation::Geometry, Representation::Geometry],
        )
    }

    /// Control for the two #407 cases below: at a 1 × GSD factor
    /// (T = 1e6 m²) the ten fields' 1.6e6 m² make exactly one carrier — the
    /// 7th field crosses the threshold — so the harness is live and any "no
    /// carriers" result below is the guard, not a dead accumulator.
    #[test]
    fn build_carriers_emit_one_placeholder_per_threshold() {
        let carriers = carriers_for_factor(1.0);
        assert_eq!(carriers[0], vec![6].into());
        assert!(
            carriers[1].is_empty(),
            "the canonical level never accumulates"
        );
    }

    /// #928 review: rows past `u32` keep their carriers on the table path.
    #[cfg(target_pointer_width = "64")]
    #[test]
    fn build_carriers_keep_rows_past_u32() {
        const FAR: usize = 1 << 33;
        let (feats, min_levels, areas) = ten_dropped_fields();
        let far: Vec<AssignFeature> = feats
            .iter()
            .map(|f| AssignFeature {
                index: f.index + FAR,
                ..*f
            })
            .collect();
        let carriers = carriers_of(1.0, &far, &min_levels, areas);
        assert_eq!(carriers[0], CarrierRows::Wide(vec![FAR + 6]));
        assert!(carriers[0].contains(FAR + 6) && !carriers[0].contains(6));
        assert_eq!(carriers[0].iter().collect::<Vec<_>>(), [FAR + 6]);
    }

    /// #745: the placeholder square is one GSD wide whatever
    /// `--simplify-factor` is, as tippecanoe's tiny-polygon size is
    /// independent of its simplification. A smaller square used to stand in
    /// for less area (a quarter-size square at 0.25), and factor 0 had none
    /// at all (#407 skipped the accumulator because `(0 × gsd)²` gave the
    /// square no size), so lowering the factor to close slivers emptied
    /// dense areas at middle zooms.
    #[test]
    fn build_carriers_ignore_the_simplify_factor() {
        let at_default = carriers_for_factor(1.0);
        assert_eq!(at_default[0].len(), 1, "the control carrier");
        for factor in [0.0, 1e-6, 0.1, 0.25, 3.7] {
            assert_eq!(
                carriers_for_factor(factor),
                at_default,
                "factor {factor} changed the carriers"
            );
        }
    }

    fn carrier_winner_tables(
        features: &mut FeatureTable,
        areas: Vec<f32>,
        options: &ConvertOptions,
    ) -> WinnerTables {
        let num_rows = features.len();
        table_winner_tables(features, areas, num_rows, options)
    }

    /// Run `f` with a [`Pass1Ctx`] over the preflight fixture, in EPSG:3857.
    fn with_assign_ctx<R>(
        options: &ConvertOptions,
        crs: Crs,
        f: impl FnOnce(&Pass1Ctx<'_>) -> R,
    ) -> R {
        let (_input, source, _) = preflight_fixture();
        let config = options.validate().unwrap();
        let budget = MemoryBudget::with_available(None);
        let diagnostics = crate::diagnostics::Diagnostics::default();
        let ctx = Pass1Ctx {
            source: &source,
            reader: &source,
            descriptor: source.resolved_schema().unwrap(),
            config: &config,
            budget: &budget,
            diagnostics: &diagnostics,
            acc_cols: &[],
            selected_row_groups: None,
            bbox_query: None,
            mask: None,
            bound_filter: None,
            crs,
            assign: &AssignPath::Table("a test context"),
        };
        f(&ctx)
    }

    /// The table path's [`WinnerTables`] over `features` (row-indexed into
    /// `num_rows` rows, gaps allowed).
    fn table_winner_tables(
        features: &mut FeatureTable,
        areas: Vec<f32>,
        num_rows: usize,
        options: &ConvertOptions,
    ) -> WinnerTables {
        table_winner_tables_in(features, areas, num_rows, options, Crs::Epsg3857)
    }

    fn table_winner_tables_in(
        features: &mut FeatureTable,
        areas: Vec<f32>,
        num_rows: usize,
        options: &ConvertOptions,
        crs: Crs,
    ) -> WinnerTables {
        with_assign_ctx(options, crs, |ctx| {
            resolve_winner_tables(
                ctx,
                AssignmentInputs {
                    features,
                    areas,
                    acc_values: Vec::new(),
                    categories: None,
                    coalesce_scratch: None,
                    line_tally: (0, 0),
                    num_rows,
                },
                &mut RssTracker::new(false, "test"),
            )
            .unwrap()
        })
    }

    /// #928: the streamed path's [`WinnerTables`] over the same rows, fed
    /// as pass 1 feeds it: `chunk_rows`-row chunks with chunk-local indices.
    /// With `evict`, every chunk is one row group whose bounds are its rows'
    /// centres (group 1 has none, so it touches every cell).
    fn streamed_winner_tables(
        feats: &[AssignFeature],
        areas: &[f32],
        num_rows: usize,
        options: &ConvertOptions,
        (chunk_rows, evict): (usize, bool),
    ) -> (WinnerTables, super::super::assign_stream::StreamMemory) {
        streamed_winner_tables_in(
            feats,
            areas,
            num_rows,
            options,
            (chunk_rows, evict, Some(1)),
            Crs::Epsg3857,
        )
    }

    /// [`streamed_winner_tables`] in `crs`, with `unbounded` the group that
    /// has no bounds (`None`: every group has them).
    fn streamed_winner_tables_in(
        feats: &[AssignFeature],
        areas: &[f32],
        num_rows: usize,
        options: &ConvertOptions,
        (chunk_rows, evict, unbounded): (usize, bool, Option<usize>),
        crs: Crs,
    ) -> (WinnerTables, super::super::assign_stream::StreamMemory) {
        let chunk_rows = chunk_rows.min(num_rows);
        let groups = num_rows.div_ceil(chunk_rows);
        let mut bounds: Vec<Option<[f64; 4]>> = vec![None; groups];
        let centers = table(feats);
        for (pos, f) in feats.iter().enumerate() {
            let (x, y) = centers.center(pos);
            let b = &mut bounds[f.index / chunk_rows];
            let [x0, y0, x1, y1] = b.unwrap_or([x, y, x, y]);
            *b = Some([x0.min(x), y0.min(y), x1.max(x), y1.max(y)]);
        }
        let spans: Vec<super::super::assign_stream::GroupSpan> = bounds
            .into_iter()
            .enumerate()
            .map(|(g, b)| super::super::assign_stream::GroupSpan {
                rows: chunk_rows.min(num_rows - g * chunk_rows),
                bounds: b.filter(|_| Some(g) != unbounded),
            })
            .collect();
        let spans = if evict { spans } else { Vec::new() };
        let level_specs = options.levels.resolve(options.gsd_base).unwrap();
        let reprs =
            super::super::convert::level_representations(&level_specs, &options.representation);
        let mut assigner = StreamAssigner::new(
            super::super::assign_stream::KindSet {
                polygons: true,
                lines: true,
            },
            options,
            &level_specs,
            &reprs,
            (num_rows, &spans),
        );
        assert_eq!(assigner.evicts(), evict);
        // Chunks go in batches of up to three, as a scan batch hands them.
        let mut next = 0;
        let mut base = 0;
        let mut batch: Vec<(FeatureTable, Vec<f32>, usize, usize)> = Vec::new();
        while base < num_rows {
            let rows = chunk_rows.min(num_rows - base);
            let (mut chunk, mut chunk_areas) = (Vec::new(), Vec::new());
            while next < feats.len() && feats[next].index < base + rows {
                chunk.push(AssignFeature {
                    index: feats[next].index - base,
                    ..feats[next]
                });
                chunk_areas.push(areas[next]);
                next += 1;
            }
            batch.push((table(&chunk), chunk_areas, base, rows));
            base += rows;
            if batch.len() == 3 || base == num_rows {
                let refs: Vec<ChunkRef<'_>> = batch
                    .iter()
                    .map(|(t, a, b, r)| (t, a.as_slice(), *b, *r))
                    .collect();
                assigner
                    .push_batch(&refs, &MemoryBudget::with_available(None))
                    .unwrap();
                batch.clear();
            }
        }
        let assigned = assigner.finish(num_rows);
        let memory = assigned.memory;
        let tables = with_assign_ctx(options, crs, |ctx| {
            resolve_streamed_winner_tables(
                ctx,
                assigned,
                None,
                (0, 0),
                &mut RssTracker::new(false, "test"),
            )
            .unwrap()
        });
        (tables, memory)
    }

    /// Seeded polygons and lines in EPSG:3857 metres that cross every
    /// level's gate, contest line cells, include exact twins, and skip rows
    /// (index gaps, and a gap at the end). Returns `(features, areas, rows)`.
    fn stream_fixture(
        n: usize,
        seed: u64,
        finest_gsd: f64,
        sorted: bool,
    ) -> (Vec<AssignFeature>, Vec<f32>, usize) {
        let mut state = seed | 1;
        let mut rnd = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state >> 11) as f64 / (1u64 << 53) as f64
        };
        let extent = finest_gsd * 4096.0;
        let (mut feats, mut areas) = (Vec::with_capacity(n), Vec::with_capacity(n));
        let mut index = 0usize;
        for i in 0..n {
            let feat = if i % 7 == 6 {
                // An exact twin of the previous row: only the hash and the
                // index separate them.
                let prev: &AssignFeature = feats.last().unwrap();
                AssignFeature { index, ..*prev }
            } else {
                let size = finest_gsd * 2f64.powf(rnd() * 14.0 - 2.0);
                // Sorted: rows sweep north, as a spatially sorted file does.
                let y = if sorted {
                    extent * (i as f64 + rnd() * 50.0) / n as f64
                } else {
                    rnd() * extent
                };
                let x = rnd() * extent - extent / 2.0;
                let kind = if rnd() < 0.5 {
                    FeatureKind::Polygon
                } else {
                    FeatureKind::Line
                };
                AssignFeature {
                    index,
                    bbox: [x, y, x + size, y + size * rnd()],
                    kind,
                    sort_key: None,
                    entry_level: None,
                }
            };
            let area = match feat.kind {
                FeatureKind::Polygon => {
                    let [x0, y0, x1, y1] = feat.bbox;
                    ((x1 - x0) * (y1 - y0) * (0.2 + rnd() * 0.8)) as f32
                }
                _ => 0.0,
            };
            feats.push(feat);
            areas.push(area);
            index += 1 + if rnd() < 0.2 {
                (rnd() * 3.0) as usize
            } else {
                0
            };
        }
        (feats, areas, index + 5)
    }

    fn assert_winner_tables_eq(a: &WinnerTables, b: &WinnerTables, what: &str) {
        assert_eq!(a.level_specs, b.level_specs, "{what}: level_specs");
        assert_eq!(a.finest, b.finest, "{what}: finest");
        assert!(a.min_levels == b.min_levels, "{what}: min_levels differ");
        assert_eq!(a.counts, b.counts, "{what}: counts");
        assert!(a.carriers == b.carriers, "{what}: carriers differ");
        assert_eq!(a.kinds, b.kinds, "{what}: kinds");
        assert!(a.coalesce_build.is_none() && b.coalesce_build.is_none());
        assert!(a.cluster_tables.is_none() && b.cluster_tables.is_none());
    }

    /// The preflight prices the patch maps by an allowance, not a bound:
    /// tiny polygons 400 m apart with no footer bounds each hold their own
    /// patch at both accumulating levels (z12, z13), and nothing evicts.
    /// Past the memory budget the run must stop with `BudgetExceeded`, not
    /// grow until the process is OOM-killed, and it must stop inside a read
    /// batch, before the whole batch has opened its patches.
    #[test]
    fn unbounded_patch_maps_stop_at_the_memory_budget() {
        use super::super::assign_stream::KindSet;
        const ROWS: usize = 400_000;
        let options = ConvertOptions {
            levels: LevelPlan::ZoomRange {
                min_zoom: 12,
                max_zoom: 14,
            },
            ..Default::default()
        };
        let level_specs = options.levels.resolve(options.gsd_base).unwrap();
        let reprs =
            super::super::convert::level_representations(&level_specs, &options.representation);
        let polygons = KindSet {
            polygons: true,
            lines: false,
        };
        let feats: Vec<AssignFeature> = (0..ROWS)
            .map(|i| {
                let x = i as f64 * 400.0;
                AssignFeature {
                    index: i,
                    bbox: [x, 0.0, x + 1.0, 1.0],
                    kind: FeatureKind::Polygon,
                    sort_key: None,
                    entry_level: None,
                }
            })
            .collect();
        let t = table(&feats);
        let areas = vec![1.0f32; ROWS];
        let run = |budget: &MemoryBudget| {
            let mut assigner =
                StreamAssigner::new(polygons, &options, &level_specs, &reprs, (ROWS, &[]));
            assigner.push_batch(&[(&t, &areas[..], 0, ROWS)], budget)
        };
        assert!(run(&MemoryBudget::with_available(None)).is_ok());
        assert!(run(&MemoryBudget::with_available(Some(1 << 30))).is_ok());
        match run(&MemoryBudget::with_available(Some(1 << 20))) {
            // The first check comes well before the whole batch has opened its
            // 800,000 patches (over 40 MB).
            Err(ConvertError::BudgetExceeded { needed, .. }) => {
                assert!((7_000_000..20_000_000).contains(&needed), "{needed}");
            }
            other => panic!("live patch maps past the budget must stop the run: {other:?}"),
        }
    }

    /// #928 review: a corridor of dense, sorted lines whose row groups each
    /// carry one far outlier, then a late long line over the whole
    /// corridor. The outliers make each group's bounds tall, so the area
    /// share predicts that almost no corridor cell outlives its group, but
    /// the late line's bounds keep every one of them open to the end. The
    /// run must say its memory estimate was low.
    #[test]
    fn maps_past_the_prediction_warn_once() {
        use super::super::assign_stream::{GroupSpan, KindSet, StreamGate};
        const GROUPS: usize = 40;
        const PER_GROUP: usize = 10_000;
        let mut options = ConvertOptions {
            levels: LevelPlan::Gsds(vec![2.0, 1.0, 0.5]),
            coalesce_lines: false,
            ..ConvertOptions::pre_964()
        };
        options.assign.line_visibility = 0.0;
        let line = |index: usize, bbox: [f64; 4]| AssignFeature {
            index,
            bbox,
            kind: FeatureKind::Line,
            sort_key: None,
            entry_level: None,
        };
        // Corridor lines 3 m apart, so each holds its own cell at both
        // coarse levels (2 m and 1 m), plus one outlier 100 km north.
        let mut groups: Vec<Vec<AssignFeature>> = (0..GROUPS)
            .map(|g| {
                let x0 = (g * PER_GROUP) as f64 * 3.0;
                let mut rows = vec![line(0, [x0, 1e5, x0 + 1.5, 1e5 + 0.5])];
                rows.extend((0..PER_GROUP).map(|k| {
                    let x = x0 + k as f64 * 3.0;
                    line(k + 1, [x, 0.0, x + 1.5, 0.5])
                }));
                rows
            })
            .collect();
        let extent = (GROUPS * PER_GROUP) as f64 * 3.0;
        groups.push(vec![line(0, [0.0, 0.0, extent, 1.0])]);
        let spans: Vec<GroupSpan> = groups
            .iter()
            .map(|rows| GroupSpan {
                rows: rows.len(),
                bounds: rows.iter().map(|f| f.bbox).reduce(|a, b| {
                    [
                        a[0].min(b[0]),
                        a[1].min(b[1]),
                        a[2].max(b[2]),
                        a[3].max(b[3]),
                    ]
                }),
            })
            .collect();
        let rows: usize = spans.iter().map(|s| s.rows).sum();
        let level_specs = options.levels.resolve(options.gsd_base).unwrap();
        let reprs =
            super::super::convert::level_representations(&level_specs, &options.representation);
        let lines = KindSet {
            polygons: false,
            lines: true,
        };
        let gate = StreamGate {
            options: &options,
            declared: Some(lines),
            size_fallback_ranking: true,
            accumulate_columns: false,
            shared_nodes: false,
            level_reprs: &reprs,
            line_widths: vec![2.0, 1.0],
            patch_widths: vec![],
            bounded_profile: false,
        };
        let AssignPath::Streamed { map_bytes, .. } =
            AssignPath::decide(&gate, rows as u64, spans.clone())
        else {
            panic!("the corridor's prediction must admit the streamed path");
        };
        let mut assigner =
            StreamAssigner::new(lines, &options, &level_specs, &reprs, (rows, &spans));
        assigner.watch_estimate(map_bytes, "corridor.parquet".into(), 1);
        let tables: Vec<FeatureTable> = groups.iter().map(|g| table(g)).collect();
        let areas = vec![0.0f32; PER_GROUP + 1];
        let mut warnings = Vec::new();
        let mut base = 0;
        for batch in tables.chunks(3) {
            let refs: Vec<ChunkRef<'_>> = batch
                .iter()
                .map(|t| {
                    let chunk = (t, &areas[..t.len()], base, t.len());
                    base += t.len();
                    chunk
                })
                .collect();
            assigner
                .push_batch(&refs, &MemoryBudget::with_available(None))
                .unwrap();
            warnings.extend(assigner.take_warning());
        }
        let peak_bytes = assigner.finish(rows).memory.cells as u64 * 100;
        assert!(
            peak_bytes > 4 * map_bytes,
            "the corridor must outgrow its prediction: {peak_bytes} B live, {map_bytes} B predicted"
        );
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        let crate::diagnostics::Diagnostic::AssignMemoryUnderestimated {
            predicted_bytes,
            observed_bytes,
            ..
        } = &warnings[0]
        else {
            panic!("{:?}", warnings[0]);
        };
        assert_eq!(*predicted_bytes, map_bytes);
        assert!(*observed_bytes > 64 << 20 && *observed_bytes <= peak_bytes);
        assert!(
            warnings[0].is_user_warning(),
            "Python raises it as a UserWarning"
        );
        let message = warnings[0].to_string();
        assert!(
            message.contains("memory estimate was low")
                && message.contains("gpio sort hilbert 'corridor.parquet'"),
            "{message}"
        );
    }

    /// #928 review: at an extreme `line_thinning` the cell index saturates
    /// at `i64::MAX`, so two far-apart lines share a key whose cell cannot
    /// be mapped back to coordinates. Evicting it after the first group
    /// would let the second line win a fresh copy of the cell.
    /// #928: the streamed assignment's tables equal the table path's, for
    /// every v1 config shape, whatever the chunking and the thread count.
    /// 40 000 features is above the sharded winner build's cutoff
    /// (`WINNER_CHUNK_FEATURES`) and the parallel fold's (4096 rows).
    #[test]
    fn saturated_cell_keys_stay_open_to_the_end() {
        let mut options = ConvertOptions {
            levels: LevelPlan::Gsds(vec![1000.0, 10.0]),
            coalesce_lines: false,
            ..Default::default()
        };
        options.assign.line_thinning = 1e-23;
        let line = |index: usize, c: f64| AssignFeature {
            index,
            bbox: [c, c, c + 1e5, c + 1e5],
            kind: FeatureKind::Line,
            sort_key: None,
            entry_level: None,
        };
        let feats = [line(0, 10.0), line(1, 20.0)];
        let areas = [0.0f32; 2];
        let reference = table_winner_tables_in(
            &mut table(&feats),
            areas.to_vec(),
            2,
            &options,
            Crs::Epsg4326,
        );
        let (streamed, _) =
            streamed_winner_tables_in(&feats, &areas, 2, &options, (1, true, None), Crs::Epsg4326);
        let mut levels = reference.min_levels.clone();
        levels.sort_unstable();
        assert_eq!(levels, [0, 1], "the lines share one saturated cell");
        assert_winner_tables_eq(&reference, &streamed, "saturated keys");
    }

    #[test]
    fn streamed_winner_tables_match_the_table_path() {
        let base = ConvertOptions {
            levels: LevelPlan::ZoomRange {
                min_zoom: 0,
                max_zoom: 12,
            },
            coalesce_lines: false,
            ..ConvertOptions::pre_964()
        };
        let square_band = ConvertOptions {
            representation: vec![super::super::convert::RepresentationBand::new(
                3,
                8,
                Representation::Square,
            )],
            ..base.clone()
        };
        let floored = ConvertOptions {
            gsd_base: 8192.0,
            ..base.clone()
        };
        let explicit = ConvertOptions {
            levels: LevelPlan::Gsds(vec![9000.0, 3100.0, 1700.0, 400.0, 130.0, 61.0, 10.0]),
            ..base.clone()
        };
        let partitioning = ConvertOptions {
            mode: Mode::Partitioning,
            ..base.clone()
        };
        let mut no_budget = base.clone();
        no_budget.density.enabled = false;
        let plan_kinds = ConvertOptions {
            save_plan: Some("unused.plan".into()),
            ..base.clone()
        };
        let sorted_base = base.clone();
        let mut coarse_lines = base.clone();
        coarse_lines.assign.line_thinning = 3.0;
        let cases = [
            ("default", base),
            ("square band", square_band),
            ("floored residual", floored),
            ("explicit non-halving --gsd", explicit),
            ("partitioning", partitioning),
            ("no density budget", no_budget),
            ("kinds for --save-plan", plan_kinds),
            ("coarser line cells", coarse_lines),
            ("spatially sorted", sorted_base),
        ];
        // One-row chunks cost a parallel dispatch each, so they run over
        // fewer features: 40 000 of them took minutes.
        let sizes: [(usize, &[usize]); 2] = [(40_000, &[777, usize::MAX]), (2_000, &[1])];
        let runs = cases
            .iter()
            .enumerate()
            .flat_map(|(seed, (name, options))| sizes.map(|s| (seed, *name, options, s)));
        for (seed, name, options, (features, chunkings)) in runs {
            let finest = *options
                .levels
                .resolve(options.gsd_base)
                .unwrap()
                .last()
                .unwrap();
            let sorted = name == "spatially sorted";
            let (feats, areas, rows) =
                stream_fixture(features, 0x928 + seed as u64, finest.0, sorted);
            let mut reference = None;
            for threads in [1usize, 8] {
                let pool = rayon::ThreadPoolBuilder::new()
                    .num_threads(threads)
                    .build()
                    .unwrap();
                let tables = pool.install(|| {
                    table_winner_tables(&mut table(&feats), areas.clone(), rows, options)
                });
                match &reference {
                    None => reference = Some(tables),
                    Some(r) => assert_winner_tables_eq(r, &tables, name),
                }
            }
            let reference = reference.unwrap();
            assert!(
                reference
                    .min_levels
                    .iter()
                    .any(|&l| l != UNASSIGNED_LEVEL && l > 0),
                "{name}: some row must lose a coarse level"
            );
            assert_eq!(
                reference.carriers.iter().any(|c| !c.is_empty()),
                name != "partitioning",
                "{name}: carriers only where the accumulator runs"
            );
            for &chunk_rows in chunkings {
                let (streamed, kept) =
                    streamed_winner_tables(&feats, &areas, rows, options, (chunk_rows, false));
                let what = format!("{name}, chunk {chunk_rows}");
                assert_winner_tables_eq(&reference, &streamed, &what);
                let (evicted, closed) =
                    streamed_winner_tables(&feats, &areas, rows, options, (chunk_rows, true));
                assert_winner_tables_eq(&reference, &evicted, &format!("{what}, evicting"));
                if name == "default" && chunk_rows == 777 {
                    // Unsorted rows: every group spans nearly the whole
                    // extent, so only cells at its edge close early.
                    assert!(
                        closed.cells * 100 >= kept.cells * 99 && closed.patches == kept.patches,
                        "{what}: unsorted input must evict almost nothing \
                         ({} of {} cells, {} of {} patches)",
                        closed.cells,
                        kept.cells,
                        closed.patches,
                        kept.patches
                    );
                }
                if sorted && chunk_rows == 777 {
                    assert!(
                        closed.cells < kept.cells / 2 && closed.patches < kept.patches / 2,
                        "{what}: eviction must bound the live maps ({} of {} cells, \
                         {} of {} patches)",
                        closed.cells,
                        kept.cells,
                        closed.patches,
                        kept.patches
                    );
                }
            }
        }
    }

    /// #928: a convert with the switch on streams (and says so) for a
    /// polygon + line input, falls back for points, and in both cases writes
    /// the same overview and plan bytes as the table path. Multi-part, with
    /// row groups and read batches that split across several readers.
    #[test]
    fn stream_assign_converts_byte_identically() {
        use super::super::assign_stream::{last_path_streamed, with_stream_assign};
        let dir = tempfile::tempdir().unwrap();
        let parts = dir.path().join("parts");
        std::fs::create_dir(&parts).unwrap();
        let shapes = |points: usize, lines: usize, polys: usize, seed: f64| {
            mixed_geometries(points, lines, polys)
                .into_iter()
                .enumerate()
                .map(|(i, g)| {
                    use geo::MapCoords;
                    let s = 1.0 + ((i as f64 * seed).sin() * 0.5);
                    Some(g.map_coords(|c| geo::coord! { x: c.x * s * 0.01, y: c.y * s * 0.01 }))
                })
                .collect::<Vec<Option<Geometry<f64>>>>()
        };
        let write = |path: &Path, geoms: Vec<Option<Geometry<f64>>>| {
            let values: Vec<f64> = (0..geoms.len()).map(|i| i as f64).collect();
            write_input_with_f64_row_groups(path, &geoms, "rank", &values, Some(25));
        };
        write(&parts.join("a.parquet"), shapes(0, 140, 160, 1.3));
        let mut b = shapes(0, 90, 120, 2.9);
        b[17] = None; // a skipped row
        write(&parts.join("b.parquet"), b);
        let points = dir.path().join("points.parquet");
        write(&points, shapes(300, 0, 0, 0.7));

        let run = |input: &Path, on: bool, tag: &str| {
            let out = dir.path().join(format!("{tag}-{on}.parquet"));
            let plan = dir.path().join(format!("{tag}-{on}.plan"));
            let options = ConvertOptions {
                levels: LevelPlan::ZoomRange {
                    min_zoom: 0,
                    max_zoom: 9,
                },
                coalesce_lines: false,
                no_auto_rank: true,
                read_batch_size: 7,
                read_workers: 3,
                save_plan: Some(plan.clone()),
                ..Default::default()
            };
            let pool = rayon::ThreadPoolBuilder::new()
                .num_threads(6)
                .build()
                .unwrap();
            pool.install(|| {
                with_stream_assign(on, || {
                    super::super::convert::convert_to_overviews(input, &out, &options).unwrap();
                    assert_eq!(
                        last_path_streamed(),
                        Some(on && tag == "mixed"),
                        "{tag} path"
                    );
                })
            });
            (std::fs::read(out).unwrap(), std::fs::read(plan).unwrap())
        };
        for (input, tag) in [(parts.as_path(), "mixed"), (points.as_path(), "points")] {
            let (table_out, table_plan) = run(input, false, tag);
            let (stream_out, stream_plan) = run(input, true, tag);
            assert!(table_out == stream_out, "{tag}: overview bytes differ");
            assert!(table_plan == stream_plan, "{tag}: plan bytes differ");
        }
    }

    /// #875: a square band bypasses the gate. With thinning off every polygon
    /// is a cell winner, so rate losers must vanish without any area credit.
    #[test]
    fn carrier_square_band_excludes_polygon_budget_losers() {
        let mut options = ConvertOptions {
            levels: LevelPlan::ZoomRange {
                min_zoom: 0,
                max_zoom: 10,
            },
            representation: vec![super::super::convert::RepresentationBand::new(
                0,
                9,
                Representation::Square,
            )],
            ..Default::default()
        };
        options.density.kinds.polygons = true;
        let gsd = options.levels.resolve(options.gsd_base).unwrap()[0].0;
        let mut features = table(
            &(0..600)
                .map(|i| AssignFeature {
                    index: i,
                    bbox: [i as f64, 0.0, i as f64 + gsd * 0.4, gsd * 0.4],
                    kind: FeatureKind::Polygon,
                    sort_key: None,
                    entry_level: None,
                })
                .collect::<Vec<_>>(),
        );
        let tables = carrier_winner_tables(
            &mut features,
            vec![(gsd * 0.4).powi(2) as f32; 600],
            &options,
        );
        assert!(tables.min_levels.iter().any(|&ml| ml > 0), "budget binds");
        assert!(tables.carriers.iter().all(CarrierRows::is_empty));
    }

    /// #875: without --drop-polygons, including with polygon thinning,
    /// carriers must equal those built from the old, post-budget levels.
    #[test]
    fn carriers_without_drop_polygons_match_post_budget_levels() {
        let (mut feats, _, mut areas) = ten_dropped_fields();
        // Visible polygons competing for thinning cells, alongside the tiny
        // fields: both the gate and thinning must contribute carriers.
        for i in 10..610 {
            feats.push(AssignFeature {
                index: i,
                bbox: [i as f64, 0.0, i as f64 + 2000.0, 2000.0],
                kind: FeatureKind::Polygon,
                sort_key: None,
                entry_level: None,
            });
            areas.push(4_000_000.0);
        }
        // Make the budget bind on points, so the non-budgeted polygon path
        // is exercised rather than apply_density_budget's empty-kind return.
        for i in 610..1210 {
            feats.push(AssignFeature {
                index: i,
                bbox: [i as f64, 0.0, i as f64, 0.0],
                kind: FeatureKind::Point,
                sort_key: None,
                entry_level: None,
            });
            areas.push(0.0);
        }
        for thinning in [0.0, 1.0] {
            let mut options = ConvertOptions {
                levels: LevelPlan::Gsds(vec![1000.0, 10.0]),
                ..Default::default()
            };
            options.assign.polygon_thinning = thinning;
            options.assign.point_thinning = 0.0;
            let mut features = table(&feats);
            let gsds = [1000.0, 10.0];
            let reprs = [Representation::Geometry; 2];
            let cw = assign_levels_bounded(&features, &gsds, &options.assign, u64::MAX, &reprs);
            let budgeted =
                apply_density_budget(&cw, &features, &gsds, &options.assign, &options.density);
            assert_eq!(&cw.assignments[..610], &budgeted.assignments[..610]);
            assert_ne!(&cw.assignments[610..], &budgeted.assignments[610..]);
            let levels: Vec<u8> = budgeted.assignments.iter().map(|a| a.min_level).collect();
            let expected = build_carriers(
                &options,
                &features,
                &levels,
                areas.clone(),
                &[(1000.0, None), (10.0, None)],
                &reprs,
            );
            assert!(!expected[0].is_empty(), "the accumulator is active");
            if thinning > 0.0 {
                assert!(expected[0].len() > 500, "thinning losers keep squares");
            }
            let tables = carrier_winner_tables(&mut features, areas.clone(), &options);
            assert_eq!(tables.carriers, expected, "polygon_thinning={thinning}");
            assert_eq!(tables.min_levels, levels);
        }
    }

    // ---- #570: the chain tables are built once, in pass 1 -------------------

    type PlainTable = std::collections::HashMap<usize, (Option<Geometry<f64>>, i32)>;

    /// A chain table's entries without the take-once slots, for comparing.
    fn plain_tables(tables: Vec<Option<CoalesceTable>>) -> Vec<Option<PlainTable>> {
        tables
            .into_iter()
            .map(|t| {
                t.map(|t| {
                    t.into_iter()
                        .map(|(k, (g, c))| (k, (g.into_inner().unwrap().map(|g| *g), c)))
                        .collect()
                })
            })
            .collect()
    }

    fn clone_table(t: &CoalesceTable) -> CoalesceTable {
        t.iter()
            .map(|(&k, (g, c))| {
                let g = g.lock().unwrap().clone();
                (k, (super::super::convert::ChainGeometry::new(g), *c))
            })
            .collect()
    }

    /// A chain table no real build could produce, so its presence in pass 2's
    /// output proves the table was REUSED rather than rebuilt.
    fn sentinel_table(rep: usize) -> CoalesceTable {
        let mut t = CoalesceTable::new();
        t.insert(
            rep,
            (
                super::super::convert::ChainGeometry::new(Some(Box::new(Geometry::LineString(
                    LineString::from(vec![(0.0, 0.0), (1.0, 1.0)]),
                )))),
                7,
            ),
        );
        t
    }

    fn emit_levels(zooms: &[u8]) -> Vec<EmitLevel> {
        zooms
            .iter()
            .enumerate()
            .map(|(i, &z)| EmitLevel {
                orig: i as u8,
                gsd: 1000.0 / (i + 1) as f64,
                zoom: Some(z),
                hint: 10,
            })
            .collect()
    }

    /// A scratch of `chains` separate 10-segment polylines, so every
    /// non-canonical level has chains to count and to merge.
    fn chained_scratch(chains: usize) -> CoalesceScratch {
        let mut geoms = Vec::new();
        for c in 0..chains {
            let y = c as f64 * 0.5;
            for k in 0..10 {
                let x0 = -20.0 + k as f64 * 0.01;
                geoms.push(Crs::Epsg4326.geometry_to_mercator(Geometry::LineString(
                    LineString::from(vec![(x0, y), (x0 + 0.005, y + 0.001), (x0 + 0.01, y)]),
                )));
            }
        }
        CoalesceScratch {
            rows: (0..geoms.len()).collect(),
            sort_keys: vec![None; geoms.len()],
            groups: None,
            geoms,
        }
    }

    /// A run that saves a plan keeps every level's chain table, above its
    /// zoom ceiling too: the plan carries them to the shards (#546). Without
    /// a plan to save, a table the ceiling will not materialize is dropped.
    #[test]
    fn a_saved_plan_keeps_every_levels_chain_table() {
        let scratch = chained_scratch(40);
        let level_specs: Vec<(f64, Option<u8>)> = (0..6u8)
            .map(|z| (20_000.0 / f64::from(1u32 << z), Some(z + 4)))
            .collect();
        let finest = level_specs.len() - 1;
        let build = |save_plan: Option<std::path::PathBuf>| {
            let options = ConvertOptions {
                zoom_ceiling: Some(6),
                save_plan,
                ..ConvertOptions::pre_964()
            };
            coalesce_level_counts(
                MemoryBudget::with_available(None),
                &scratch,
                &level_specs,
                &options,
                &crate::diagnostics::Diagnostics::default(),
            )
        };
        let (capped_counts, capped) = build(None);
        let (saved_counts, saved) = build(Some("convert.plan".into()));
        assert_eq!(saved_counts, capped_counts);
        let kept = |b: &CoalesceBuild| b.tables.iter().map(Option::is_some).collect::<Vec<_>>();
        assert_eq!(kept(&capped), [true, true, true, false, false, false]);
        assert_eq!(kept(&saved), [true, true, true, true, true, false]);
        assert!(saved.tables[finest].is_none());
        assert!(saved.merged, "10-segment polylines merge");
        assert_eq!(saved_counts[finest], scratch.rows.len());
    }

    /// #817 T1: convert's O(dataset) leftovers (the line scratch, the chain
    /// tables) are freed across the pool, not by one thread at scope end.
    #[test]
    fn release_in_parallel_frees_on_several_threads() {
        struct Arrive;
        impl Drop for Arrive {
            fn drop(&mut self) {
                super::super::testutil::rendezvous::arrive("release");
            }
        }
        let items: Vec<Arrive> = (0..4).map(|_| Arrive).collect();
        let pool = super::super::testutil::rendezvous::pool(4);
        let _guard = super::super::testutil::rendezvous::arm("release", 4);
        pool.install(|| release_in_parallel(items));
        assert!(
            super::super::testutil::rendezvous::met(),
            "the 4 drops never ran at once"
        );
    }

    /// #817 B1 review: a widened drain slot also admits a WKB chunk of up to
    /// 10,000 rows, so a ladder of 128-row groups must not price the slot
    /// at 128 rows (the drain would hold far more than the read it reuses).
    #[test]
    fn drain_slot_is_priced_at_least_at_a_wkb_chunk() {
        let mut opts = OverviewWriterOptions::new(Mode::Duplicating, three_levels());
        opts.max_row_group_size = 128;
        let counts = [1_000usize, 50_000, 200_000];
        let row = Some(100u64);
        let group = encode_price(&opts, &counts, Mode::Duplicating, row, 1).bytes;
        let chunk = crate::overview::writer::WKB_ENCODE_CHUNK_ROWS as u64;
        let slot = encode_price(&opts, &counts, Mode::Duplicating, row, chunk).bytes;
        assert!(group < slot, "group {group} B vs slot {slot} B");
        assert_eq!(slot, 10_000 * 100 * ENCODE_COPIES);
    }

    /// #817 A2: the exact-endpoint join (phase 1 of the chain stage) does
    /// not depend on the level, so one run serves every level.
    #[test]
    fn chain_stage_runs_the_exact_join_once_for_all_levels() {
        let scratch = chained_scratch(40);
        let level_specs: Vec<(f64, Option<u8>)> = (0..6u8)
            .map(|z| (20_000.0 / f64::from(1u32 << z), Some(z + 4)))
            .collect();
        let options = ConvertOptions::default();
        // One pool thread: the counter is thread-local, and every level's
        // stage runs on that thread.
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(1)
            .build()
            .unwrap();
        let joins = pool.install(|| {
            super::super::coalesce::EXACT_JOINS.with(|c| c.set(0));
            for _ in 0..2 {
                coalesce_level_counts(
                    MemoryBudget::with_available(None),
                    &scratch,
                    &level_specs,
                    &options,
                    &crate::diagnostics::Diagnostics::default(),
                );
            }
            super::super::coalesce::EXACT_JOINS.with(std::cell::Cell::get)
        });
        assert_eq!(joins, 2, "one exact join per chain stage, not per level");
    }

    /// #817 A2 review: a single-level ladder's only level is canonical and
    /// verbatim, so no chain stage needs the exact join.
    #[test]
    fn single_level_ladder_skips_the_exact_join() {
        let scratch = chained_scratch(40);
        let level_specs = [(20_000.0, Some(4u8))];
        let options = ConvertOptions::default();
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(1)
            .build()
            .unwrap();
        let joins = pool.install(|| {
            super::super::coalesce::EXACT_JOINS.with(|c| c.set(0));
            let (_, build) = coalesce_level_counts(
                MemoryBudget::with_available(None),
                &scratch,
                &level_specs,
                &options,
                &crate::diagnostics::Diagnostics::default(),
            );
            assert!(build.tables.iter().all(Option::is_none));
            super::super::coalesce::EXACT_JOINS.with(std::cell::Cell::get)
        });
        assert_eq!(joins, 0, "no level coalesces, so no exact join");
    }

    /// How many levels' chain stages may run at once: the memory budget over
    /// one level's modelled transient, never below one, never above the plan.
    #[test]
    fn chain_stage_wave_is_bounded_by_the_budget() {
        let per_level = 100 * CHAIN_STAGE_TRANSIENT_FACTOR;
        // No lines: only the modelled bytes are resident.
        let resident = chain_stage_resident_bytes(0, 100);
        assert_eq!(chain_stage_wave(7, 0, 100, u64::MAX), 7, "unbounded: all");
        assert_eq!(chain_stage_wave(7, 0, 100, resident + per_level * 3), 3);
        assert_eq!(chain_stage_wave(7, 0, 100, resident + per_level * 3 + 1), 3);
        assert_eq!(chain_stage_wave(7, 0, 100, 1), 1, "never below one level");
        assert_eq!(chain_stage_wave(7, 0, 0, 1), 7, "no line bytes: no bound");
        assert_eq!(chain_stage_wave(0, 0, 100, u64::MAX), 1);
    }

    /// The line scratch and the exact join are resident before any level
    /// runs, so they come off the budget before it is split into levels
    /// (#851): a budget holding them plus one level runs one level at a time.
    #[test]
    fn chain_stage_waves_leave_room_for_what_every_level_shares() {
        let lines = 1_000_000;
        let modelled = 200 * lines as u64;
        let per_level = modelled * CHAIN_STAGE_TRANSIENT_FACTOR;
        let budget = chain_stage_resident_bytes(lines, modelled) + per_level;
        assert_eq!(chain_stage_wave(14, lines, modelled, budget), 1);
    }

    /// Running the levels in bounded waves changes the peak, never the result:
    /// counts, tables and the merged verdict match the all-at-once build.
    #[test]
    fn chain_stage_waves_do_not_change_the_result() {
        let scratch = chained_scratch(40);
        let level_specs: Vec<(f64, Option<u8>)> = (0..6u8)
            .map(|z| (20_000.0 / f64::from(1u32 << z), Some(z + 4)))
            .collect();
        let finest = level_specs.len() - 1;
        let options = ConvertOptions::default();
        let run = |wave: usize| {
            coalesce_level_counts_in_waves(
                &scratch,
                CoalesceCountPlan {
                    level_specs: &level_specs,
                    finest,
                    options: &options,
                    wave,
                },
                &crate::diagnostics::Diagnostics::default(),
            )
        };
        let (all_counts, all_build) = run(level_specs.len());
        for wave in [1, 2, 4] {
            let (counts, build) = run(wave);
            assert_eq!(counts, all_counts, "wave {wave}");
            assert_eq!(build.merged, all_build.merged, "wave {wave}");
            assert_eq!(
                plain_tables(build.tables),
                plain_tables(
                    all_build
                        .tables
                        .iter()
                        .map(|t| t.as_ref().map(clone_table))
                        .collect()
                ),
                "wave {wave}"
            );
        }
    }

    /// #851: pass 2 moves a rep's merged geometry out of the table when it
    /// emits the rep, so the table frees its chains as pass 2 advances; the
    /// rep's count stays for the `coalesced_count` column.
    #[test]
    fn emitting_a_chain_rep_frees_its_geometry() {
        let table = sentinel_table(100);
        assert!(take_chain_geometry(&table, 7).is_none(), "not a rep");
        let g = take_chain_geometry(&table, 100).expect("the rep's chain");
        assert_eq!(count_vertices(&g), 2);
        let (slot, count) = &table[&100];
        assert!(
            slot.lock().unwrap().is_none(),
            "the table still holds the chain"
        );
        assert_eq!(*count, 7);
    }

    /// #851: a chain table's slots stay allocated until convert returns,
    /// after pass 2 has moved every geometry out, so a slot must not carry
    /// the geometry inline (it was 80 B with an inline `Geometry`). Compared
    /// with a boxed byte, not a byte count: `Mutex` differs by platform.
    #[test]
    fn a_chain_table_slot_is_small() {
        assert_eq!(
            std::mem::size_of::<super::super::convert::ChainGeometry>(),
            std::mem::size_of::<std::sync::Mutex<Option<Box<u8>>>>(),
            "a chain slot holds its geometry behind one pointer"
        );
    }

    /// Pass 2 takes pass 1's prebuilt tables verbatim, level by level, and
    /// never touches the canonical level's (#570).
    #[test]
    fn pass2_reuses_the_prebuilt_chain_tables() {
        let planned = emit_levels(&[4, 5, 6]);
        let finest = 2;
        let prebuilt = CoalesceBuild {
            tables: vec![Some(sentinel_table(100)), Some(sentinel_table(200)), None],
            merged: true,
        };
        let (tables, merged) = pass2_coalesce(
            Some(prebuilt),
            CoalescePlan {
                planned: &planned,
                kept: planned.len(),
                finest,
                options: &ConvertOptions::default(),
            },
        )
        .unwrap();
        assert_eq!(tables.len(), 3);
        assert_eq!(tables[0].as_ref().map(|t| t.len()), Some(1));
        assert!(tables[0].as_ref().unwrap().contains_key(&100));
        assert!(tables[1].as_ref().unwrap().contains_key(&200));
        assert!(
            tables[2].is_none(),
            "the canonical level is verbatim: no chain table"
        );
        assert!(merged, "the merged verdict rides along with the tables");
    }

    /// With coalescing off there are no tables and nothing merged.
    #[test]
    fn pass2_has_no_chain_tables_without_coalescing() {
        let planned = emit_levels(&[4, 5]);
        let (tables, merged) = pass2_coalesce(
            None,
            CoalescePlan {
                planned: &planned,
                kept: planned.len(),
                finest: 1,
                options: &ConvertOptions::default(),
            },
        )
        .unwrap();
        assert_eq!(tables.len(), 2);
        assert!(tables.iter().all(Option::is_none));
        assert!(!merged);
    }

    /// A level whose table is missing is an error. It used to fall back to
    /// rebuilding from the line scratch, which a shard had already given up
    /// (#546 review: `expect` on a scratch that was not there).
    #[test]
    fn pass2_refuses_a_missing_chain_table() {
        let planned = emit_levels(&[4, 5, 6]);
        let prebuilt = CoalesceBuild {
            tables: vec![Some(sentinel_table(100)), None, None],
            merged: true,
        };
        let err = pass2_coalesce(
            Some(prebuilt),
            CoalescePlan {
                planned: &planned,
                kept: planned.len(),
                finest: 2,
                options: &ConvertOptions::default(),
            },
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("no coalesce chain table for level 1"), "{err}");
    }

    /// The per-level cache predicate must agree with the prefix the ceiling
    /// actually materializes — otherwise pass 1 caches tables pass 2 throws
    /// away (wasted memory) or drops ones it wants (a needless rebuild).
    #[test]
    fn level_within_ceiling_agrees_with_the_materialized_prefix() {
        let planned = emit_levels(&[3, 4, 5, 6, 7]);
        for ceiling in [None, Some(0), Some(3), Some(5), Some(7), Some(9)] {
            let kept = levels_at_or_above_ceiling(&planned, ceiling);
            for (i, e) in planned.iter().enumerate() {
                assert_eq!(
                    level_within_ceiling(e.zoom, ceiling),
                    i < kept,
                    "level {i} (zoom {:?}) under ceiling {ceiling:?}",
                    e.zoom
                );
            }
        }
    }

    /// The pre-#650 `scan_chunk` loop, verbatim but for the decode, which
    /// it does the old way: convert every row, then scan the copy.
    fn pre_650_scan_chunk(
        field: &Field,
        gcol: &dyn Array,
        mask: Option<&[Option<bool>]>,
        bbox_query: Option<&BboxQuery>,
        collect_lines: LineCollect,
        want_areas: bool,
    ) -> ChunkScan {
        use super::super::convert::scan_feature;
        use crate::batch_processor::extract_geometries_opt_from_array;

        let garr = from_arrow_array(gcol, field).unwrap();
        let mut geoms = Vec::new();
        extract_geometries_opt_from_array(
            garr.as_ref(),
            &mut geoms,
            &crate::diagnostics::Diagnostics::default(),
        )
        .unwrap();
        let mut out = ChunkScan {
            features: FeatureTable::new(),
            tally: super::super::convert::BboxTally::default(),
            areas: Vec::new(),
            junctions: Vec::new(),
            kept_row: vec![false; geoms.len()],
            lines: Vec::new(),
            line_count: 0,
            line_bytes: 0,
            point_count: 0,
            skipped_rows: 0,
        };
        for (i, gopt) in geoms.iter().enumerate() {
            if let Some(m) = mask {
                if m[i] != Some(true) {
                    continue;
                }
            }
            let Some(g) = gopt.as_ref() else {
                out.skipped_rows += 1;
                continue;
            };
            let Some((kind, source)) = scan_feature(g) else {
                out.skipped_rows += 1;
                continue;
            };
            let g = &Crs::Epsg4326.geometry_to_mercator(g.clone());
            let fbbox = scan_feature(g).unwrap().1;
            if let Some(q) = bbox_query {
                if !q.intersects(&fbbox) {
                    continue;
                }
            }
            if matches!(kind, FeatureKind::Point) {
                out.point_count += 1;
            }
            if collect_lines != LineCollect::Off && matches!(kind, FeatureKind::Line) {
                out.line_count += 1;
                out.line_bytes += collected_line_bytes(g);
                if collect_lines == LineCollect::Collect {
                    out.lines.push(ChunkLine {
                        local_row: i,
                        local_feat_pos: out.features.len(),
                        geom: g.clone(),
                    });
                }
            }
            out.kept_row[i] = true;
            if want_areas {
                out.areas.push(polygon_area_f32(g));
            }
            out.tally.observe(&source, &fbbox, Crs::Epsg4326, i);
            out.features.push(&AssignFeature {
                index: i,
                bbox: fbbox,
                kind,
                sort_key: None,
                entry_level: None,
            });
        }
        out
    }

    /// Assert `scan_chunk` over `gcol` matches [`pre_650_scan_chunk`] in
    /// every output, for every coalescing mode, with and without areas,
    /// the attribute filter (`mask`) and the regional extract (`region`).
    #[expect(
        clippy::too_many_arguments,
        reason = "#650: test seam mirrors the independent scan oracle inputs"
    )]
    fn scan_chunk_for_test(
        field: &Field,
        col: &dyn Array,
        base: usize,
        mask: Option<&[Option<bool>]>,
        bbox: Option<&BboxQuery>,
        crs: Crs,
        collect: LineCollect,
        areas: bool,
        timers: &Pass1Timers,
        diagnostics: &crate::diagnostics::Diagnostics,
    ) -> Result<ChunkScan, ConvertError> {
        let file = tempfile::NamedTempFile::new().unwrap();
        write_input_with_f64(
            file.path(),
            &[Some(Geometry::Point(geo::Point::new(0.0, 0.0)))],
            "rank",
            &[1.0],
        );
        let source = ConvertSource::resolve_path(file.path()).unwrap();
        let options = ConvertOptions::default();
        let config = options.validate().unwrap();
        let descriptor = source.resolved_schema().unwrap();
        let budget = MemoryBudget::with_available(None);
        let ctx = Pass1Ctx {
            source: &source,
            reader: &source,
            descriptor,
            config: &config,
            budget: &budget,
            diagnostics,
            acc_cols: &[],
            selected_row_groups: None,
            bbox_query: bbox,
            mask: None,
            bound_filter: None,
            crs,
            assign: &AssignPath::Table("a test context"),
        };
        scan_chunk(
            &ctx,
            field,
            col,
            base,
            mask,
            ScanCollection {
                collect_lines: collect,
                want_areas: areas,
                junctions: false,
            },
            timers,
        )
    }

    fn assert_scan_chunk_matches_pre_650(
        what: &str,
        field: &Field,
        gcol: &dyn Array,
        mask: &[Option<bool>],
        region: &[f64; 4],
    ) {
        let region = BboxQuery::new(region);
        for collect in [LineCollect::Off, LineCollect::Tally, LineCollect::Collect] {
            for want_areas in [false, true] {
                for m in [None, Some(mask)] {
                    for bb in [None, Some(&region)] {
                        let got = scan_chunk_for_test(
                            field,
                            gcol,
                            0,
                            m,
                            bb,
                            Crs::Epsg4326,
                            collect,
                            want_areas,
                            &Pass1Timers::default(),
                            &crate::diagnostics::Diagnostics::default(),
                        )
                        .unwrap();
                        let want = pre_650_scan_chunk(field, gcol, m, bb, collect, want_areas);
                        let case = format!(
                            "{what}: collect {:?} areas {want_areas} mask {} bbox {}",
                            collect as u8,
                            m.is_some(),
                            bb.is_some()
                        );
                        assert_eq!(
                            format!("{:?}", got.features),
                            format!("{:?}", want.features),
                            "{case}"
                        );
                        assert_eq!(got.tally, want.tally, "{case}");
                        let area_bits =
                            |a: &[f32]| a.iter().map(|v| v.to_bits()).collect::<Vec<_>>();
                        assert_eq!(area_bits(&got.areas), area_bits(&want.areas), "{case}");
                        assert_eq!(got.kept_row, want.kept_row, "{case}");
                        let lines = |s: &ChunkScan| {
                            s.lines
                                .iter()
                                .map(|l| (l.local_row, l.local_feat_pos, l.geom.clone()))
                                .collect::<Vec<_>>()
                        };
                        assert_eq!(lines(&got), lines(&want), "{case}");
                        assert_eq!(got.line_count, want.line_count, "{case}");
                        assert_eq!(got.line_bytes, want.line_bytes, "{case}");
                        assert_eq!(got.point_count, want.point_count, "{case}");
                        assert_eq!(got.skipped_rows, want.skipped_rows, "{case}");
                    }
                }
            }
        }
    }

    /// Nine kinds of row, four times over: null, point, line with signed
    /// zeros, polygon, multipolygon, NaN in one axis, NaN in both (WKB's and
    /// native arrays' empty point), a second line, a second point.
    fn pre_650_fixture_rows() -> Vec<Option<Geometry<f64>>> {
        use geo::MultiPolygon;
        let square = |x: f64, y: f64, s: f64| {
            Polygon::new(
                LineString::from(vec![(x, y), (x + s, y), (x + s, y + s), (x, y + s), (x, y)]),
                vec![],
            )
        };
        (0..36)
            .map(|i| {
                let f = f64::from(i);
                match i % 9 {
                    0 => None,
                    1 => Some(Geometry::Point(Point::new(f, -f))),
                    2 => Some(Geometry::LineString(LineString::from(vec![
                        (-0.0, f),
                        (0.0, f + 1.0),
                        (f, 2.0),
                    ]))),
                    3 => Some(Geometry::Polygon(square(f, f, 0.5))),
                    4 => Some(Geometry::MultiPolygon(MultiPolygon::new(vec![
                        square(-f, 0.0, 1.0),
                        square(f, 1.0, 2.0),
                    ]))),
                    5 => Some(Geometry::Point(Point::new(f64::NAN, f))),
                    6 => Some(Geometry::Point(Point::new(f64::NAN, f64::NAN))),
                    7 => Some(Geometry::LineString(LineString::from(vec![
                        (f, f),
                        (f + 3.0, f + 0.5),
                    ]))),
                    _ => Some(Geometry::Point(Point::new(-f, 0.0))),
                }
            })
            .collect()
    }

    /// The fixture's attribute-filter mask: dropped, NULL and kept rows.
    fn pre_650_fixture_mask(n: usize) -> Vec<Option<bool>> {
        (0..n)
            .map(|i| match i % 7 {
                0 => Some(false),
                3 => None,
                _ => Some(true),
            })
            .collect()
    }

    /// The fixture's regional extract: misses some rows on each side.
    const PRE_650_REGION: [f64; 4] = [-5.0, -40.0, 20.0, 40.0];

    /// #650: `scan_chunk` reads each geometry in place and builds a
    /// `geo::Geometry` only for the rows that keep one (coalesced lines, or
    /// every row when the #384 accumulator wants areas). Every output must
    /// match the pre-#650 body, which decoded the whole chunk and ran
    /// `scan_feature` on each row, for every coalescing mode and gate.
    #[test]
    fn scan_chunk_in_place_matches_decode_then_scan() {
        use arrow_array::BinaryArray;

        // WKB spells the empty point `POINT(NaN NaN)`; `geometry_to_wkb`
        // writes the NaN rows as such.
        let rows: Vec<Option<Vec<u8>>> = pre_650_fixture_rows()
            .iter()
            .map(|g| g.as_ref().map(|g| crate::wkb::geometry_to_wkb(g).unwrap()))
            .collect();
        let refs: Vec<Option<&[u8]>> = rows.iter().map(|r| r.as_deref()).collect();
        let gcol = BinaryArray::from(refs);
        let mut md = std::collections::HashMap::new();
        md.insert(
            "ARROW:extension:name".to_string(),
            "geoarrow.wkb".to_string(),
        );
        let field = Field::new("geometry", DataType::Binary, true).with_metadata(md);
        let mask = pre_650_fixture_mask(rows.len());
        assert_scan_chunk_matches_pre_650("wkb", &field, &gcol, &mask, &PRE_650_REGION);
    }

    /// #650 over native GeoArrow columns: the mixed `Geometry` array in both
    /// coordinate layouts, and the single-type line and polygon arrays a
    /// GeoParquet file with native encoding most often holds.
    #[test]
    fn scan_chunk_in_place_matches_decode_then_scan_on_native_arrays() {
        use geoarrow::array::{GeometryBuilder, LineStringBuilder, PolygonBuilder};
        use geoarrow::datatypes::{
            CoordType, Dimension, GeometryType, LineStringType, PolygonType,
        };
        use geoarrow_array::GeoArrowArray;

        let geoms = pre_650_fixture_rows();
        let only = |keep: fn(&Geometry<f64>) -> bool| -> Vec<Option<Geometry<f64>>> {
            geoms.iter().map(|g| g.clone().filter(keep)).collect()
        };
        let lines = only(|g| matches!(g, Geometry::LineString(_)));
        let polygons = only(|g| matches!(g, Geometry::Polygon(_)));
        let mask = pre_650_fixture_mask(geoms.len());
        let md = std::sync::Arc::<geoarrow::datatypes::Metadata>::default;
        for ct in [CoordType::Separated, CoordType::Interleaved] {
            let arrays: [(&str, std::sync::Arc<dyn GeoArrowArray>); 3] = [
                (
                    "geometry",
                    std::sync::Arc::new(
                        GeometryBuilder::from_nullable_geometries(
                            &geoms,
                            GeometryType::new(md()).with_coord_type(ct),
                        )
                        .unwrap()
                        .finish(),
                    ),
                ),
                (
                    "linestring",
                    std::sync::Arc::new(
                        LineStringBuilder::from_nullable_geometries(
                            &lines,
                            LineStringType::new(Dimension::XY, md()).with_coord_type(ct),
                        )
                        .unwrap()
                        .finish(),
                    ),
                ),
                (
                    "polygon",
                    std::sync::Arc::new(
                        PolygonBuilder::from_nullable_geometries(
                            &polygons,
                            PolygonType::new(Dimension::XY, md()).with_coord_type(ct),
                        )
                        .unwrap()
                        .finish(),
                    ),
                ),
            ];
            for (name, array) in arrays {
                let field = array.data_type().to_field("geometry", true);
                let gcol = array.to_array_ref();
                assert_scan_chunk_matches_pre_650(
                    &format!("{name} {ct:?}"),
                    &field,
                    gcol.as_ref(),
                    &mask,
                    &PRE_650_REGION,
                );
            }
        }
    }

    /// #650: `ScanRows` skips the scan of a row the attribute filter drops,
    /// but still reads it, so a value the reader rejects fails the chunk
    /// whether or not the filter keeps it, with the pre-#650 error: the
    /// reader's message, under the chunk's global row range.
    #[test]
    fn scan_chunk_fails_on_an_unreadable_row_the_filter_drops() {
        use crate::batch_processor::extract_geometries_opt_from_array;
        use arrow_array::StringArray;

        let gcol = StringArray::from(vec![Some("POINT (1 2)"), Some("POINT (1"), None]);
        let mut md = std::collections::HashMap::new();
        md.insert(
            "ARROW:extension:name".to_string(),
            "geoarrow.wkt".to_string(),
        );
        let field = Field::new("geometry", DataType::Utf8, true).with_metadata(md);
        let garr = from_arrow_array(&gcol, &field).unwrap();
        let read_err = extract_geometries_opt_from_array(
            garr.as_ref(),
            &mut Vec::new(),
            &crate::diagnostics::Diagnostics::default(),
        )
        .expect_err("row 1 is not WKT");
        let want = ConvertError::from(decode_error_at_rows(40, 3, read_err)).to_string();
        assert!(
            want.contains("rows 40..43: Invalid geometry at index 1"),
            "{want}"
        );
        let drop_row_1 = [Some(true), Some(false), Some(true)];
        for mask in [None, Some(&drop_row_1[..])] {
            for (collect, want_areas) in [(LineCollect::Off, false), (LineCollect::Collect, true)] {
                let got = match scan_chunk_for_test(
                    &field,
                    &gcol,
                    40,
                    mask,
                    None,
                    Crs::Epsg4326,
                    collect,
                    want_areas,
                    &Pass1Timers::default(),
                    &crate::diagnostics::Diagnostics::default(),
                ) {
                    Ok(_) => panic!("mask {mask:?}: the unreadable row must fail the chunk"),
                    Err(e) => e.to_string(),
                };
                assert_eq!(got, want, "mask {mask:?}");
            }
        }
    }

    /// Codex review C3: the RAM sink is priced as shared only when the engine
    /// shares, which takes two or more buffered levels of a duplicating
    /// cascade without clustering.
    #[test]
    fn a_sink_is_priced_as_shared_only_when_its_levels_share() {
        let levels: Vec<EmitLevel> = (0..3u8)
            .map(|i| EmitLevel {
                orig: i,
                gsd: 1000.0 / f64::from(i + 1),
                zoom: Some(i),
                hint: 1_000,
            })
            .collect();
        let options = ConvertOptions::default();
        let shared = |emitted: &[EmitLevel], finest: usize, options: &ConvertOptions| {
            shared_sink_rows(options, buffered_levels(emitted, finest, options), 5)
        };
        // Three levels, the finest streamed: two buffered levels share.
        assert_eq!(shared(&levels, 2, &options), Some(5));
        // Two levels, the finest streamed: one buffered level does not.
        assert_eq!(shared(&levels[1..], 2, &options), None);
        let clustered = ConvertOptions {
            cluster: true,
            ..ConvertOptions::default()
        };
        assert_eq!(shared(&levels, 2, &clustered), None);
    }

    /// #716: the spill's page cache is reserved before the pass-2 grants only
    /// under a cgroup limit, only when the run spills, and only when the
    /// footer-priced spill fits the allowance; otherwise nothing is reserved
    /// and the reason is recorded.
    #[test]
    fn the_spill_cache_is_reserved_only_when_it_fits_a_cgroup_allowance() {
        use super::super::pipeline::{MemoryLimit, MemoryLimitSource};
        let levels: Vec<EmitLevel> = (0..3u8)
            .map(|i| EmitLevel {
                orig: i,
                gsd: 1000.0 / f64::from(i + 1),
                zoom: Some(i),
                hint: 1_000,
            })
            .collect();
        let bounded = ConvertOptions {
            profile: MemoryProfile::Bounded,
            ..ConvertOptions::default()
        };
        let reserve = |bytes: u64, source, options: &ConvertOptions, row: u64| {
            let mut budget = MemoryBudget::from_limit(Some(MemoryLimit { bytes, source }));
            let r = reserve_spill_cache(
                &mut budget,
                options,
                SpillPlan {
                    emitted: &levels,
                    finest: 2,
                    input_rows: 3_000,
                    row_bytes: Some(row),
                    avg_geom_bytes: None,
                    output_row_bytes: row,
                },
            );
            (r, budget.remaining())
        };
        // Two buffered levels (the finest streams) of 1,000 rows at 100 B:
        // 200,000 Arrow bytes, 80,000 spilled at `bounded`'s LZ4 0.4, which fits
        // 0.6 × 1 MB.
        let (fits, left) = reserve(1_000_000, MemoryLimitSource::CgroupMax, &bounded, 100);
        assert_eq!(
            (fits.estimate_bytes, fits.reserved_bytes, fits.reason),
            (80_000, 80_000, "fits the allowance")
        );
        assert_eq!(left, 552_000);
        // A spill past the allowance reserves nothing: the cache cannot hold
        // it, and reserving it would only starve the grants.
        let (big, left) = reserve(1_000_000, MemoryLimitSource::CgroupMax, &bounded, 1_000);
        assert_eq!(
            (big.reserved_bytes, big.reason),
            (0, "exceeds the allowance")
        );
        assert_eq!(left, 600_000);
        // `auto` spills raw, so its spill is priced at its Arrow bytes.
        let auto = ConvertOptions {
            profile: MemoryProfile::Auto,
            ..ConvertOptions::default()
        };
        let (raw, _) = reserve(1_000_000, MemoryLimitSource::CgroupMax, &auto, 1_000);
        assert_eq!(
            (raw.estimate_bytes, raw.reason),
            (2_000_000, "exceeds the allowance")
        );
        // Page cache is not charged to MemAvailable, and `speed` never spills.
        let (free, _) = reserve(1_000_000, MemoryLimitSource::MemAvailable, &bounded, 100);
        assert_eq!(free.reserved_bytes, 0);
        let speed = ConvertOptions {
            profile: MemoryProfile::Speed,
            ..ConvertOptions::default()
        };
        let (none, _) = reserve(1_000_000, MemoryLimitSource::CgroupMax, &speed, 100);
        assert_eq!((none.reserved_bytes, none.reason), (0, "nothing spills"));
    }

    /// #827 review: the `--cluster-categories` interner grows with the
    /// column's distinct values, so pass 1 charges it to the memory budget
    /// and fails loudly instead of growing until the process is OOM-killed.
    #[test]
    fn category_interner_is_charged_to_the_memory_budget() {
        let values: Vec<String> = (0..1000).map(|i| format!("value-{i:04}")).collect();
        let col = arrow_array::StringArray::from(values);
        let mut cats = RowCategories::new(0);
        cats.values.extend(&col, &mut cats.rows);

        let budget = MemoryBudget::with_available(Some(100_000));
        cats.require_fits(&budget, 0)
            .expect("1000 short values fit 100 kB");
        // The resident feature table counts against the same budget.
        assert!(cats.require_fits(&budget, 50_000).is_err());
        match cats.require_fits(&MemoryBudget::with_available(Some(1000)), 0) {
            Err(ConvertError::BudgetExceeded {
                phase: "pass-1 scan",
                needed,
                available: 1000,
            }) => {
                assert!(needed > 10_000, "counts the strings and row ids: {needed}");
            }
            other => panic!("expected BudgetExceeded, got {other:?}"),
        }

        // Rejected rows keep their row slot but intern nothing.
        let mut kept = RowCategories::new(0);
        let mask: Vec<bool> = (0..1000).map(|i| i == 0).collect();
        kept.values.extend_kept(&col, Some(&mask), &mut kept.rows);
        assert_eq!(kept.rows.len(), 1000);
        assert_eq!(kept.values.into_values(), ["value-0000"]);
    }
}
