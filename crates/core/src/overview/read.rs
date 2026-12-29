//! Ordered input reading (#494): one
//! sequential reader, or several reader workers over disjoint row-group
//! segments merged back into the identical batch sequence.
//!
//! Both passes read through here: pass 1's scan ([`super::stream`]) and the
//! single read of pass 2 ([`super::pass2`]). The module depends only on
//! the input set, the memory budget and [`ConvertError`], so neither caller
//! has to import the other to read.

use std::time::{Duration, Instant};

use arrow_array::RecordBatch;
use crossbeam_channel::Sender;

use super::convert::ConvertError;
use super::level::MemoryProfile;
use super::memory::{Grant, MemoryBudget, MemoryPhase, Price, PriceBasis};
use crate::input_set::{ConvertSource, ReadPlan, ReadSegment, RowGroupSelection};
use crate::tile_trace::Tally;

/// What the caller wants from [`read_in_order`], and what it knows about the
/// rows it is about to read.
#[derive(Clone, Copy, Debug)]
pub(super) struct ReadTuning {
    pub(super) budget: MemoryBudget,
    /// Rows per delivered batch. The merge reproduces this chunking exactly,
    /// however many workers actually read.
    pub(super) batch_size: usize,
    /// Reader threads asked for (already resolved; `1` = sequential).
    pub(super) workers: usize,
    /// Average encoded-geometry bytes per input row (#305), from the footers
    /// (#717), used only to size the read-ahead against the memory budget.
    /// `None` falls back to the per-row model
    /// ([`MemoryBudget::estimate`]).
    pub(super) avg_geom_bytes: Option<u64>,
    /// What the footers say this read decodes ([`footer_price`]): what
    /// prices a read batch and a reader's own row group. `None` falls back to
    /// the per-row model floored at a whole decoded batch.
    pub(super) footer: Option<FooterPrice>,
    /// The run's memory profile, which decides the shape the way
    /// [`MemoryBudget::fit`] does for every phase: `auto` reads with what the
    /// read share affords; `bounded` the same within its caps
    /// ([`READ_WORKERS_BOUNDED_MAX`] workers, [`READ_AHEAD_BOUNDED_MAX_BATCHES`]
    /// deep); `speed` with every requested worker at the full depth.
    pub(super) profile: MemoryProfile,
}

/// Which pass is reading. Both read through [`read_in_order`], but they feed
/// consumers with different CPU demand, so the reader count is resolved per
/// pass (#723, `convert::resolve_pass_read_workers`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ReadPass {
    /// Pass 1's scan: a light per-batch decode and key extraction.
    Scan,
    /// Pass 2's level build: per-batch simplification across every level.
    Build,
    /// Export's read of a level's rows, spread over a file in input order.
    Level,
}

/// Whether [`read_in_order`]'s consumer wants more batches.
#[derive(Clone, Copy)]
pub(super) enum ReadFlow {
    Continue,
    /// The consumer hung up (its own downstream is gone). Not an error: the
    /// real one is reported by whoever owns the downstream.
    Stop,
}

/// Ceiling on a worker's read-ahead under `bounded`: 4 batches (#788,
/// `bounded` caps each phase at or below main's; the allowance can only
/// shrink the caps). The caller asked for memory over speed, so a rich machine does not
/// get to build the full [`READ_AHEAD_MAX_BATCHES`] queue per worker.
///
/// This caps the *generous* end and nothing else: a ceiling on depth never
/// costs a worker, and it only binds when `affordable / workers` was already
/// above it.
///
/// 4 is the floor, as low as a worker may go (#874).
const READ_AHEAD_BOUNDED_MAX_BATCHES: usize = READ_AHEAD_MIN_BATCHES;

/// Most read workers under `bounded`: main's cap, its auto reader count's
/// ceiling (`convert::READ_WORKERS_MAX`), applied to an explicit
/// `--read-workers` too (#788).
const READ_WORKERS_BOUNDED_MAX: usize = 4;

/// Floor on a worker's read-ahead, in batches. Below this a worker cannot hold
/// even a small segment, so it stalls mid-segment and its read does not
/// overlap anything — at which point a worker is worse than no worker.
const READ_AHEAD_MIN_BATCHES: usize = 4;

/// Ceiling on a worker's read-ahead, in batches. A deeper queue only buys
/// tolerance for longer consumer stalls, and the cost is resident Arrow data.
const READ_AHEAD_MAX_BATCHES: usize = 32;

/// A resolved parallel-read shape: how many workers, how deep each one's
/// queue is, and how large a segment may be.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ReadShape {
    workers: usize,
    depth: usize,
    segment_target_rows: usize,
    /// Threads each worker decodes a batch's columns on
    /// ([`MemoryBudget::read_decode_plan`]).
    decode_threads: usize,
    /// Read batches those threads are charged as.
    decode_units: usize,
}

/// What one resident read batch costs (#716).
///
/// From the footers when [`ReadTuning::footer`] is known
/// ([`footer_price`]), and never past [`tylertoo_io::decoded_batch_limit`],
/// the most the reader builds into one batch, or one row where that is larger
/// (#955).
///
/// Without footer bytes, the per-row model floored at a whole decoded batch.
/// The model's fixed non-geometry term is not decoration: the geometry weight
/// covers ONLY the geometry column, and a read batch carries every projected
/// column — pricing a row at `2 × avg_geom` alone under-charged wide schemas
/// by 17-232×, which is how a bounded run at DEFAULTS once modelled 21 MiB of
/// read-ahead and held +370 MiB.
pub(super) fn read_batch_price(tuning: ReadTuning) -> Price {
    let batch_size = tuning.batch_size.max(1) as u64;
    let limit = tylertoo_io::decoded_batch_limit();
    match tuning.footer {
        Some(FooterPrice { row_bytes: row, .. }) => Price::new(
            row.saturating_mul(batch_size)
                .clamp(1, limit.max(row).max(1)),
            PriceBasis::Footer,
        ),
        None => Price::model(
            tuning
                .budget
                .estimate(MemoryPhase::Read, batch_size, tuning.avg_geom_bytes)
                .max(limit)
                .max(1),
        ),
    }
}

/// What one reader holds besides its queue, in read batches (#716): the
/// largest row group it decodes, at the footers' decoded row.
fn reader_batches(tuning: ReadTuning) -> usize {
    let Some(footer) = tuning.footer else {
        return 0;
    };
    let price = read_batch_price(tuning).bytes.max(1);
    usize::try_from(
        footer
            .row_bytes
            .saturating_mul(footer.group_rows)
            .div_ceil(price),
    )
    .unwrap_or(usize::MAX)
}

/// Charge `budget` for the read-ahead `tuning` will hold (#716): every
/// worker's queue at its resolved depth and its reader's row group, plus the
/// `channel` batches queued
/// between the read and its consumer. `tuning.budget` must be the state
/// `budget` was in before this call, so [`read_in_order`] resolves the same
/// shape from it.
pub(super) fn grant_read_ahead(
    budget: &mut MemoryBudget,
    tuning: ReadTuning,
    channel: usize,
) -> Grant {
    let shape = resolve_read_shape(tuning);
    let batches = shape
        .workers
        .saturating_mul(shape.depth.saturating_add(reader_batches(tuning)))
        .saturating_add(shape.decode_units)
        .saturating_add(channel);
    budget.fit(
        tuning.profile,
        MemoryPhase::Read,
        read_batch_price(tuning),
        batches,
        batches,
    )
}

/// Decoded bytes per footer byte (#716). A footer's uncompressed size is
/// AFTER dictionary and RLE encoding, so a dictionary string column decodes
/// past it unless the footer also records its unencoded byte-array size,
/// which pyarrow-written files do not.
const DECODED_PER_FOOTER_BYTE: u64 = 2;

/// Bytes a decoded column adds to each row beyond its footer bytes: its
/// offsets and validity (#716).
const DECODED_BYTES_PER_COLUMN: u64 = 8;

/// What the footers say a read decodes (#716).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct FooterPrice {
    /// Decoded bytes per row over the read's columns.
    pub(super) row_bytes: u64,
    /// Rows in the largest selected row group: what one reader decodes at
    /// once.
    pub(super) group_rows: u64,
}

impl FooterPrice {
    /// Add `n` INT64 columns the output generates rather than reads (the
    /// `--cluster-categories` counts, #827): 8 value bytes per column per
    /// row plus its validity bit. Pass 2 prices its window, encodes and
    /// spill from this one figure, so they all see the generated columns.
    pub(super) fn with_generated_int64_columns(self, n: usize) -> Self {
        let n = n as u64;
        Self {
            row_bytes: self
                .row_bytes
                .saturating_add(n.saturating_mul(8))
                .saturating_add(n.div_ceil(8)),
            ..self
        }
    }
}

/// Decoded bytes per row over `columns` of the selected row groups, from the
/// footers: each column's uncompressed size, or its unencoded byte-array
/// size when larger ([`ConvertSource::selected_column_bytes`]), times
/// [`DECODED_PER_FOOTER_BYTE`], plus [`DECODED_BYTES_PER_COLUMN`] for the offsets and
/// validity a decoded column adds; and the largest selected row group's
/// rows. `None` without rows.
pub(super) fn footer_price(
    source: &ConvertSource,
    row_groups: Option<&RowGroupSelection>,
    columns: impl IntoIterator<Item = usize>,
) -> Result<Option<FooterPrice>, ConvertError> {
    let rows = u64::try_from(source.selected_row_count(row_groups)?).unwrap_or(0);
    if rows == 0 {
        return Ok(None);
    }
    let mut bytes = 0u64;
    let mut count = 0u64;
    for column in columns {
        bytes = bytes.saturating_add(source.selected_column_bytes(row_groups, column)?);
        count += 1;
    }
    let counts = source.part_row_group_row_counts()?;
    let group_rows = counts
        .iter()
        .enumerate()
        .flat_map(|(part, groups)| {
            let picked: Vec<usize> = row_groups
                .and_then(|s| s.parts().get(part))
                .map_or_else(|| (0..groups.len()).collect(), Clone::clone);
            picked.into_iter().filter_map(|g| groups.get(g).copied())
        })
        .max()
        .unwrap_or(0)
        .max(0) as u64;
    Ok(Some(FooterPrice {
        row_bytes: bytes
            .div_ceil(rows)
            .saturating_mul(DECODED_PER_FOOTER_BYTE)
            .saturating_add(count.saturating_mul(DECODED_BYTES_PER_COLUMN))
            .max(1),
        group_rows,
    }))
}

/// Size the parallel read against the memory budget.
///
/// The load-bearing relationship is `segment_target_rows <= (depth - 1) *
/// batch_size`: **a segment must fit in its worker's queue**. Workers own
/// disjoint segments but the merge consumes them strictly in order, so a
/// worker whose queue fills before its segment ends simply parks until the
/// merge reaches it — every worker takes its turn and the read is sequential
/// again, with extra threads. Sized this way a worker finishes its segment
/// into the queue and starts the next one, which is what makes the reads
/// actually concurrent.
///
/// Everything else falls out of that: the budget fixes how many batches may
/// be resident at once, workers are dropped (never below 1) until each one
/// can hold [`READ_AHEAD_MIN_BATCHES`], and the depth is what is left over.
fn resolve_read_shape(tuning: ReadTuning) -> ReadShape {
    let batch_size = tuning.batch_size.max(1);
    // What the profile affords in batches of `read_batch_price`
    // (`MemoryBudget::affordable`): everything under `speed`, so every
    // requested worker at the full depth; otherwise the read share of the
    // allowance (`memory::READ_SHARE`), which bounds `workers × (depth +
    // reader) × price`. `bounded` also keeps main's worker and depth caps.
    let affordable =
        tuning
            .budget
            .affordable(tuning.profile, MemoryPhase::Read, read_batch_price(tuning));
    let reader = reader_batches(tuning);
    let (max_workers, max_depth) = match tuning.profile {
        MemoryProfile::Bounded => (READ_WORKERS_BOUNDED_MAX, READ_AHEAD_BOUNDED_MAX_BATCHES),
        MemoryProfile::Auto | MemoryProfile::Speed => (usize::MAX, READ_AHEAD_MAX_BATCHES),
    };

    // Closed form of "drop workers until each one can hold the floor":
    // `affordable / w >= READ_AHEAD_MIN_BATCHES` ⟺ `w <= affordable /
    // READ_AHEAD_MIN_BATCHES` (integer division, both sides). Written as a
    // decrementing loop this was O(workers) — unbounded, since an explicit
    // `--read-workers` is the caller's number, and `--read-workers
    // 18446744073709551615` hung the process before it read a byte.
    // Each worker also holds its reader's own row group (`reader`, in
    // batches), so the floor it must afford is that plus the minimum queue.
    let workers = tuning
        .workers
        .clamp(1, max_workers)
        .min((affordable / (READ_AHEAD_MIN_BATCHES + reader)).max(1));
    let depth = (affordable / workers)
        .saturating_sub(reader)
        .clamp(READ_AHEAD_MIN_BATCHES, max_depth);
    let decode = tuning.budget.read_decode_plan(
        tuning.profile,
        workers,
        super::convert::run_cores().unwrap_or(1),
        read_batch_price(tuning),
        workers.saturating_mul(depth.saturating_add(reader)),
    );
    ReadShape {
        workers,
        depth,
        segment_target_rows: depth.saturating_sub(1).max(1).saturating_mul(batch_size),
        decode_threads: decode.threads,
        decode_units: decode.units,
    }
}

