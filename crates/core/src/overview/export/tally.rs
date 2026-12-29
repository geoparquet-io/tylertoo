//! #922: the export scan, taken while pass 2 draws the rows.
//!
//! Pass 2 knows each level's box of a row when it packs the geometry, and it
//! emits the rows in input order, which is all the scan reads the overview
//! back for. A `tiles` run hands [`ScanTally`] to its convert and then to its
//! export. The scan it makes is the file's own; where it may not be, the
//! export reads the file.

use std::panic::resume_unwind;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::thread::JoinHandle;

use crossbeam_channel::Sender;

use super::valve_predict::FannedRows;
use super::*;
use crate::overview::levels::LevelsMeta;
use crate::world::Grid;

/// The most a tally may hold beside pass 2: half for the predictor's state and
/// the tile counts, and a quarter each for the sample rows and the queues.
const TALLY_BYTES: u64 = 4 * KEPT_SAMPLE_BYTES;

/// Threads that follow the rows, a share of the levels each. A tile's state
/// follows its members in input order, so a level cannot be split; on NZ's
/// parcels all the levels are a core-second, beside a pass of two. PERF: not
/// the pool's, where a wait runs another batch's work, and the rows after it
/// wait for that.
const TALLY_THREADS: usize = 4;

/// Batches that may wait for one of those threads, at the full
/// [`TALLY_BYTES`]: 2.5 MB each on NZ.
const TALLY_QUEUE: usize = 8;

/// A batch's rows by level, coarse to fine.
pub(crate) type DrawnRows = Vec<FannedRows>;

/// What the rows are sized with.
#[expect(
    clippy::disallowed_types,
    reason = "#922: tells pass 2's workers that this run's tally is over; no diagnostic globals"
)]
pub(crate) struct Sizing {
    options: ExportOptions,
    zooms: Vec<u8>,
    grid: Grid,
    /// Set once no more rows are wanted.
    over: std::sync::atomic::AtomicBool,
}

impl Sizing {
    /// The rows that draw at `level`, packed, with the cells they span and
    /// their input rows, in input order. `None` if they reach too many tiles, or the tally
    /// is over.
    pub(crate) fn fan<'a>(
        &self,
        level: usize,
        rows: impl Iterator<Item = (&'a [u8], [i64; 4], u64)>,
    ) -> Option<FannedRows> {
        if self.over.load(Ordering::Relaxed) {
            return None;
        }
        let plane = FilePlane { grid: self.grid };
        let zoom = self.zooms[level];
        let rows = rows.map(|(bytes, cells, row)| {
            let bbox = RowBox::of_packed(bytes, plane.cells_box(cells), (plane, zoom));
            (bbox.expect("pass 2 packed it"), row)
        });
        FannedRows::of(rows, zoom, &self.options)
    }
}

/// What one thread has followed so far.
struct Sized {
    predict: valve_predict::Scan,
    /// Per level, its rows and their union.
    rows: Vec<(usize, Option<TileBounds>)>,
}

impl Sized {
    /// Whether the state and the tile counts are within `room` bytes.
    fn fits(&self, room: u64) -> bool {
        let held = self.predict.resident_bytes() + self.predict.count_bytes();
        !self.predict.outgrew() && held <= room
    }

    fn add(&mut self, j: usize, fanned: &FannedRows, by: &Sizing) {
        self.predict.add(j, fanned, by.zooms[j], &by.options);
        let (count, bounds) = &mut self.rows[j];
        *count += fanned.len();
        fanned.advertise(bounds);
    }
}

struct Running {
    by: Arc<Sizing>,
    /// Level `j`'s rows go to thread `j % len`. Empty once pass 2 is over.
    queues: Vec<Sender<Vec<(usize, FannedRows)>>>,
    /// What each followed; `None` if it outgrew its room.
    sized: Vec<JoinHandle<Option<Sized>>>,
}

/// What the threads followed, once their queues are gone; `None` if one outgrew
/// its room. A thread's panic goes on here.
fn join(sized: Vec<JoinHandle<Option<Sized>>>) -> Option<Vec<Sized>> {
    let joined: Vec<_> = (sized.into_iter())
        .map(|thread| thread.join().unwrap_or_else(|panic| resume_unwind(panic)))
        .collect();
    joined.into_iter().collect()
}

