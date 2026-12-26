//! #922: the export scan, taken while pass 2 draws the rows.
//!
//! Pass 2 knows each level's box of a row when it packs the geometry, and it
//! emits the rows in input order, which is all the scan reads the overview
//! back for. A `tiles` run hands [`ScanTally`] to its convert and then to its
//! export. The scan it makes is the file's own; where it may not be, the
//! export reads the file.

use std::sync::Arc;
use std::thread::JoinHandle;

use crossbeam_channel::Sender;

use super::valve_predict::FannedRows;
use super::*;
use crate::overview::levels::LevelsMeta;
use crate::world::Grid;

/// The most the predictor's state may hold beside pass 2: ten times what NZ's
/// parcels need.
const TALLY_BYTES: u64 = 128 << 20;

/// Threads that follow the rows, a share of the levels each. A tile's state
/// follows its members in input order, so a level cannot be split; on NZ's
/// parcels all the levels are a core-second, beside a pass of two. PERF: not
/// the pool's, where a wait runs another batch's work, and the rows after it
/// wait for that.
const TALLY_THREADS: usize = 4;

/// Batches that may wait for one of those threads: 2.5 MB each on NZ.
const TALLY_QUEUE: usize = 8;

/// A batch's rows by level, coarse to fine.
pub(crate) type DrawnRows = Vec<FannedRows>;

/// What the rows are sized with.
pub(crate) struct Sizing {
    options: ExportOptions,
    zooms: Vec<u8>,
    grid: Grid,
}

impl Sizing {
    /// The rows that draw at `level`, as the cells they span and their input
    /// rows, in input order. `None` if they reach too many tiles.
    pub(crate) fn fan(
        &self,
        level: usize,
        rows: impl Iterator<Item = ([i64; 4], u64)>,
    ) -> Option<FannedRows> {
        let plane = FilePlane { grid: self.grid };
        let rows = rows.map(|(cells, row)| (plane.cells_box(cells), row));
        FannedRows::of(rows, self.zooms[level], &self.options)
    }
}

/// What one thread has followed so far.
struct Sized {
    predict: valve_predict::Scan,
    /// Per level, its rows and their union.
    rows: Vec<(usize, Option<TileBounds>)>,
}

impl Sized {
    fn add(&mut self, j: usize, fanned: &FannedRows, by: &Sizing) {
        self.predict.add(j, fanned, by.zooms[j], &by.options);
        let (count, bounds) = &mut self.rows[j];
        *count += fanned.len();
        if let Some(b) = fanned.bounds() {
            match bounds {
                Some(acc) => acc.expand(&b),
                None => *bounds = Some(b),
            }
        }
    }
}

struct Running {
    by: Arc<Sizing>,
    /// Level `j`'s rows go to thread `j % len`. Empty once pass 2 is over.
    queues: Vec<Sender<Vec<(usize, FannedRows)>>>,
    /// What each followed; `None` if it outgrew its room.
    sized: Vec<JoinHandle<Option<Sized>>>,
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

    /// The bytes the state may hold when `room` is free.
    pub(crate) fn state_bytes(room: u64) -> u64 {
        TALLY_BYTES.min(room / 16)
    }

    /// Start on the levels of `meta`, whose state may hold `room` bytes.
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
        });
        let threads = levels.min(TALLY_THREADS);
        let share = room / threads as u64;
        let (mut queues, mut sized) = (Vec::new(), Vec::new());
        for t in 0..threads {
            let mut predict = valve_predict::Scan::new(levels);
            predict.set_room(share);
            predict.keep_rows(KEPT_SAMPLE_BYTES / threads as u64);
            let mut state = Sized {
                predict,
                rows: vec![(0, None); levels],
            };
            let by = Arc::clone(&by);
            let (tx, rx) = crossbeam_channel::bounded::<Vec<(usize, FannedRows)>>(TALLY_QUEUE);
            // Ends when `tx` is gone, whatever ended the run.
            let follow = move || {
                for (j, rows) in rx.iter().flatten() {
                    state.add(j, &rows, &by);
                    if state.predict.outgrew() {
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
            self.running = None;
            return;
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
            self.running = None;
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
        let sized: Vec<Sized> = (sized.into_iter())
            .map(|thread| thread.join().ok().flatten())
            .collect::<Option<_>>()?;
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