/// How many readers a read with `tuning` runs.
pub(super) fn resolved_readers(tuning: ReadTuning) -> usize {
    resolve_read_shape(tuning).workers
}

impl ReadShape {
    /// This shape with its depth held to `max_depth` (never below
    /// [`READ_AHEAD_MIN_BATCHES`]) and its segments to what that queue holds,
    /// as [`resolve_read_shape`] sizes them. Its readers decode on one
    /// thread each: a consumer slower than its readers gains nothing from
    /// column-split decode (#876).
    fn capped(self, max_depth: Option<usize>, batch_size: usize) -> Self {
        let Some(max) = max_depth else {
            return self;
        };
        let depth = self.depth.min(max.max(READ_AHEAD_MIN_BATCHES));
        Self {
            depth,
            segment_target_rows: depth.saturating_sub(1).max(1).saturating_mul(batch_size),
            decode_threads: 1,
            decode_units: 0,
            ..self
        }
    }
}

/// One worker's report on one segment.
enum SegMsg {
    /// A batch as the worker's own reader produced it, with the time that
    /// read cost (core-seconds for the [profile] split).
    Batch(RecordBatch, Duration),
    /// The segment is complete; the merge moves on to the next one.
    End,
    Err(ConvertError),
}

/// The parallel-read gate (#544): more than one worker, and a read that
/// needs no network ([`ConvertSource::reads_locally`]: a local input, or a
/// remote one whose every chunk the read touches is staged).
fn reads_in_parallel(
    source: &ConvertSource,
    row_groups: Option<&RowGroupSelection>,
    projection: Option<&[usize]>,
    shape: ReadShape,
) -> bool {
    shape.workers > 1 && source.reads_locally(row_groups, projection)
}

#[cfg(test)]
thread_local! {
    /// Reader threads the calling thread's last [`read_in_order`] used: 1
    /// for a sequential read (test counter, #544).
    static LAST_READ_WORKERS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
thread_local! {
    /// Decode threads per reader the calling thread's last parallel
    /// [`read_in_order`] used (test counter, #876).
    static LAST_READ_DECODE_THREADS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// [`LAST_READ_WORKERS`] on this thread (test seam for other modules).
#[cfg(test)]
pub(super) fn last_read_workers() -> usize {
    LAST_READ_WORKERS.with(std::cell::Cell::get)
}

/// Deliver every selected input row to `on_batch`, in exact read order, in
/// batches of at most `tuning.batch_size` rows, preserving the I/O owner's
/// memory and offset bounds with either sequential or concurrent readers.
///
/// **Why this exists (#494).** Pass 2 read the input from a single thread
/// iterating one `ParquetRecordBatchReader`: 110.6 of the 403 wall seconds of
/// a bounded Brazil-55M pass 2, and the largest single stage in the profile.
/// Parquet row groups are independently readable, so the work parallelizes —
/// the hard part is putting it back together.
///
/// **Why the merge re-chunks.** The sequential reader chains all of a part's
/// selected row groups into one continuous decode, so its batches are exactly
/// `batch_size` rows regardless of where the row-group boundaries fall.
/// Workers reading disjoint runs necessarily produce a short batch at each
/// run's end, and those boundaries are NOT free: the overview writer slices
/// its row groups out of the batches it is handed, one `write` call per slice,
/// and parquet checks its data-page limits per call — so a differently-chunked
/// stream of the same rows can produce different page boundaries and therefore
/// different bytes. The merge therefore re-assembles the exact chunking a
/// single reader would have produced. Batches that already line up are passed
/// through untouched; only the batch straddling a worker seam is copied.
///
/// **Gating** ([`reads_in_parallel`], #544). A remote input reads
/// sequentially unless every chunk this read touches is already in its
/// parts' disk spill (pass-0 staging):
/// `SourceStream` releases a part's in-memory read cache when it finishes
/// that part, so concurrent readers fetching over one remote source would
/// evict each other's chunks. A fully staged read fetches nothing, so it
/// reads in parallel like a local one
/// ([`ConvertSource::reads_locally`]).
///
/// `projection` is a [`ReadPlan::projection`]: root columns of the schema the
/// source exposes, `None` for all of them. Every worker reads the same one.
/// Pass 2 reads every column; pass 1 reads the geometry plus the columns its
/// flags name (#717).
pub(super) fn read_in_order<F>(
    source: &ConvertSource,
    row_groups: Option<&RowGroupSelection>,
    projection: Option<&[usize]>,
    tuning: ReadTuning,
    on_batch: F,
) -> Result<(), ConvertError>
where
    F: FnMut(RecordBatch, usize, Duration) -> Result<ReadFlow, ConvertError>,
{
    read_in_order_capped(source, row_groups, projection, (tuning, None), on_batch)
}

/// [`read_in_order`] with each worker's read-ahead held to at most
/// `max_depth` batches (never below [`READ_AHEAD_MIN_BATCHES`]), and its
/// segments sized to fit that queue. For a consumer slower than its
/// readers that needs only a few batches ahead (the PMTiles export's band
/// reads, #817): the budget's depth would let the readers decode most of a
/// band ahead of it. `None` is [`read_in_order`].
pub(super) fn read_in_order_capped<F>(
    source: &ConvertSource,
    row_groups: Option<&RowGroupSelection>,
    projection: Option<&[usize]>,
    (tuning, max_depth): (ReadTuning, Option<usize>),
    mut on_batch: F,
) -> Result<(), ConvertError>
where
    F: FnMut(RecordBatch, usize, Duration) -> Result<ReadFlow, ConvertError>,
{
    if let Some(window) = source.rolling_stage_window() {
        if !source.reads_locally(row_groups, projection) {
            return read_rolling(
                source,
                (row_groups, projection),
                tuning,
                max_depth,
                window,
                &mut on_batch,
            );
        }
    }
    read_in_order_direct(source, row_groups, projection, tuning, max_depth, on_batch)
}

/// [`read_in_order_capped`] for a remote input under rolling staging
/// ([`ConvertSource::set_rolling_stage_window`]): the read is cut into
/// windows of consecutive parts of about `window` staged bytes each. Window
/// `k + 1` is staged on a background thread while window `k` is read from
/// the disk spill (in parallel, since it is fully staged), and window `k`'s
/// parts release their spill as soon as it has been read. The spill
/// therefore holds about two windows, not the whole read.
///
/// Delivers exactly what [`read_in_order_direct`] over the whole read
/// delivers: windows end on part boundaries, where the sequential reader's
/// batches end anyway, every window reads at the batch size planned for the
/// whole read, and offsets continue across windows.
fn read_rolling<F>(
    source: &ConvertSource,
    (row_groups, projection): (Option<&RowGroupSelection>, Option<&[usize]>),
    tuning: ReadTuning,
    max_depth: Option<usize>,
    window: u64,
    on_batch: &mut F,
) -> Result<(), ConvertError>
where
    F: FnMut(RecordBatch, usize, Duration) -> Result<ReadFlow, ConvertError>,
{
    // Planned once for the whole read: a window's own plan could only be
    // larger (fewer parts to cap it), so every window reads at this size.
    let batch_size = source.read_batch_rows(
        row_groups,
        projection,
        tuning.batch_size.max(1),
        tylertoo_io::byte_array_limit(),
    )?;
    let tuning = ReadTuning {
        batch_size,
        ..tuning
    };
    let full: Vec<Vec<usize>> = match row_groups {
        Some(sel) => sel.parts().to_vec(),
        None => source
            .part_row_group_row_counts()?
            .iter()
            .map(|groups| (0..groups.len()).collect())
            .collect(),
    };
    let all = RowGroupSelection::from_parts(full.clone());
    let part_bytes = source
        .staging_plan_for(Some(&all), projection)?
        .part_bytes();
    let windows = rolling_windows(&part_bytes, window);
    let select = |parts: &std::ops::Range<usize>| {
        RowGroupSelection::from_parts(
            full.iter()
                .enumerate()
                .map(|(i, groups)| {
                    if parts.contains(&i) {
                        groups.clone()
                    } else {
                        Vec::new()
                    }
                })
                .collect(),
        )
    };
    log::info!(
        "[convert] rolling staging: {} B over {} window(s) of up to ~{window} B",
        part_bytes.iter().sum::<u64>(),
        windows.len()
    );
    // What the caller charged its budget for before it sized this read
    // (`stream::reserve_rolling_stage`).
    let admission = tuning.budget.staging_bytes();
    debug_assert!(admission > 0, "rolling staging was not charged");
    // Only the parts this read windows over are released, never another
    // part's spill.
    std::thread::scope(|scope| {
        let stage = |parts: std::ops::Range<usize>| {
            let selection = select(&parts);
            scope.spawn(move || {
                // A part outside the window has nothing selected, so it plans
                // to nothing without its footer being looked at.
                let plan = source.staging_plan_for(Some(&selection), projection)?;
                source.stage_within(&plan, admission)
            })
        };
        let mut next = windows.first().map(|w| stage(w.clone()));
        let mut base = 0usize;
        // Released at the end of every window, and on the way out for a
        // window an early stop or an error left staged or half-read.
        let release_from = |k: usize| {
            for parts in windows.iter().skip(k).take(2) {
                source.release_spills(parts.clone());
            }
        };
        for (k, parts) in windows.iter().enumerate() {
            let staged = next
                .take()
                .expect("each window is staged before it is read")
                .join()
                .unwrap_or_else(|panic| std::panic::resume_unwind(panic));
            match staged {
                Ok(r) if r.failed_requests > 0 => log::warn!(
                    "[convert] rolling staging left {} B of window {k} unstaged ({}); \
                     the read fetches those chunks over the network",
                    r.unstaged_bytes,
                    r.first_error.as_deref().unwrap_or("unknown error")
                ),
                Ok(_) => {}
                Err(e) => log::warn!(
                    "[convert] rolling staging of window {k} failed ({e}); the read \
                     fetches it over the network"
                ),
            }
            next = windows.get(k + 1).map(|w| stage(w.clone()));
            #[cfg(test)]
            {
                let held: u64 = source
                    .parts()
                    .iter()
                    .map(crate::input::InputSource::spill_bytes)
                    .sum();
                ROLLING_PEAK_SPILL.fetch_max(held, std::sync::atomic::Ordering::Relaxed);
                ROLLING_WINDOWS_READ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
            let selection = select(parts);
            let rows =
                usize::try_from(source.selected_row_count(Some(&selection))?).unwrap_or(usize::MAX);
            let mut stopped = false;
            let read = read_in_order_direct(
                source,
                Some(&selection),
                projection,
                tuning,
                max_depth,
                |batch, offset, read_dur| {
                    let flow = on_batch(batch, base + offset, read_dur)?;
                    stopped |= matches!(flow, ReadFlow::Stop);
                    Ok(flow)
                },
            );
            if read.is_err() || stopped {
                // Let the next window's staging land before freeing it.
                if let Some(handle) = next.take() {
                    let _ = handle.join();
                }
                release_from(k);
                return read;
            }
            source.release_spills(parts.clone());
            base += rows;
        }
        Ok(())
    })
}

/// Held by each test that resets [`ROLLING_PEAK_SPILL`] and
/// [`ROLLING_WINDOWS_READ`], which `cargo test` runs in one process.
#[cfg(all(test, feature = "remote"))]
pub(super) static ROLLING_TEST: std::sync::Mutex<()> = std::sync::Mutex::new(());

// Test counters for `read_rolling`: the most spill bytes held across every
// part when a window starts being read (the window just staged plus whatever
// the next one has landed so far), and the windows read. Process-wide,
// because the passes read on their own reader threads; a test that resets
// them holds [`ROLLING_TEST`].
#[cfg(test)]
#[expect(
    clippy::disallowed_types,
    reason = "test-only counter read by one test"
)]
pub(super) static ROLLING_PEAK_SPILL: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);
#[cfg(test)]
#[expect(
    clippy::disallowed_types,
    reason = "test-only counter read by one test"
)]
pub(super) static ROLLING_WINDOWS_READ: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