#[cfg(test)]
thread_local! {
    /// Scans taken in pass 2 that this thread's exports used (test counter, #922).
    pub(in crate::overview) static TALLIED_SCANS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// What [`ScanTally::room`] says on this thread, if set.
    pub(in crate::overview) static ROOM: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) };
}

/// Every test that takes its scan in pass 2 checks it against the file's.
#[cfg(test)]
pub(super) fn assert_same_as_file(
    (scans, predict): (&[LevelScan], &valve_predict::Scan),
    reader: &OverviewFile,
    plane: FilePlane,
    options: &ExportOptions,
) {
    let mut of_file = valve_predict::Scan::new(reader.num_levels());
    of_file.keep_rows(u64::MAX / 2);
    let band = BandRead {
        file: reader,
        budget: MemoryBudget::with_available(None),
        profile: options.profile,
    };
    let read = scan_all_levels(
        reader,
        band,
        plane,
        options,
        &ExportTimers::default(),
        None,
        Some(&mut of_file),
        &crate::diagnostics::Diagnostics::silent(),
    )
    .unwrap();
    assert_eq!(scans, read);
    assert!(predict.same_state(&of_file));
    TALLIED_SCANS.with(|n| n.set(n.get() + 1));
}

/// See the module documentation.
pub(crate) struct ScanTally {
    options: ExportOptions,
    /// `None` before pass 2, and after a reason to leave the scan to the file.
    running: Option<Running>,
}

impl ScanTally {
    /// For an export under `options`, unless its scan is better read back:
    /// `bounded` has no memory for this beside pass 2, and only the valve
    /// predictor needs what this gathers.
    pub(crate) fn of(options: &ExportOptions, profile: MemoryProfile) -> Option<Self> {
        (profile != MemoryProfile::Bounded && !options.variable_depth && valve_predicts(options))
            .then(|| Self {
                options: options.clone(),
                running: None,
            })
    }

    /// The bytes a tally may hold when `free` are.
    pub(crate) fn room(free: u64) -> u64 {
        #[cfg(test)]
        if let Some(room) = ROOM.with(std::cell::Cell::get) {
            return room;
        }
        TALLY_BYTES.min(free / 8)
    }

    /// Start on the levels of `meta`, holding up to `room` bytes.
    pub(in crate::overview) fn begin(&mut self, meta: &LevelsMeta, room: u64) {
        let levels = meta.levels.len();
        // The export says what is wrong with the levels.
        let Ok(zooms) = resolve_level_zooms(meta, levels) else {
            return;
        };
        let by = Arc::new(Sizing {
            options: self.options.clone(),
            zooms,
            grid: meta.grid(),
            over: Default::default(),
        });
        let threads = levels.min(TALLY_THREADS);
        let share = room / threads as u64;
        let queue = (room / (TALLY_BYTES / TALLY_QUEUE as u64)).max(1) as usize;
        let (mut queues, mut sized) = (Vec::new(), Vec::new());
        for t in 0..threads {
            let mut predict = valve_predict::Scan::new(levels);
            predict.set_room(share / 2);
            predict.keep_rows(share / 4);
            let mut state = Sized {
                predict,
                rows: vec![(0, None); levels],
            };
            let by = Arc::clone(&by);
            let (tx, rx) = crossbeam_channel::bounded::<Vec<(usize, FannedRows)>>(queue);
            // Ends when `tx` is gone, whatever ended the run.
            let follow = move || {
                for (j, rows) in rx.iter().flatten() {
                    state.add(j, &rows, &by);
                    if !state.fits(share / 2) {
                        return None;
                    }
                }
                Some(state)
            };
            let thread = std::thread::Builder::new().name(format!("tylertoo-tally-{t}"));
            // Without the threads, the export reads the file.
            let Ok(thread) = thread.spawn(follow) else {
                return;
            };
            queues.push(tx);
            sized.push(thread);
        }
        self.running = Some(Running { by, queues, sized });
    }

    /// What [`Self::add`] takes its rows from; `None` if it takes none.
    pub(crate) fn sizing(&self) -> Option<Arc<Sizing>> {
        self.running.as_ref().map(|r| Arc::clone(&r.by))
    }

