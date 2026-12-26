//! #922: the export scan, taken while pass 2 draws the rows.
//!
//! Pass 2 knows each level's box of a row when it packs the geometry, and it
//! emits the rows in input order, which is all the scan reads the overview
//! back for. A `tiles` run hands [`ScanTally`] to its convert and then to its
//! export. The scan it makes is the file's own; where it may not be, the
//! export reads the file.

use std::sync::Arc;

use crossbeam_channel::Receiver;

use super::*;
use crate::overview::levels::LevelsMeta;
use crate::overview::writer::{catch_encode_panic, recv_in_pool};
use crate::world::Grid;

/// Level rows sized at once. As many may wait while they are, at 48 bytes.
const TALLY_ROWS: usize = 2 * valve_predict::FLUSH_ROWS;

/// The most the predictor's state may hold beside pass 2: ten times what NZ's
/// parcels need.
const TALLY_BYTES: u64 = 128 << 20;

/// Rows a level draws, in input order: their boxes and input rows.
#[derive(Default)]
pub(crate) struct DrawnRows {
    boxes: Vec<Option<TileBounds>>,
    input: Vec<u64>,
}

impl DrawnRows {
    /// Input row `row`, which spans `cells` of `grid`.
    pub(crate) fn push(&mut self, grid: Grid, cells: [i64; 4], row: u64) {
        self.boxes.push(Some(FilePlane { grid }.cells_box(cells)));
        self.input.push(row);
    }
}

/// What the rows are sized with.
struct Sizing {
    options: ExportOptions,
    zooms: Vec<u8>,
    grid: Grid,
}

/// What is sized so far, per level.
struct Sized {
    predict: valve_predict::Scan,
    rows: Vec<(usize, Option<TileBounds>)>,
}

impl Sized {
    fn add(&mut self, rows: &[DrawnRows], by: &Sizing) {
        for (j, rows) in rows.iter().enumerate().filter(|(_, r)| !r.boxes.is_empty()) {
            let (zooms, opts) = (&by.zooms, &by.options);
            self.predict.batch(j, &rows.boxes, &rows.input, zooms, opts);
            let (count, bounds) = &mut self.rows[j];
            *count += rows.boxes.len();
            if let (Some(b), _) = size_bboxes(&rows.boxes, zooms[j], opts, false) {
                match bounds {
                    Some(acc) => acc.expand(&b),
                    None => *bounds = Some(b),
                }
            }
        }
        self.predict.flush(&by.zooms, &by.options);
    }
}

struct Running {
    by: Arc<Sizing>,
    waiting: Vec<DrawnRows>,
    waiting_rows: usize,
    /// The state, in the hands of the task that adds to it.
    sized: Receiver<Result<Sized, String>>,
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
        let mut predict = valve_predict::Scan::new(levels);
        predict.set_room(room);
        predict.keep_rows(KEPT_SAMPLE_BYTES.min(room / 2));
        let (tx, sized) = crossbeam_channel::bounded(1);
        let start = Sized {
            predict,
            rows: vec![(0, None); levels],
        };
        // Its receiver is just above, and it has room for one.
        let _ = tx.send(Ok(start));
        self.running = Some(Running {
            by: Arc::new(Sizing {
                options: self.options.clone(),
                zooms,
                grid: meta.grid(),
            }),
            waiting: no_rows(levels),
            waiting_rows: 0,
            sized,
        });
    }

    /// Whether to gather rows for [`Self::add`].
    pub(crate) fn is_running(&self) -> bool {
        self.running.is_some()
    }

    /// The next rows, by level, in input order.
    pub(crate) fn add(&mut self, rows: Vec<DrawnRows>) {
        let Some(running) = &mut self.running else {
            return;
        };
        for (waiting, mut rows) in running.waiting.iter_mut().zip(rows) {
            running.waiting_rows += rows.boxes.len();
            waiting.boxes.append(&mut rows.boxes);
            waiting.input.append(&mut rows.input);
        }
        if running.waiting_rows >= TALLY_ROWS && !running.size() {
            self.running = None;
        }
    }

    /// Size what waits. Pass 2 is over.
    pub(crate) fn finish(&mut self) {
        if !self.running.as_mut().is_some_and(Running::size) {
            self.running = None;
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
        let Sized { mut predict, rows } = recv_in_pool(&sized).ok()?.ok()?;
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

fn no_rows(levels: usize) -> Vec<DrawnRows> {
    (0..levels).map(|_| DrawnRows::default()).collect()
}

impl Running {
    /// Size the waiting rows on the pool, once those before them are. False
    /// if the state is lost, or outgrew its room.
    fn size(&mut self) -> bool {
        let Ok(Ok(mut sized)) = recv_in_pool(&self.sized) else {
            return false;
        };
        if sized.predict.outgrew() {
            return false;
        }
        let rows = std::mem::replace(&mut self.waiting, no_rows(self.by.zooms.len()));
        self.waiting_rows = 0;
        let by = Arc::clone(&self.by);
        let (tx, rx) = crossbeam_channel::bounded(1);
        self.sized = rx;
        rayon::spawn(move || {
            let done = catch_encode_panic("scan tally", move || {
                sized.add(&rows, &by);
                sized
            });
            // Gone: the run failed, and its error is the one reported.
            let _ = tx.send(done);
        });
        true
    }
}