/// Cut parts into consecutive windows of at most `window` staged bytes,
/// never fewer than one part each (a part larger than the window is a window
/// of its own). Parts are the unit because a part's sequential batches end
/// at its last row: a window boundary there changes no batch.
///
/// A `window` under a [`MAX_ROLLING_WINDOWS`]th of the read is raised to it:
/// each window looks at every part's (mostly empty) selection, which must not
/// grow with the square of the part count.
fn rolling_windows(part_bytes: &[u64], window: u64) -> Vec<std::ops::Range<usize>> {
    let window = rolling_window(part_bytes, window);
    let mut windows = Vec::new();
    let mut start = 0;
    let mut bytes = 0u64;
    for (i, &b) in part_bytes.iter().enumerate() {
        if i > start && bytes.saturating_add(b) > window {
            windows.push(start..i);
            start = i;
            bytes = 0;
        }
        bytes = bytes.saturating_add(b);
    }
    if start < part_bytes.len() {
        windows.push(start..part_bytes.len());
    }
    windows
}

/// About the most windows a rolling read is cut into (at most twice this,
/// since two neighbouring windows together exceed the window size). The
/// default window reaches it at 8 TiB.
const MAX_ROLLING_WINDOWS: u64 = 4096;

/// The window size a read of `part_bytes` uses when asked for `window`.
fn rolling_window(part_bytes: &[u64], window: u64) -> u64 {
    let all = part_bytes.iter().fold(0u64, |a, &b| a.saturating_add(b));
    window.max(all.div_ceil(MAX_ROLLING_WINDOWS))
}

/// The most a rolling read of parts of `part_bytes` holds on the spill: the
/// window being read and the one being fetched, each at most `window` bytes
/// or one larger part. The two largest parts, since a read of fewer columns
/// packs its windows differently.
pub(super) fn rolling_peak_bytes(part_bytes: &[u64], window: u64) -> u64 {
    let mut top = [rolling_window(part_bytes, window); 2];
    for &b in part_bytes {
        if b > top[0] {
            top = [b, top[0]];
        } else {
            top[1] = top[1].max(b);
        }
    }
    let all = part_bytes.iter().fold(0u64, |a, &b| a.saturating_add(b));
    all.min(top[0].saturating_add(top[1]))
}

/// Deliver `plan`'s batches from one reader, for a pass that runs before the
/// conversion (the `--max-zoom auto` sample, the `--layer-column` split). A
/// remote input is staged first, or window by window under rolling staging;
/// `what` names the read in the log, and `budget` already carries that
/// staging's charge (`stream::reserve_rolling_stage`).
pub(super) fn read_staged<F>(
    source: &ConvertSource,
    plan: &ReadPlan<'_>,
    (budget, profile): (MemoryBudget, MemoryProfile),
    what: &str,
    mut on_batch: F,
) -> Result<(), ConvertError>
where
    F: FnMut(RecordBatch) -> Result<ReadFlow, ConvertError>,
{
    super::stream::stage_for_read(source, plan, profile, what);
    let tuning = ReadTuning {
        budget,
        batch_size: plan.batch_size,
        workers: 1,
        avg_geom_bytes: None,
        footer: None,
        profile,
    };
    read_in_order(
        source,
        plan.row_groups,
        plan.projection,
        tuning,
        |batch, _, _| on_batch(batch),
    )
}

/// [`read_in_order_capped`] without rolling staging: the read as one
/// sequential or parallel pass.
fn read_in_order_direct<F>(
    source: &ConvertSource,
    row_groups: Option<&RowGroupSelection>,
    projection: Option<&[usize]>,
    tuning: ReadTuning,
    max_depth: Option<usize>,
    mut on_batch: F,
) -> Result<(), ConvertError>
where
    F: FnMut(RecordBatch, usize, Duration) -> Result<ReadFlow, ConvertError>,
{
    // The reader's own plan (#858): the parallel merge regroups to the yield
    // the sequential reader delivers, never past a narrow key (#857).
    let batch_size = source.read_batch_rows(
        row_groups,
        projection,
        tuning.batch_size.max(1),
        tylertoo_io::byte_array_limit(),
    )?;
    let tuning = ReadTuning {
        batch_size,
        ..tuning
    };
    let shape = resolve_read_shape(tuning).capped(max_depth, batch_size);
    let parallel = reads_in_parallel(source, row_groups, projection, shape);
    if shape.workers > 1 && !parallel {
        log::info!(
            "[convert] reading sequentially: remote input not fully staged \
             (parallel readers would evict each other's fetched chunks)"
        );
    }
    #[cfg(test)]
    LAST_READ_WORKERS.with(|w| w.set(1));
    if !parallel {
        return read_sequentially(source, row_groups, projection, batch_size, &mut on_batch);
    }
    let segments = plan_segments(source, row_groups, shape)?;
    if segments.len() < 2 {
        return read_sequentially(source, row_groups, projection, batch_size, &mut on_batch);
    }
    let workers = shape.workers.min(segments.len());
    #[cfg(test)]
    LAST_READ_WORKERS.with(|w| w.set(workers));
    #[cfg(test)]
    LAST_READ_DECODE_THREADS.with(|w| w.set(shape.decode_threads));
    log::info!(
        "[convert] read: {workers} reader thread(s) over {} segment(s) \
         (~{} row(s) each, {} read-ahead batch(es) per reader)",
        segments.len(),
        segments.iter().map(|s| s.rows).sum::<usize>() / segments.len(),
        shape.depth,
    );
    // A row group larger than a worker's whole queue cannot be buffered ahead,
    // so that worker parks mid-segment until the merge reaches it and the
    // reads serialize again. Worth saying out loud: it is a property of the
    // INPUT's row-group sizing, and `gpio` can fix it at the source.
    let queue_rows = shape.depth.saturating_mul(batch_size);
    if let Some(biggest) = segments.iter().map(|s| s.rows).max() {
        if biggest > queue_rows {
            log::debug!(
                "[convert] read: largest segment is {biggest} row(s) but a \
                 reader can buffer only {queue_rows} — reads will only partly \
                 overlap (the input's row groups are large relative to the \
                 read-ahead budget)"
            );
        }
    }
    read_in_parallel(
        source,
        &segments,
        projection,
        batch_size,
        workers,
        shape,
        &mut on_batch,
    )
}

/// Segments each reader worker should get, at least, when the row groups
/// allow it (#717).
///
/// [`ReadShape::segment_target_rows`] is a ceiling set by what a worker can
/// buffer. On a machine with memory to spare it is large, and the merge would
/// drain a long first segment at one reader's speed while the others sat on
/// full queues. Smaller segments keep every worker reading for the whole pass.
/// Each one costs a reader open (the footer is reused) and, at its seam, one
/// spliced batch.
const SEGMENTS_PER_WORKER: usize = 4;

/// The segments [`read_in_order`] hands its workers: at most the shape's
/// ceiling each, and small enough that every worker gets
/// [`SEGMENTS_PER_WORKER`] of them when the row groups allow. Row groups are
/// never split, so a run of large ones still gives fewer segments.
fn plan_segments(
    source: &ConvertSource,
    row_groups: Option<&RowGroupSelection>,
    shape: ReadShape,
) -> Result<Vec<ReadSegment>, ConvertError> {
    let rows = usize::try_from(source.selected_row_count(row_groups)?).unwrap_or(0);
    let even = rows
        .div_ceil(shape.workers.saturating_mul(SEGMENTS_PER_WORKER).max(1))
        .max(1);
    let segments = source.read_segments(row_groups, shape.segment_target_rows.min(even))?;
    if let Some(selection) = row_groups {
        debug_assert!(
            segments
                .iter()
                .flat_map(|s| s.row_groups.iter().map(|&g| (s.part, g)))
                .eq(selection
                    .parts()
                    .iter()
                    .enumerate()
                    .flat_map(|(part, groups)| groups.iter().map(move |&g| (part, g)))),
            "read_segments must keep the selection's order"
        );
    }
    Ok(segments)
}

/// How many segments [`read_in_order`] would read concurrently for this
/// source, selection and tuning; `0` when it would read sequentially.
///
/// Test seam: an equivalence test between worker counts compares the
/// sequential reader with itself unless the fixture actually splits, and this
/// is the same gating `read_in_order` applies.
#[cfg(test)]
pub(super) fn parallel_read_segments(
    source: &ConvertSource,
    row_groups: Option<&RowGroupSelection>,
    tuning: ReadTuning,
) -> usize {
    let shape = resolve_read_shape(tuning);
    if !reads_in_parallel(source, row_groups, None, shape) {
        return 0;
    }
    match plan_segments(source, row_groups, shape) {
        Ok(segments) if segments.len() >= 2 => segments.len(),
        _ => 0,
    }
}

/// The sequential path, and the reference: one reader, one thread, batches
/// straight through.
fn read_sequentially<F>(
    source: &ConvertSource,
    row_groups: Option<&RowGroupSelection>,
    projection: Option<&[usize]>,
    batch_size: usize,
    on_batch: &mut F,
) -> Result<(), ConvertError>
where
    F: FnMut(RecordBatch, usize, Duration) -> Result<ReadFlow, ConvertError>,
{
    let mut reader = source.open_stream(&ReadPlan {
        batch_size,
        projection,
        row_groups,
    })?;
    let mut row_offset = 0usize;
    loop {
        let t_read = Instant::now();
        match reader.next() {
            None => return Ok(()),
            Some(Err(e)) => return Err(e.into()),
            Some(Ok(batch)) => {
                // An empty batch carries no rows and no offset advance, so
                // delivering one is a no-op the parallel merge does not make
                // either ([`Regrouper::push`] drops it). Skipping keeps the
                // two paths' delivered batch sequences identical even if a
                // reader ever hands one back.
                if batch.num_rows() == 0 {
                    continue;
                }
                let read_dur = t_read.elapsed();
                let offset = row_offset;
                row_offset += batch.num_rows();
                if matches!(on_batch(batch, offset, read_dur)?, ReadFlow::Stop) {
                    return Ok(());
                }
            }
        }
    }
}