    /// The next batch's rows, in input order. `None`, or a thread that is
    /// gone, leaves the scan to the file.
    pub(crate) fn add(&mut self, rows: Option<DrawnRows>) {
        let Some(running) = &self.running else {
            return;
        };
        let Some(rows) = rows else {
            return self.stop();
        };
        let threads = running.queues.len();
        let mut shares: Vec<Vec<_>> = (0..threads).map(|_| Vec::new()).collect();
        for (j, rows) in rows.into_iter().enumerate() {
            shares[j % threads].push((j, rows));
        }
        let sent = running
            .queues
            .iter()
            .zip(shares)
            .all(|(tx, share)| tx.send(share).is_ok());
        if !sent {
            self.stop();
        }
    }

    fn stop(&mut self) {
        if let Some(Running { by, queues, sized }) = self.running.take() {
            by.over.store(true, Ordering::Relaxed);
            drop(queues);
            join(sized);
        }
    }

    /// Pass 2 is over.
    pub(crate) fn finish(&mut self) {
        if let Some(running) = &mut self.running {
            running.queues.clear();
        }
    }

    /// The scan of `reader`, whose levels are at `zooms`, in place of
    /// [`scan_all_levels`]; `None` if the file must be read. `room` is what
    /// that scan's state could hold.
    pub(super) fn into_scan(
        self,
        reader: &OverviewFile,
        (options, zooms): (&ExportOptions, &[u8]),
        plane: FilePlane,
        room: u64,
    ) -> Option<(Vec<LevelScan>, valve_predict::Scan)> {
        let Running { by, sized, .. } = self.running?;
        let sized = join(sized)?;
        let rows: Vec<_> = (0..by.zooms.len())
            .map(|j| sized[j % sized.len()].rows[j])
            .collect();
        let scans = sized.into_iter().map(|s| s.predict).collect();
        let mut predict = valve_predict::Scan::of_levels(scans)?;
        // The file leaves out the levels that draw nothing.
        let drawn = |j: usize| rows[j].0 > 0;
        predict.retain_levels(drawn);
        let of_file: Vec<(u8, u64)> = (zooms.iter().copied())
            .zip(reader.meta().levels.iter().map(|l| l.features))
            .collect();
        let (of_tally, scans): (Vec<_>, Vec<_>) = (rows.iter().zip(&by.zooms))
            .filter(|((count, _), _)| *count > 0)
            .map(|(&(feature_count, bounds), &zoom)| {
                let scan = LevelScan {
                    feature_count,
                    bounds: bounds.map(|b| plane.lnglat_bounds(&b)),
                    tile_counts: BTreeMap::new(),
                };
                ((zoom, feature_count as u64), scan)
            })
            .unzip();
        // What decides the tiles a box is in, and what they hold.
        let of = |o: &ExportOptions| (o.tile_buffer, o.extent, o.size_valve);
        let same = of(options) == of(&by.options) && by.grid == plane.grid && of_tally == of_file;
        if !same || predict.outgrew() || predict.resident_bytes() > room {
            log::info!("[export] pass 2's scan is not this file's; reading it");
            return None;
        }
        Some((scans, predict))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Many tiles of few rows have no state but their counts.
    #[test]
    fn a_tallys_room_covers_the_tile_counts() {
        let by = Sizing {
            options: ExportOptions::default(),
            zooms: vec![6],
            grid: plane::lonlat::plane().grid,
            over: Default::default(),
        };
        let points = (0..1_000).map(|i| {
            let (x, y) = (f64::from(i % 50) * 7.0, f64::from(i / 50) * 7.0);
            let at = plane::lonlat::boxed(x - 170.0, y - 70.0, x - 170.0, y - 70.0);
            (at.into(), i as u64)
        });
        let rows = FannedRows::of(points, 6, &by.options).unwrap();
        let mut state = Sized {
            predict: valve_predict::Scan::new(1),
            rows: vec![(0, None)],
        };
        state.add(0, &rows, &by);
        assert_eq!(state.predict.resident_bytes(), 0);
        assert!(state.fits(1 << 20) && !state.fits(8 << 10));
    }

    #[test]
    #[should_panic(expected = "the tally broke")]
    fn a_tally_threads_panic_reaches_the_run() {
        let broken = std::thread::spawn(|| -> Option<Sized> { panic!("the tally broke") });
        join(vec![std::thread::spawn(|| None), broken]);
    }
}