/// `workers` readers over disjoint segments, merged back into read order on
/// this thread.
///
/// Segment `i` is read by worker `i % workers`, so while the merge drains
/// worker 0's segment the other workers are filling their queues with the
/// segments that come next. Each worker has its own channel: a single shared
/// queue would let a worker several segments ahead consume the whole budget
/// and starve the worker the merge is actually waiting for.
///
/// **The assignment is static round-robin — there is no work stealing.** A
/// worker that draws an unusually expensive segment (a badly compressed row
/// group, a vertex-heavy run) stalls the merge behind it even while the other
/// workers sit on full queues with nothing to do. Read-ahead absorbs most of
/// it: the merge keeps draining the queues of the segments that follow, which
/// is `depth` batches per worker of slack. Segments are also size-capped, not
/// count-capped ([`ConvertSource::read_segments`]), so the variance is in
/// decode cost rather than row count. Worth revisiting only if a profile shows
/// the merge waiting — the fix (a shared work queue plus a reorder buffer)
/// costs exactly the in-order simplicity this merge is built on.
fn read_in_parallel<F>(
    source: &ConvertSource,
    segments: &[ReadSegment],
    projection: Option<&[usize]>,
    batch_size: usize,
    workers: usize,
    shape: ReadShape,
    on_batch: &mut F,
) -> Result<(), ConvertError>
where
    F: FnMut(RecordBatch, usize, Duration) -> Result<ReadFlow, ConvertError>,
{
    let (depth, decode_threads) = (shape.depth, shape.decode_threads);
    // #876: traced, each worker's time reading and blocked in `send`, and
    // this thread's blocked on a worker and in `on_batch` (`read` event).
    let t_read = crate::tile_trace::mark();
    let busy: Vec<Tally<2>> = (0..workers).map(|_| Tally::new()).collect();
    // This thread's: blocked on a worker, and in `on_batch`.
    let merge = Tally::<2>::new();
    let mut on_batch = |batch: RecordBatch, offset: usize, read: Duration| {
        let t = crate::tile_trace::mark();
        let r = on_batch(batch, offset, read);
        merge.add(1, crate::tile_trace::since(t));
        r
    };
    let on_batch = &mut on_batch;
    let merged = std::thread::scope(|scope| -> Result<(), ConvertError> {
        // Receivers live in THIS frame, so returning by any path — including
        // an unwind — drops them before the scope joins, releasing any worker
        // parked in `send` (the `super::pipe` liveness contract, #362).
        let mut rxs = Vec::with_capacity(workers);
        for (w, busy) in busy.iter().enumerate() {
            let (tx, rx) = crossbeam_channel::bounded::<SegMsg>(depth);
            rxs.push(rx);
            // Named so a stack dump, `perf`, or an OS thread listing tells a
            // reader worker apart from the rayon pool and the spill writers.
            std::thread::Builder::new()
                .name(format!("tylertoo-read-{w}"))
                .spawn_scoped(scope, move || {
                    read_segments_for_worker(
                        source,
                        segments,
                        projection,
                        (batch_size, decode_threads),
                        (workers, w, busy),
                        &tx,
                    )
                })?;
        }

        let mut regroup = Regrouper::default();
        let mut row_offset = 0usize;
        let mut pending_read = Duration::ZERO;
        let mut current_part: Option<usize> = None;

        for (seq, segment) in segments.iter().enumerate() {
            // The merge's correctness rests entirely on `read_segments`
            // emitting parts in order and, within a part, its row groups in
            // the selection's order (`plan_segments` checks that) — a
            // cross-module contract that is otherwise only stated in prose.
            // Enforce it so a change on either side fails a debug build
            // instead of silently reordering rows.
            if let Some(prev) = current_part {
                debug_assert!(
                    segment.part >= prev,
                    "read_segments must emit parts in order: part {} after part {prev}",
                    segment.part
                );
            }
            // A part boundary is a batch boundary: the sequential reader opens
            // a fresh reader per part, so a part's last batch is short.
            if current_part != Some(segment.part) {
                while let Some(tail) = regroup.take_all()? {
                    if matches!(
                        deliver(tail, &mut row_offset, &mut pending_read, on_batch)?,
                        ReadFlow::Stop
                    ) {
                        return Ok(());
                    }
                }
                current_part = Some(segment.part);
            }
            loop {
                let t_wait = crate::tile_trace::mark();
                let got = rxs[seq % workers].recv();
                merge.add(0, crate::tile_trace::since(t_wait));
                match got {
                    // A disconnected channel means the worker returned without
                    // sending `End`, which it does only by panicking: the
                    // typed error below is returned, unwinds out of the scope,
                    // and `thread::scope`'s join then re-raises the worker's
                    // panic, superseding it. That precedence is intended — the
                    // panic is the cause and this is the symptom — so the
                    // message only has to be right for the impossible case
                    // where the worker somehow returned cleanly.
                    Err(_) => {
                        return Err(internal(
                            "a pass-2 reader worker ended without closing its segment",
                        ))
                    }
                    Ok(SegMsg::Err(e)) => return Err(e),
                    Ok(SegMsg::End) => break,
                    Ok(SegMsg::Batch(batch, read_dur)) => {
                        pending_read += read_dur;
                        // Few of these are full, so joining them would copy
                        // them all on this one thread.
                        if source.view_rows().is_some() {
                            match deliver(batch, &mut row_offset, &mut pending_read, on_batch)? {
                                ReadFlow::Stop => return Ok(()),
                                ReadFlow::Continue => continue,
                            }
                        }
                        regroup.push(batch);
                        while regroup.rows >= batch_size
                            || regroup.bounded_rows(batch_size) < regroup.rows
                        {
                            let out = regroup.take(batch_size.min(regroup.rows))?;
                            if matches!(
                                deliver(out, &mut row_offset, &mut pending_read, on_batch)?,
                                ReadFlow::Stop
                            ) {
                                return Ok(());
                            }
                        }
                    }
                }
            }
        }
        while let Some(tail) = regroup.take_all()? {
            if matches!(
                deliver(tail, &mut row_offset, &mut pending_read, on_batch)?,
                ReadFlow::Stop
            ) {
                break;
            }
        }
        Ok(())
    });
    crate::tile_trace::span("read", t_read, || {
        let ns = |i: usize| busy.iter().map(|b| b.get(i)).collect::<Vec<_>>();
        serde_json::json!({
            "workers": workers,
            "segments": segments.len(),
            "read_ns": ns(0),
            "send_ns": ns(1),
            "merge_wait_ns": merge.get(0),
            "deliver_ns": merge.get(1),
        })
    });
    merged
}

/// Worker `w`: read segments `w, w + workers, …` in order, streaming each
/// one's batches over `tx` and closing it with [`SegMsg::End`].
///
/// A send failure means the merge hung up (it errored, or the consumer
/// stopped), so the worker returns quietly — the real error belongs to
/// whoever hung up, exactly as in [`super::pipe`].
fn read_segments_for_worker(
    source: &ConvertSource,
    segments: &[ReadSegment],
    projection: Option<&[usize]>,
    (batch_size, decode_threads): (usize, usize),
    (workers, w, busy): (usize, usize, &Tally<2>),
    tx: &Sender<SegMsg>,
) {
    let mut seq = w;
    while seq < segments.len() {
        let t_open = crate::tile_trace::mark();
        let opened = source.open_segment(&segments[seq], projection, batch_size, decode_threads);
        busy.add(0, crate::tile_trace::since(t_open));
        let mut stream = match opened {
            Ok(s) => s,
            Err(e) => {
                let _ = tx.send(SegMsg::Err(e.into()));
                return;
            }
        };
        loop {
            let t_read = Instant::now();
            match stream.next() {
                None => break,
                Some(Err(e)) => {
                    let _ = tx.send(SegMsg::Err(e.into()));
                    return;
                }
                Some(Ok(batch)) => {
                    let read = t_read.elapsed();
                    if crate::tile_trace::on() {
                        busy.add(0, u64::try_from(read.as_nanos()).unwrap_or(u64::MAX));
                    }
                    let t_send = crate::tile_trace::mark();
                    if tx.send(SegMsg::Batch(batch, read)).is_err() {
                        return;
                    }
                    busy.add(1, crate::tile_trace::since(t_send));
                }
            }
        }
        if tx.send(SegMsg::End).is_err() {
            return;
        }
        seq += workers;
    }
}

/// Hand one re-assembled batch to the consumer, advancing the global row
/// offset and attributing the read time accumulated since the previous one.
/// The per-batch attribution is arbitrary; the SUM is what the [profile]
/// stage split reports, and it is exact.
fn deliver<F>(
    batch: RecordBatch,
    row_offset: &mut usize,
    pending_read: &mut Duration,
    on_batch: &mut F,
) -> Result<ReadFlow, ConvertError>
where
    F: FnMut(RecordBatch, usize, Duration) -> Result<ReadFlow, ConvertError>,
{
    let offset = *row_offset;
    *row_offset += batch.num_rows();
    on_batch(batch, offset, std::mem::take(pending_read))
}

/// The in-order merge's re-chunker: a FIFO of batch slices that hands back
/// runs up to a requested row count within the I/O owner's bounds.
///
/// Batches that already line up cost nothing — [`Regrouper::take`] returns the
/// queued batch itself when it holds exactly the requested rows — so in the
/// common case (row groups an exact multiple of the batch size, or a seam that
/// happens to land on one) nothing is copied at all. Only a run spanning a
/// worker seam is concatenated.
struct Regrouper {
    queue: std::collections::VecDeque<RecordBatch>,
    rows: usize,
    limit: u64,
}

impl Default for Regrouper {
    fn default() -> Self {
        Self {
            queue: Default::default(),
            rows: 0,
            limit: tylertoo_io::byte_array_limit(),
        }
    }
}

impl Regrouper {
    /// The I/O owner's cut of the queued rows (#858): the same rule the
    /// sequential reader cuts by, so the merge delivers its batches.
    fn bounded_rows(&self, max: usize) -> usize {
        // Queued batches are in the reader's output schema.
        self.queue.front().map_or(1, |front| {
            tylertoo_io::concat_prefix_rows(&self.queue, &front.schema(), max, self.limit)
        })
    }
    fn push(&mut self, batch: RecordBatch) {
        if batch.num_rows() > 0 {
            self.rows += batch.num_rows();
            self.queue.push_back(batch);
        }
    }

    /// Remove at most `n` rows, without joining past the reader's bound.
    /// `n` must be positive and `<= self.rows`.
    fn take(&mut self, n: usize) -> Result<RecordBatch, ConvertError> {
        debug_assert!(n > 0 && n <= self.rows);
        let n = self.bounded_rows(n);
        let front = self
            .queue
            .front()
            .ok_or_else(|| internal("regrouper asked for rows it does not hold"))?;
        if front.num_rows() == n {
            self.rows -= n;
            return self
                .queue
                .pop_front()
                .ok_or_else(|| internal("regrouper queue vanished"));
        }
        let schema = front.schema();
        let mut parts: Vec<RecordBatch> = Vec::new();
        let mut need = n;
        while need > 0 {
            let batch = self
                .queue
                .pop_front()
                .ok_or_else(|| internal("regrouper ran out of rows mid-take"))?;
            if batch.num_rows() <= need {
                need -= batch.num_rows();
                parts.push(batch);
            } else {
                parts.push(batch.slice(0, need));
                let rest = batch.slice(need, batch.num_rows() - need);
                self.queue.push_front(rest);
                need = 0;
            }
        }
        self.rows -= n;
        Ok(tylertoo_io::concat_delivered(&schema, &parts)?)
    }

    /// Remove a bounded prefix of the remainder, or `None` when empty.
    fn take_all(&mut self) -> Result<Option<RecordBatch>, ConvertError> {
        if self.rows == 0 {
            return Ok(None);
        }
        self.take(self.rows).map(Some)
    }
}

/// An invariant this module owns was broken — never reachable from user input,
/// so it carries no advice, only the broken invariant.
pub(super) fn internal(what: &str) -> ConvertError {
    ConvertError::Io(std::io::Error::other(format!("internal: {what}")))
}

/// The ordered parallel reader (#494): that `--read-workers N` delivers
/// exactly what one reader delivers, whatever N is and however unevenly the
/// workers are paced.
#[cfg(test)]
mod read_tests {
    use super::*;
    use arrow_array::{ArrayRef, Int64Array};
    use arrow_schema::{DataType, Field, Schema};
    use std::fs::File;
    use std::sync::Arc;

    /// A part larger than the window is staged whole, so two of them side by
    /// side pass twice the window.
    #[test]
    fn rolling_peak_covers_parts_larger_than_the_window() {
        assert_eq!(rolling_peak_bytes(&[10; 100], 50), 100);
        assert_eq!(rolling_peak_bytes(&[10, 400, 300, 10], 50), 700);
        assert_eq!(rolling_peak_bytes(&[10, 400, 10, 10], 50), 430);
        assert_eq!(rolling_peak_bytes(&[10, 400, 100, 10], 200), 520);
        assert_eq!(rolling_peak_bytes(&[10, 10], 50), 20);
        assert_eq!(rolling_peak_bytes(&[], 50), 0);
    }

    /// A tiny window does not cut a many-part read into a window per part.
    #[test]
    fn a_rolling_read_has_a_bounded_number_of_windows() {
        let parts = vec![1000; 100_000];
        let windows = rolling_windows(&parts, 1);
        assert!(windows.len() as u64 <= 2 * MAX_ROLLING_WINDOWS);
        assert_eq!(windows.last().unwrap().end, parts.len());
        let largest = windows.iter().map(|w| w.len() as u64 * 1000).max();
        assert!(2 * largest.unwrap() <= rolling_peak_bytes(&parts, 1));
        assert_eq!(rolling_windows(&[10; 3], 1), [0..1, 1..2, 2..3]);
    }

    /// #846 review: the 101 `--cluster-categories` count columns cost 8 B
    /// each plus a validity bit per output row, and the pass-2 window price
    /// carries them.
    #[test]
    fn generated_count_columns_are_priced() {
        let footer = FooterPrice {
            row_bytes: 100,
            group_rows: 1,
        };
        assert_eq!(footer.with_generated_int64_columns(0).row_bytes, 100);
        let priced = footer.with_generated_int64_columns(101);
        assert_eq!(priced.row_bytes, 100 + 101 * 8 + 13);
        let budget = super::super::memory::MemoryBudget::with_available(None);
        let window = budget.window_price(8192, Some(8192 * priced.row_bytes), 1.0, None);
        assert_eq!(window.bytes, 8192 * 2 * 921);
    }
    use tylertoo_io::test_support::ArrowWriter;
    use tylertoo_io::test_support::WriterProperties;

    #[test]
    fn regrouping_preserves_byte_safe_reader_splits() {
        use arrow_array::StringArray;
        let mut regroup = Regrouper {
            limit: 1000,
            ..Default::default()
        };
        for value in ["x".repeat(600), "y".repeat(600)] {
            let mut values = vec![String::new(); 50];
            values[0] = value;
            regroup.push(
                RecordBatch::try_from_iter(vec![(
                    "name",
                    Arc::new(StringArray::from(values)) as ArrayRef,
                )])
                .unwrap(),
            );
        }
        // A 600-byte row costs 617 bytes and an empty one 17 under a
        // 1000-byte bound: 23 rows from a long row, then the 27 empty ones
        // left before the next long row.
        let mut sizes = Vec::new();
        while let Some(batch) = regroup.take_all().unwrap() {
            let array = batch
                .column(0)
                .as_any()
                .downcast_ref::<StringArray>()
                .unwrap();
            assert!(
                *array.value_offsets().last().unwrap() <= 1000,
                "parallel regrouping reconstructed an oversized column"
            );
            sizes.push(batch.num_rows());
        }
        assert_eq!(sizes, [23, 27, 23, 27]);
    }

    fn schema() -> Arc<Schema> {
        Arc::new(Schema::new(vec![Field::new("id", DataType::Int64, false)]))
    }

    /// A parallel read says when its largest segment holds more rows than a
    /// reader's queue can buffer ahead, and only then.
    #[test]
    fn a_read_says_when_a_segment_outgrows_a_readers_queue() {
        let logging = crate::test_log::install();
        // `read_all`'s tuning at four workers.
        let shape = resolve_read_shape(ReadTuning {
            budget: MemoryBudget::with_available(Some(256 << 30)),
            batch_size: 96,
            workers: 4,
            avg_geom_bytes: Some(8),
            footer: None,
            profile: MemoryProfile::Auto,
        });
        let queue = shape.depth * 96;
        let said = |rg_rows: usize| {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("in.parquet");
            write_input(&path, 3 * rg_rows as i64, rg_rows);
            let source = ConvertSource::resolve(path.to_str().unwrap()).unwrap();
            crate::test_log::take_thread_lines();
            read_all(&source, 96, 4, None);
            assert!(
                LAST_READ_WORKERS.with(std::cell::Cell::get) > 1,
                "a parallel read"
            );
            crate::test_log::take_thread_lines()
                .iter()
                .filter(|l| l.contains("largest segment"))
                .count()
        };
        let (fits, exact, over) = (said(queue / 2), said(queue), said(queue + 1));
        if logging {
            assert_eq!((fits, exact, over), (0, 0, 1), "queue of {queue} rows");
        }
    }

    /// An empty batch is never queued: a batch that already lines up with
    /// the request is still handed back as is, not copied (#494).
    #[test]
    fn an_empty_batch_does_not_cost_the_next_one_its_zero_copy_take() {
        let mut regroup = Regrouper::default();
        let ids = |v: Vec<i64>| {
            RecordBatch::try_new(schema(), vec![Arc::new(Int64Array::from(v)) as ArrayRef]).unwrap()
        };
        let batch = ids((0..5).collect());
        regroup.push(ids(Vec::new()));
        regroup.push(batch.clone());
        let taken = regroup.take(5).unwrap();
        assert!(
            Arc::ptr_eq(taken.column(0), batch.column(0)),
            "a lined-up batch must come back uncopied"
        );
        assert!(regroup.take_all().unwrap().is_none());
    }

    /// #544: only a read that wanted several readers and was held to one
    /// (a remote input not yet staged) says it reads sequentially. A
    /// one-reader read and a parallel local read say nothing.
    #[cfg(feature = "remote")]
    #[test]
    fn only_a_read_held_to_one_reader_says_it_reads_sequentially() {
        let logging = crate::test_log::install();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("in.parquet");
        write_input(&path, 3000, 250);
        let local = ConvertSource::resolve(path.to_str().unwrap()).unwrap();
        let mut bytes = Vec::new();
        let mut w = ArrowWriter::try_new(
            &mut bytes,
            schema(),
            Some(
                WriterProperties::builder()
                    .set_max_row_group_row_count(Some(250))
                    .build(),
            ),
        )
        .unwrap();
        w.write(
            &RecordBatch::try_new(
                schema(),
                vec![Arc::new(Int64Array::from((0..3000).collect::<Vec<i64>>())) as ArrayRef],
            )
            .unwrap(),
        )
        .unwrap();
        w.close().unwrap();
        let remote =
            ConvertSource::single(crate::input::test_memory_source(bytes, "unstaged.parquet"));
        let said = |source: &ConvertSource, workers: usize| {
            crate::test_log::take_thread_lines();
            read_all(source, 96, workers, None);
            let readers = LAST_READ_WORKERS.with(std::cell::Cell::get);
            let lines = crate::test_log::take_thread_lines();
            (
                readers,
                lines
                    .iter()
                    .filter(|l| l.contains("reading sequentially"))
                    .count(),
            )
        };
        let (one, local_many, remote_many) = (said(&local, 1), said(&local, 4), said(&remote, 4));
        assert_eq!(one.0, 1);
        assert!(local_many.0 > 1, "the local read must run in parallel");
        assert_eq!(remote_many.0, 1, "an unstaged remote read is sequential");
        if logging {
            assert_eq!((one.1, local_many.1, remote_many.1), (0, 0, 1));
        }
    }

    /// Write `rows` sequentially-numbered rows into `path`, `rg_rows` per row
    /// group — the shape that decides how the input can be split.
    fn write_input(path: &std::path::Path, rows: i64, rg_rows: usize) {
        let s = schema();
        let batch = RecordBatch::try_new(
            s.clone(),
            vec![Arc::new(Int64Array::from((0..rows).collect::<Vec<_>>())) as ArrayRef],
        )
        .unwrap();
        let props = WriterProperties::builder()
            .set_max_row_group_row_count(Some(rg_rows))
            .build();
        let mut w = ArrowWriter::try_new(File::create(path).unwrap(), s, Some(props)).unwrap();
        w.write(&batch).unwrap();
        w.close().unwrap();
    }

    /// `(row counts per delivered batch, the ids in delivery order, the
    /// row offsets each batch was announced at)`.
    type Delivered = (Vec<usize>, Vec<i64>, Vec<usize>);

    /// Read `source` through [`read_in_order`] with a forced shape, optionally
    /// pausing in the consumer to pace the workers unevenly.
    fn read_all(
        source: &ConvertSource,
        batch_size: usize,
        workers: usize,
        stall: Option<Duration>,
    ) -> Delivered {
        let (mut counts, mut ids, mut offsets) = (Vec::new(), Vec::new(), Vec::new());
        read_in_order(
            source,
            None,
            None,
            ReadTuning {
                budget: MemoryBudget::with_available(Some(256 << 30)),
                batch_size,
                workers,
                // Tiny rows: the read-ahead sizing must not silently collapse
                // the worker count in these fixtures.
                avg_geom_bytes: Some(8),
                footer: None,
                profile: MemoryProfile::Auto,
            },
            |batch, offset, _dur| {
                if let Some(d) = stall {
                    std::thread::sleep(d);
                }
                counts.push(batch.num_rows());
                offsets.push(offset);
                ids.extend(
                    batch
                        .column(0)
                        .as_any()
                        .downcast_ref::<Int64Array>()
                        .unwrap()
                        .values()
                        .iter()
                        .copied(),
                );
                Ok(ReadFlow::Continue)
            },
        )
        .unwrap();
        (counts, ids, offsets)
    }

    /// Whether this process is the child that runs test `name` alone, with the
    /// byte ceiling scaled to 16 KiB; the first call runs that child.
    #[cfg(feature = "testing")]
    fn in_a_child_with_byte_limit(name: &str) -> bool {
        const CHILD: &str = "TYLERTOO_858_TEST_CHILD";
        if std::env::var_os(CHILD).is_some() {
            return true;
        }
        let (_, module) = module_path!().split_once("::").expect("crate::module path");
        let name = format!("{module}::{name}");
        let out = std::process::Command::new(std::env::current_exe().expect("test binary path"))
            .args([name.as_str(), "--exact", "--test-threads=1", "--nocapture"])
            .env(CHILD, "1")
            .env("TYLERTOO_BYTE_ARRAY_LIMIT_BYTES", "16384")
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

    /// Any table of lists, structs, narrow dictionaries and nulls, in any row
    /// groups: two to four workers deliver the batches of one, at the byte
    /// ceiling and at a small one (#857, #858).
    #[cfg(feature = "testing")]
    #[test]
    fn any_table_reads_alike_on_any_number_of_workers() {
        use proptest::prelude::*;
        in_a_child_with_byte_limit("any_table_reads_alike_on_any_number_of_workers");
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("in.parquet");
        proptest!(ProptestConfig::with_cases(64), |(
            seed: u64,
            groups in prop::collection::vec(prop::collection::vec(1usize..90, 1..4), 1..8),
            batch_size in prop::sample::select(vec![7usize, 64, 1024]),
        )| {
            let table = tylertoo_io::test_support::random_table(seed, &groups.concat());
            let out = File::create(&path).unwrap();
            let mut w = ArrowWriter::try_new(out, table[0].schema(), None).unwrap();
            let mut rest = table.iter();
            for group in &groups {
                rest.by_ref().take(group.len()).for_each(|b| w.write(b).unwrap());
                w.flush().unwrap();
            }
            w.close().unwrap();
            let source = ConvertSource::resolve(path.to_str().unwrap()).unwrap();
            let read = |workers| {
                let mut batches = Vec::new();
                let mut rows = 0;
                let tuning = ReadTuning {
                    budget: MemoryBudget::with_available(Some(256 << 30)),
                    batch_size,
                    workers,
                    avg_geom_bytes: Some(8),
                    footer: None,
                    profile: MemoryProfile::Auto,
                };
                read_in_order(&source, None, None, tuning, |batch, offset, _| {
                    assert_eq!(offset, rows, "the row a batch starts at");
                    rows += batch.num_rows();
                    batches.push(batch);
                    Ok(ReadFlow::Continue)
                })
                .unwrap();
                batches
            };
            let one = read(1);
            let rows: usize = one.iter().map(RecordBatch::num_rows).sum();
            prop_assert_eq!(rows, groups.iter().flatten().sum::<usize>());
            let sizes = |b: &[RecordBatch]| b.iter().map(RecordBatch::num_rows).collect::<Vec<_>>();
            for workers in 2..=4 {
                let got = read(workers);
                prop_assert_eq!(sizes(&got), sizes(&one), "{} workers: {}", workers, table[0].schema());
                prop_assert!(got == one, "{workers} workers");
            }
        });
    }

    /// #858: the contract once the byte bound cuts batches before the batch
    /// size. List-heavy rows (25 Int64 values each, 1,000-row groups) decode
    /// one row at a time and cost 447 bytes, so the 16 KiB scaled ceiling cuts
    /// every batch near 36 rows of the 128 asked for. Sequential joins and the
    /// parallel regrouping must cut the same rows. The ceiling is process
    /// environment, so the read runs in a child.
    #[cfg(feature = "testing")]
    #[test]
    fn parallel_reads_reproduce_byte_cut_batches() {
        use arrow_array::builder::{Int64Builder, ListBuilder};
        if !in_a_child_with_byte_limit("parallel_reads_reproduce_byte_cut_batches") {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("in.parquet");
        let rows = 6_000_i64;
        let mut lists = ListBuilder::new(Int64Builder::new());
        for i in 0..rows {
            lists.values().append_slice(&[i; 25]);
            lists.append(true);
        }
        let batch = RecordBatch::try_from_iter([
            (
                "id",
                Arc::new(Int64Array::from_iter_values(0..rows)) as ArrayRef,
            ),
            ("tags", Arc::new(lists.finish()) as ArrayRef),
        ])
        .unwrap();
        let props = WriterProperties::builder()
            .set_max_row_group_row_count(Some(1_000))
            .build();
        let mut w = ArrowWriter::try_new(File::create(&path).unwrap(), batch.schema(), Some(props))
            .unwrap();
        w.write(&batch).unwrap();
        w.close().unwrap();
        let source = ConvertSource::resolve(path.to_str().unwrap()).unwrap();
        let reference = read_all(&source, 128, 1, None);
        assert_eq!(reference.0.iter().sum::<usize>(), 6_000);
        assert!(
            reference.0.iter().all(|&n| n < 128),
            "the byte bound must cut every batch: {:?}",
            reference.0
        );
        for workers in [2usize, 3, 4] {
            let got = read_all(&source, 128, workers, None);
            assert!(last_read_workers() > 1, "the fixture must read in parallel");
            assert_eq!(
                got.0, reference.0,
                "--read-workers {workers} must cut the same batches as a single reader"
            );
            assert_eq!(got, reference);
        }
    }

    /// #876: a local segment decoded on three threads, column splits
    /// reading one file handle at once, yields the batches one thread
    /// does. Parquet's own `File` reader seeks the offset every clone of
    /// the handle shares, so concurrent splits over it read wrong pages.
    #[test]
    fn a_local_segment_decodes_the_same_batches_on_several_threads() {
        use arrow_array::builder::{ListBuilder, StringBuilder};
        use arrow_array::StringArray;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("in.parquet");
        let rows = 3_000_i64;
        let mut tags = ListBuilder::new(StringBuilder::new());
        for i in 0..rows {
            for j in 0..i % 5 {
                tags.values().append_value(format!("tag-{j}-{}", i % 11));
            }
            tags.append(true);
        }
        let batch = RecordBatch::try_from_iter([
            (
                "id",
                Arc::new(Int64Array::from_iter_values(0..rows)) as ArrayRef,
            ),
            (
                "name",
                Arc::new(StringArray::from_iter_values(
                    (0..rows).map(|i| format!("name-{}", i * 7919 % 1_000)),
                )) as ArrayRef,
            ),
            ("tags", Arc::new(tags.finish()) as ArrayRef),
            (
                "rank",
                Arc::new(Int64Array::from_iter_values((0..rows).map(|i| i * 31 % 97))) as ArrayRef,
            ),
            // Wide enough that a 256-row decode splits its columns.
            (
                "note",
                Arc::new(StringArray::from_iter_values(
                    (0..rows).map(|i| format!("{i:01500}")),
                )) as ArrayRef,
            ),
        ])
        .unwrap();
        let props = WriterProperties::builder()
            .set_max_row_group_row_count(Some(500))
            .set_data_page_row_count_limit(64)
            .set_write_batch_size(64)
            .build();
        let mut w = ArrowWriter::try_new(File::create(&path).unwrap(), batch.schema(), Some(props))
            .unwrap();
        w.write(&batch).unwrap();
        w.close().unwrap();
        let source = ConvertSource::resolve(path.to_str().unwrap()).unwrap();
        let segments = source.read_segments(None, usize::MAX).unwrap();
        assert_eq!(segments.len(), 1);
        let read = |threads: usize| -> Vec<RecordBatch> {
            source
                .open_segment(&segments[0], None, 256, threads)
                .unwrap()
                .map(Result::unwrap)
                .collect()
        };
        let one = read(1);
        assert_eq!(one.iter().map(RecordBatch::num_rows).sum::<usize>(), 3_000);
        for _ in 0..5 {
            assert_eq!(read(3), one);
        }
    }

    /// #857: six 100-row groups, each with its own 100 `Dictionary(Int8, _)`
    /// values. The reader plans 128-row batches; a merge regrouping to the
    /// 8,192 rows asked for would join 600 distinct values and overflow.
    #[test]
    fn parallel_reads_stay_within_a_narrow_dictionary_key() {
        use arrow_array::types::Int8Type;
        use arrow_array::DictionaryArray;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("in.parquet");
        let group = |start: i64| {
            let names: Vec<String> = (start..start + 100).map(|i| format!("v{i}")).collect();
            let names: DictionaryArray<Int8Type> = names.iter().map(String::as_str).collect();
            RecordBatch::try_from_iter([
                (
                    "id",
                    Arc::new(Int64Array::from_iter_values(start..start + 100)) as ArrayRef,
                ),
                ("name", Arc::new(names) as ArrayRef),
            ])
            .unwrap()
        };
        let mut w =
            ArrowWriter::try_new(File::create(&path).unwrap(), group(0).schema(), None).unwrap();
        for start in (0..600).step_by(100) {
            w.write(&group(start)).unwrap();
            w.flush().unwrap();
        }
        w.close().unwrap();
        let source = ConvertSource::resolve(path.to_str().unwrap()).unwrap();
        let reference = read_all(&source, 8_192, 1, None);
        assert!(reference.0.iter().all(|&n| n <= 128), "{:?}", reference.0);
        for workers in [2usize, 3, 4] {
            let got = read_all(&source, 8_192, workers, None);
            assert!(last_read_workers() > 1, "the fixture must read in parallel");
            assert_eq!(got, reference, "--read-workers {workers}");
        }
    }

    /// Six 60-row groups of `column(start)`, each holding 120 values of its
    /// own in an Int8 dictionary, read by 2 to 4 workers: the batches one
    /// reader cuts, with worker seams mid-batch so the merge joins two
    /// groups' dictionaries (#857).
    fn assert_parallel_reads_join_narrow_dictionaries(column: impl Fn(i64) -> ArrayRef) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("in.parquet");
        let group = |start: i64| {
            RecordBatch::try_from_iter([
                (
                    "id",
                    Arc::new(Int64Array::from_iter_values(start..start + 60)) as ArrayRef,
                ),
                ("name", column(start)),
            ])
            .unwrap()
        };
        let mut w =
            ArrowWriter::try_new(File::create(&path).unwrap(), group(0).schema(), None).unwrap();
        for start in (0..360).step_by(60) {
            w.write(&group(start)).unwrap();
            w.flush().unwrap();
        }
        w.close().unwrap();
        let source = ConvertSource::resolve(path.to_str().unwrap()).unwrap();
        let reference = read_all(&source, 8_192, 1, None);
        for workers in [2usize, 3, 4] {
            let got = read_all(&source, 8_192, workers, None);
            assert!(last_read_workers() > 1, "the fixture must read in parallel");
            assert_eq!(got, reference, "--read-workers {workers}");
        }
    }

    /// Rows `start..start + 60`'s 120 values, `v{2 * row}` and the next.
    fn narrow_dictionary(start: i64) -> ArrayRef {
        use arrow_array::types::Int8Type;
        use arrow_array::DictionaryArray;
        let names: Vec<String> = (2 * start..2 * start + 120)
            .map(|i| format!("v{i}"))
            .collect();
        let names: DictionaryArray<Int8Type> = names.iter().map(String::as_str).collect();
        Arc::new(names)
    }

    fn pairs(values: ArrayRef) -> ArrayRef {
        let field = Arc::new(Field::new_list_field(values.data_type().clone(), true));
        Arc::new(arrow_array::FixedSizeListArray::new(field, 2, values, None))
    }

    fn listed(values: ArrayRef, each: usize) -> ArrayRef {
        let field = Arc::new(Field::new_list_field(values.data_type().clone(), true));
        let offsets = arrow_buffer::OffsetBuffer::from_lengths(std::iter::repeat_n(each, 60));
        Arc::new(arrow_array::ListArray::new(field, offsets, values, None))
    }

    #[test]
    fn parallel_reads_join_listed_narrow_dictionaries() {
        assert_parallel_reads_join_narrow_dictionaries(|s| listed(narrow_dictionary(s), 2));
    }

    #[test]
    fn parallel_reads_join_fixed_size_lists_of_narrow_dictionaries() {
        assert_parallel_reads_join_narrow_dictionaries(|s| pairs(narrow_dictionary(s)));
    }

    #[test]
    fn parallel_reads_join_listed_fixed_size_lists_of_narrow_dictionaries() {
        assert_parallel_reads_join_narrow_dictionaries(|s| listed(pairs(narrow_dictionary(s)), 1));
    }

    /// The whole contract in one assertion: for a batch size that does NOT
    /// divide the row-group size — so every worker seam falls mid-batch and
    /// the merge has to splice — 2, 3 and 4 workers must deliver byte-for-byte
    /// what 1 worker delivers, batch boundaries included. Batch boundaries are
    /// not cosmetic: the overview writer issues one column-writer call per
    /// slice it is handed, and parquet checks its data-page limits per call.
    #[test]
    fn parallel_reads_reproduce_the_sequential_batch_sequence() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("in.parquet");
        // 9 row groups of 700 rows; batch 128 divides neither 700 nor 6300.
        write_input(&path, 6300, 700);
        let source = ConvertSource::resolve(path.to_str().unwrap()).unwrap();
        // Guard the guard: if the read-ahead sizing ever leaves this fixture
        // with a single segment, the comparison below is vacuous.
        let shape = resolve_read_shape(ReadTuning {
            budget: MemoryBudget::with_available(Some(256 << 30)),
            batch_size: 128,
            workers: 4,
            avg_geom_bytes: Some(8),
            footer: None,
            profile: MemoryProfile::Auto,
        });
        let segments = plan_segments(&source, None, shape).unwrap();
        assert!(
            segments.len() > 1 && shape.workers > 1,
            "fixture must actually split: {} segment(s), {} worker(s)",
            segments.len(),
            shape.workers
        );
        let seam: usize = segments[0].rows;
        assert_ne!(
            seam % 128,
            0,
            "the seam must fall mid-batch, or the merge's splice path is never taken"
        );
        let reference = read_all(&source, 128, 1, None);
        assert_eq!(
            reference.0.iter().sum::<usize>(),
            6300,
            "the reference read must cover every row"
        );
        assert_eq!(
            *reference.0.last().unwrap(),
            6300 % 128,
            "only the final batch may be short"
        );
        for workers in [2usize, 3, 4] {
            let got = read_all(&source, 128, workers, None);
            assert_eq!(
                got, reference,
                "--read-workers {workers} must deliver the same batches, ids and \
                 row offsets as a single reader"
            );
        }
    }

    /// #717: the queue bound alone let a roomy machine cut 4 workers' worth
    /// of input into 2–3 segments, and the merge then waited on worker 0's
    /// long first segment while the rest sat idle. With room to spare, each
    /// worker gets several segments, as far as the row groups allow.
    #[test]
    fn parallel_reads_give_each_worker_several_segments() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("in.parquet");
        // 9 row groups of 700 rows: the queue bound alone allows 3968-row
        // segments, i.e. two segments for four workers.
        write_input(&path, 6300, 700);
        let source = ConvertSource::resolve(path.to_str().unwrap()).unwrap();
        let tuning = ReadTuning {
            budget: MemoryBudget::with_available(Some(256 << 30)),
            batch_size: 128,
            workers: 4,
            avg_geom_bytes: Some(8),
            footer: None,
            profile: MemoryProfile::Auto,
        };
        let shape = resolve_read_shape(tuning);
        assert_eq!(shape.workers, 4);
        assert!(
            source
                .read_segments(None, shape.segment_target_rows)
                .unwrap()
                .len()
                < 4,
            "the queue bound alone must under-split this fixture, or the test is vacuous"
        );
        let segments = plan_segments(&source, None, shape).unwrap();
        assert_eq!(
            segments
                .iter()
                .map(|s| s.row_groups.clone())
                .collect::<Vec<_>>(),
            (0..9).map(|g| vec![g]).collect::<Vec<_>>(),
            "one row group per segment: 6300 rows / (4 workers × 4) is under a row group"
        );
        assert_eq!(parallel_read_segments(&source, None, tuning), 9);
    }

    /// #544: a remote source whose read is fully staged to the local spill
    /// reads in parallel like a local one; one that is not yet staged, or
    /// staged for other columns, still reads sequentially. Both reproduce the
    /// sequential reader's batches. On main every remote source read
    /// sequentially, staged or not (`!source.is_remote()`).
    #[cfg(feature = "remote")]
    #[test]
    fn a_fully_staged_remote_source_reads_in_parallel() {
        let s = Arc::new(Schema::new(vec![
            Field::new("id", DataType::Int64, false),
            Field::new("twice", DataType::Int64, false),
        ]));
        let ids: Vec<i64> = (0..3000).collect();
        let batch = RecordBatch::try_new(
            s.clone(),
            vec![
                Arc::new(Int64Array::from(ids.clone())) as ArrayRef,
                Arc::new(Int64Array::from(
                    ids.iter().map(|i| i * 2).collect::<Vec<_>>(),
                )) as ArrayRef,
            ],
        )
        .unwrap();
        let props = WriterProperties::builder()
            .set_max_row_group_row_count(Some(250))
            .build();
        let mut bytes = Vec::new();
        let mut w = ArrowWriter::try_new(&mut bytes, s, Some(props)).unwrap();
        w.write(&batch).unwrap();
        w.close().unwrap();
        // A fresh source per case: a read fills the spill as it fetches.
        let fresh = || {
            ConvertSource::single(crate::input::test_memory_source(
                bytes.clone(),
                "staged.parquet",
            ))
        };
        let read = |source: &ConvertSource, workers: usize, projection: Option<&[usize]>| {
            let mut out: Vec<(usize, Vec<i64>)> = Vec::new();
            read_in_order(
                source,
                None,
                projection,
                ReadTuning {
                    budget: MemoryBudget::with_available(Some(256 << 30)),
                    batch_size: 96,
                    workers,
                    avg_geom_bytes: Some(8),
                    footer: None,
                    profile: MemoryProfile::Auto,
                },
                |batch, offset, _dur| {
                    let col = batch
                        .column(0)
                        .as_any()
                        .downcast_ref::<Int64Array>()
                        .unwrap();
                    out.push((offset, col.values().to_vec()));
                    Ok(ReadFlow::Continue)
                },
            )
            .unwrap();
            (out, LAST_READ_WORKERS.with(std::cell::Cell::get))
        };
        let stage_first_column = || {
            let source = fresh();
            let plan = source.staging_plan_for(None, Some(&[0])).unwrap();
            source
                .stage_within(&plan, crate::input::unbudgeted_stage_admission())
                .unwrap();
            source
        };

        let (sequential, workers) = read(&fresh(), 4, None);
        assert_eq!(workers, 1, "nothing staged: sequential");
        // Column 0 staged: a full read still needs column 1 from the network.
        assert_eq!(read(&stage_first_column(), 4, None).1, 1);
        // A read of column 0 alone needs nothing more.
        let (projected, workers) = read(&stage_first_column(), 4, Some(&[0]));
        assert!(workers > 1, "a fully staged read used {workers} reader(s)");
        assert_eq!(projected, sequential);
    }

    /// Pass 1 reads a projection — the geometry plus the columns its flags
    /// name — and #717 moved it onto this reader. Every worker must read the
    /// projected columns only, and the merge must still reproduce the
    /// sequential reader's batches exactly.
    #[test]
    fn parallel_reads_honour_a_projection() {
        use arrow_array::Float64Array;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("in.parquet");
        let s = Arc::new(Schema::new(vec![
            Field::new("id", DataType::Int64, false),
            Field::new("half", DataType::Float64, false),
        ]));
        let ids: Vec<i64> = (0..3000).collect();
        let batch = RecordBatch::try_new(
            s.clone(),
            vec![
                Arc::new(Int64Array::from(ids.clone())) as ArrayRef,
                Arc::new(Float64Array::from(
                    ids.iter().map(|&i| i as f64 / 2.0).collect::<Vec<_>>(),
                )) as ArrayRef,
            ],
        )
        .unwrap();
        let props = WriterProperties::builder()
            .set_max_row_group_row_count(Some(250))
            .build();
        let mut w = ArrowWriter::try_new(File::create(&path).unwrap(), s, Some(props)).unwrap();
        w.write(&batch).unwrap();
        w.close().unwrap();
        let source = ConvertSource::resolve(path.to_str().unwrap()).unwrap();
        let tuning = ReadTuning {
            budget: MemoryBudget::with_available(Some(256 << 30)),
            batch_size: 96,
            workers: 4,
            avg_geom_bytes: Some(8),
            footer: None,
            profile: MemoryProfile::Auto,
        };
        assert!(
            parallel_read_segments(&source, None, tuning) > 1,
            "fixture must split, or the parallel path is never taken"
        );

        let read = |workers: usize| {
            let mut out: Vec<(usize, Vec<f64>)> = Vec::new();
            read_in_order(
                &source,
                None,
                Some(&[1]),
                ReadTuning {
                    budget: MemoryBudget::with_available(Some(256 << 30)),
                    batch_size: 96,
                    workers,
                    avg_geom_bytes: Some(8),
                    footer: None,
                    profile: MemoryProfile::Auto,
                },
                |batch, offset, _dur| {
                    assert_eq!(batch.num_columns(), 1, "only the projected column");
                    assert_eq!(batch.schema().field(0).name(), "half");
                    let col = batch
                        .column(0)
                        .as_any()
                        .downcast_ref::<Float64Array>()
                        .unwrap();
                    out.push((offset, col.values().to_vec()));
                    Ok(ReadFlow::Continue)
                },
            )
            .unwrap();
            out
        };
        let reference = read(1);
        let values: Vec<f64> = reference.iter().flat_map(|(_, v)| v.clone()).collect();
        assert_eq!(
            values,
            ids.iter().map(|&i| i as f64 / 2.0).collect::<Vec<_>>()
        );
        for workers in [2usize, 4] {
            assert_eq!(
                read(workers),
                reference,
                "--read-workers {workers} must read the same projected batches"
            );
        }
    }

    /// Uneven pacing is the interesting case for an in-order merge: a
    /// consumer that stalls lets the fast workers run far ahead and fill their
    /// queues, so the merge sees segments arrive wildly out of completion
    /// order. Delivery order must not notice.
    #[test]
    fn in_order_merge_survives_uneven_worker_pacing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("in.parquet");
        write_input(&path, 4000, 333);
        let source = ConvertSource::resolve(path.to_str().unwrap()).unwrap();
        let reference = read_all(&source, 64, 1, None);
        let paced = read_all(&source, 64, 4, Some(Duration::from_micros(200)));
        assert_eq!(
            paced, reference,
            "a stalling consumer must not reorder or re-chunk the stream"
        );
    }

    /// Parts are read sequentially and a part's last batch is short, so a part
    /// boundary is a batch boundary — a merge that let rows flow across one
    /// would produce a different (and wrong) chunking.
    #[test]
    fn part_boundaries_stay_batch_boundaries() {
        let dir = tempfile::tempdir().unwrap();
        // Three parts, none a multiple of the batch size.
        for (i, rows) in [(0, 500i64), (1, 301), (2, 777)] {
            write_input(&dir.path().join(format!("p{i}.parquet")), rows, 120);
        }
        let source = ConvertSource::resolve(dir.path().to_str().unwrap()).unwrap();
        assert_eq!(source.parts().len(), 3, "fixture must resolve to 3 parts");
        let reference = read_all(&source, 64, 1, None);
        // Per part: full 64-row batches then a short tail.
        let expected: Vec<usize> = [500usize, 301, 777]
            .iter()
            .flat_map(|&n| {
                let mut v = vec![64; n / 64];
                if n % 64 != 0 {
                    v.push(n % 64);
                }
                v
            })
            .collect();
        assert_eq!(
            reference.0, expected,
            "the sequential reader must end each part on a short batch"
        );
        for workers in [2usize, 4] {
            assert_eq!(
                read_all(&source, 64, workers, None),
                reference,
                "--read-workers {workers} must not carry rows across a part boundary"
            );
        }
    }

    /// `--read-workers 1` is the reference path, not a one-worker instance of
    /// the parallel one: it must open a single stream and hand its batches
    /// straight through.
    #[test]
    fn one_worker_is_the_sequential_reader() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("in.parquet");
        write_input(&path, 1000, 250);
        let source = ConvertSource::resolve(path.to_str().unwrap()).unwrap();
        let (counts, ids, offsets) = read_all(&source, 300, 1, None);
        assert_eq!(counts, vec![300, 300, 300, 100]);
        assert_eq!(offsets, vec![0, 300, 600, 900]);
        assert_eq!(ids, (0..1000i64).collect::<Vec<_>>());
    }

    /// A consumer that stops mid-stream must not hang: the workers are parked
    /// on full queues, and dropping the receivers is what releases them.
    #[test]
    fn a_stopping_consumer_releases_the_workers() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("in.parquet");
        write_input(&path, 20_000, 500);
        let source = ConvertSource::resolve(path.to_str().unwrap()).unwrap();
        let (done_tx, done_rx) = crossbeam_channel::bounded::<usize>(1);
        std::thread::spawn(move || {
            let mut seen = 0usize;
            read_in_order(
                &source,
                None,
                None,
                ReadTuning {
                    budget: MemoryBudget::with_available(Some(256 << 30)),
                    batch_size: 64,
                    workers: 4,
                    avg_geom_bytes: Some(8),
                    footer: None,
                    profile: MemoryProfile::Auto,
                },
                |_batch, _offset, _dur| {
                    seen += 1;
                    Ok(if seen >= 3 {
                        ReadFlow::Stop
                    } else {
                        ReadFlow::Continue
                    })
                },
            )
            .unwrap();
            let _ = done_tx.send(seen);
        });
        let seen = done_rx
            .recv_timeout(Duration::from_secs(30))
            .expect("a stopping consumer must not deadlock its reader workers");
        assert_eq!(seen, 3);
    }

    /// The read-ahead sizing is what makes the parallelism real: a segment
    /// must fit in its worker's queue, and the worker count must fall rather
    /// than the per-worker queue going below the useful floor.
    /// #817: a capped read keeps each worker's queue at the cap and its
    /// segments inside that queue; no cap is the budget's shape.
    #[test]
    fn a_capped_read_holds_its_queues_to_the_cap() {
        let shape = ReadShape {
            workers: 4,
            depth: READ_AHEAD_MAX_BATCHES,
            segment_target_rows: (READ_AHEAD_MAX_BATCHES - 1) * 100,
            decode_threads: 4,
            decode_units: 12,
        };
        assert_eq!(shape.capped(None, 100), shape);
        let capped = shape.capped(Some(6), 100);
        assert_eq!((capped.workers, capped.depth), (4, 6));
        // #876: a consumer slower than its readers gains nothing from
        // column-split decode, so a capped read decodes on one thread.
        assert_eq!((capped.decode_threads, capped.decode_units), (1, 0));
        assert_eq!(capped.segment_target_rows, 500);
        assert_eq!(shape.capped(Some(1), 100).depth, READ_AHEAD_MIN_BATCHES);
    }

    #[test]
    fn read_shape_keeps_segments_inside_the_queue() {
        let shape = resolve_read_shape(ReadTuning {
            budget: MemoryBudget::with_available(Some(256 << 30)),
            batch_size: 8192,
            workers: 4,
            avg_geom_bytes: Some(64),
            footer: None,
            profile: MemoryProfile::Auto,
        });
        assert!(shape.workers >= 1 && shape.workers <= 4);
        assert!(shape.depth >= READ_AHEAD_MIN_BATCHES);
        assert!(shape.depth <= READ_AHEAD_MAX_BATCHES);
        assert!(
            shape.segment_target_rows <= (shape.depth - 1) * 8192,
            "a segment that cannot fit in its worker's queue makes the worker \
             park mid-segment, which serializes the reads again"
        );
    }

    /// A per-row estimate large enough that even one worker's floor queue
    /// exceeds the budget still yields a usable (single-worker) shape rather
    /// than zero workers or a zero-length segment.
    #[test]
    fn read_shape_degrades_to_one_worker_under_memory_pressure() {
        let shape = resolve_read_shape(ReadTuning {
            budget: MemoryBudget::with_available(Some(256 << 30)),
            batch_size: 8192,
            // 512 MiB per row: nothing is affordable.
            workers: 4,
            avg_geom_bytes: Some(512 * 1024 * 1024),
            footer: None,
            profile: MemoryProfile::Auto,
        });
        assert_eq!(shape.workers, 1, "an unaffordable read-ahead drops workers");
        assert!(shape.segment_target_rows >= 1);
    }

    #[test]
    fn read_ahead_prices_the_decoders_maximum_batch_allocation() {
        let shape = resolve_read_shape(ReadTuning {
            budget: MemoryBudget::with_available(Some(512 << 20)),
            batch_size: 100,
            workers: 8,
            avg_geom_bytes: Some(8),
            footer: None,
            profile: MemoryProfile::Bounded,
        });
        assert_eq!(
            shape.workers, 1,
            "tiny geometries do not price wide or dictionary-expanded properties"
        );
    }

    /// #716: footer bytes price a read batch at what it decodes to, capped at
    /// the reader's largest batch, and granting the read-ahead charges every
    /// queued batch to the run's budget, so the window sized after it sees
    /// what is left.
    #[test]
    fn the_read_ahead_is_priced_from_the_footers_and_charged() {
        let tuning = ReadTuning {
            budget: MemoryBudget::with_available(Some(2 << 30)),
            batch_size: 8192,
            workers: 4,
            avg_geom_bytes: Some(400),
            footer: Some(FooterPrice {
                row_bytes: 1_000,
                group_rows: 0,
            }),
            profile: MemoryProfile::Bounded,
        };
        let price = read_batch_price(tuning);
        assert_eq!((price.bytes, price.basis), (8_192_000, PriceBasis::Footer));
        let huge = read_batch_price(ReadTuning {
            footer: Some(FooterPrice {
                row_bytes: 1 << 20,
                group_rows: 0,
            }),
            ..tuning
        });
        assert_eq!(huge.bytes, tylertoo_io::decoded_batch_limit());
        // #955: a batch holds at least one row, whatever that row costs.
        let one_row = read_batch_price(ReadTuning {
            footer: Some(FooterPrice {
                row_bytes: 200 << 20,
                group_rows: 0,
            }),
            ..tuning
        });
        assert_eq!(one_row.bytes, 200 << 20);

        let mut budget = tuning.budget;
        let before = budget.remaining();
        let shape = resolve_read_shape(tuning);
        let grant = grant_read_ahead(&mut budget, tuning, 3);
        assert_eq!(grant.units, shape.workers * shape.depth + 3);
        assert_eq!(budget.remaining(), before - grant.bytes());
        // The read layer resolves the same shape from the pre-grant snapshot.
        assert_eq!(resolve_read_shape(tuning), shape);
        // Without footer bytes, the model floored at a whole decoded batch.
        let model = read_batch_price(ReadTuning {
            footer: None,
            ..tuning
        });
        assert_eq!(model.basis, PriceBasis::Model);
        assert!(model.bytes >= tylertoo_io::decoded_batch_limit());
    }

    /// #716: each read worker is also charged the row group its reader
    /// decodes, so a large-row-group input under a tight allowance gets fewer
    /// workers, and the grant covers every worker's row group.
    #[test]
    fn each_read_worker_is_charged_its_readers_row_group() {
        let small = ReadTuning {
            budget: MemoryBudget::with_available(Some(2 << 30)),
            batch_size: 8192,
            workers: 4,
            avg_geom_bytes: Some(400),
            footer: Some(FooterPrice {
                row_bytes: 1_000,
                group_rows: 8192,
            }),
            profile: MemoryProfile::Auto,
        };
        // 0.10 × 0.6 × 2 GiB is 15 batches of 8,192,000 B: a one-batch row
        // group leaves 3 workers of 4 + 1, as unpriced (15 / 4).
        assert_eq!(reader_batches(small), 1);
        assert_eq!(resolve_read_shape(small).workers, 3);
        // A 65,536-row group is 8 batches per reader: one worker fits.
        let large = ReadTuning {
            footer: Some(FooterPrice {
                row_bytes: 1_000,
                group_rows: 65_536,
            }),
            ..small
        };
        assert_eq!(reader_batches(large), 8);
        let shape = resolve_read_shape(large);
        assert_eq!(shape.workers, 1);
        let mut budget = large.budget;
        let grant = grant_read_ahead(&mut budget, large, 3);
        assert_eq!(grant.units, shape.workers * (shape.depth + 8) + 3);
        // `bounded` caps at or below main's, which the budget can only shrink;
        // `speed` reads at its maximum whatever the budget affords (#788).
        let bounded = |workers, available| {
            resolve_read_shape(ReadTuning {
                budget: MemoryBudget::with_available(Some(available)),
                workers,
                profile: MemoryProfile::Bounded,
                ..small
            })
        };
        let rich = bounded(8, 64 << 30);
        assert_eq!(
            (rich.workers, rich.depth),
            (READ_WORKERS_BOUNDED_MAX, READ_AHEAD_BOUNDED_MAX_BATCHES)
        );
        let tight = bounded(8, 2 << 30);
        assert_eq!(
            tight,
            ReadShape {
                // `bounded` decodes on one thread per reader (#876).
                decode_threads: 1,
                decode_units: 0,
                ..resolve_read_shape(ReadTuning {
                    workers: 8,
                    profile: MemoryProfile::Auto,
                    ..small
                })
            },
            "under a tight budget bounded reads no wider than auto"
        );
        let speed = resolve_read_shape(ReadTuning {
            profile: MemoryProfile::Speed,
            ..large
        });
        assert_eq!((speed.workers, speed.depth), (4, READ_AHEAD_MAX_BATCHES));
        // Without footers there is nothing to price a reader with.
        assert_eq!(
            reader_batches(ReadTuning {
                footer: None,
                ..small
            }),
            0
        );
    }

    /// #840: a level of an overview is one child of a struct. A leaf view
    /// decodes, prices and shows that child alone, and reads row groups in
    /// the order they are asked for, sequentially and in parallel.
    #[test]
    fn a_leaf_view_reads_one_struct_child_in_the_order_asked() {
        use crate::input::InputSource;
        use arrow_array::cast::AsArray as _;
        use arrow_array::types::Int64Type;
        use arrow_schema::{DataType, Field, Fields, Schema};

        let children: Fields = ["l0", "l1"]
            .map(|n| Field::new(n, DataType::Binary, true))
            .to_vec()
            .into();
        let schema = |children: Fields| {
            std::sync::Arc::new(Schema::new(vec![
                Field::new("id", DataType::Int64, false),
                Field::new("levels", DataType::Struct(children), false),
            ]))
        };
        let full = schema(children.clone());
        let mut file = tempfile::NamedTempFile::new().unwrap();
        let mut w = tylertoo_io::batch_writer(&mut file, full.clone(), false).unwrap();
        for g in 0..40i64 {
            let ids = Int64Array::from_iter_values(g * 10..g * 10 + 10);
            let blob = |n: usize| {
                std::sync::Arc::new(arrow_array::BinaryArray::from_iter_values(
                    (0..10).map(|_| vec![7u8; n]),
                )) as arrow_array::ArrayRef
            };
            let levels =
                arrow_array::StructArray::new(children.clone(), vec![blob(9000), blob(3)], None);
            w.write(
                &RecordBatch::try_new(
                    full.clone(),
                    vec![std::sync::Arc::new(ids), std::sync::Arc::new(levels)],
                )
                .unwrap(),
            )
            .unwrap();
            w.flush().unwrap();
        }
        w.close().unwrap();
        let footer = tylertoo_io::open_parquet(file.reopen().unwrap())
            .unwrap()
            .reader_metadata()
            .clone();
        let one = schema(vec![children[1].clone()].into());
        let view = ConvertSource::leaf_view(
            InputSource::Local(file.path().to_path_buf()),
            crate::resolved_schema::ResolvedSchema::resolve(&one).unwrap(),
            footer,
            crate::input_set::LeafView {
                leaves: vec![0, 2],
                rows: None,
            },
        );
        assert_eq!(view.schema().unwrap().fields(), one.fields());

        let groups: Vec<usize> = (0..40).rev().collect();
        let want: Vec<i64> = groups
            .iter()
            .flat_map(|&g| g as i64 * 10..g as i64 * 10 + 10)
            .collect();
        let selection = RowGroupSelection::from_parts(vec![groups]);
        let whole = ConvertSource::single(InputSource::Local(file.path().to_path_buf()));
        let limit = 64 << 10;
        let rows = |s: &ConvertSource| s.read_batch_rows(None, None, 10, limit).unwrap();
        assert!(rows(&whole) < 10);
        assert_eq!(rows(&view), 10, "the unread child costs nothing");

        for (workers, projection) in [(1, None), (4, Some([0usize, 1].as_slice()))] {
            let tuning = ReadTuning {
                budget: MemoryBudget::with_available(Some(64 << 30)),
                batch_size: 8,
                workers,
                avg_geom_bytes: None,
                footer: None,
                profile: MemoryProfile::Speed,
            };
            let mut ids = Vec::new();
            read_in_order_capped(
                &view,
                Some(&selection),
                projection,
                (tuning, None),
                &mut |batch: RecordBatch, _, _| {
                    assert_eq!(batch.column(1).as_struct().num_columns(), 1);
                    assert_eq!(
                        batch
                            .column(1)
                            .as_struct()
                            .column(0)
                            .as_binary::<i32>()
                            .value(0),
                        [7; 3]
                    );
                    ids.extend_from_slice(batch.column(0).as_primitive::<Int64Type>().values());
                    Ok(ReadFlow::Continue)
                },
            )
            .unwrap();
            assert_eq!(last_read_workers(), workers);
            assert_eq!(ids, want, "{workers} readers");
        }
    }
}
