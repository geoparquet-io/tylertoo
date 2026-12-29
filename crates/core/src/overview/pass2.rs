//! Pass 2 of a conversion to a feature-once file (#840): one read of the
//! input, in order. Each row is folded to every level it draws at, packed on
//! the grid, and handed once to [`LevelsWriter`].

use std::ops::Range;
use std::sync::Arc;
use std::time::{Duration, Instant};

use arrow_array::builder::BinaryBuilder;
use arrow_array::cast::AsArray;
use arrow_array::types::UInt64Type;
use arrow_array::{ArrayRef, BinaryArray, RecordBatch, UInt32Array};
use arrow_schema::{Field, Schema, SchemaRef};
use geo::{Coord, Geometry};

use super::cluster::ClusterTable;
use super::coalesce::COALESCED_COUNT_COLUMN;
use super::convert::{
    apply_cluster_columns, coalesced_count_column, count_vertices, take_chain_geometry,
    with_member, ConvertError,
};
use super::entry::{Draw, RowLevels};
use super::export::{DrawnRows, ScanTally, Sizing};
use super::junction::JunctionNodes;
use super::level::{Crs, MemoryProfile};
use super::levels::writer::{LevelsBatch, LevelsWriter, RowShaper, ShapedRows};
use super::pipe::{for_each_window, scoped_pipe, split_in_flight};
use super::read::ReadFlow;
use super::simplify::{
    carrier_square, simplify_cascade_pinned, CascadeFold, CascadeStep, FoldStep, Simplified,
    SimplifyOptions,
};
use super::stream::{decode_selected_geometries, Pass2Timers, StreamRead};
use crate::diagnostics::{Diagnostic, Diagnostics};
use crate::owner_map::{owner_map, owner_map_into};
use crate::world::{from_metres, Grid};

/// How one emitted level draws its rows.
pub(super) struct RowLevel<'a> {
    pub(super) gsd_m: f64,
    pub(super) zoom: Option<u8>,
    /// The zoom its tiles get; `None` for one this run does not export.
    pub(super) exported_zoom: Option<u8>,
    /// The canonical level: rows as they are.
    pub(super) verbatim: bool,
    /// The fine-to-coarse steps ending at this level (#218): its own alone
    /// when each level simplifies the canonical geometry by itself.
    pub(super) chain: &'a [CascadeStep],
    /// `None` at the canonical level, and without clustering.
    pub(super) clusters: Option<&'a ClusterTable>,
}

/// The columns clustering changes per level.
pub(super) struct ClusterColumns<'a> {
    /// The source schema, then `point_count` and the category counts.
    pub(super) schema: Schema,
    pub(super) accumulated: &'a [usize],
    pub(super) category: Option<usize>,
}

/// What pass 2 needs to draw any row.
pub(super) struct RowPass<'a> {
    pub(super) diagnostics: &'a Diagnostics,
    /// The source columns, under the names the file gives them.
    pub(super) schema: SchemaRef,
    pub(super) geom_idx: usize,
    pub(super) crs: Crs,
    pub(super) grid: Grid,
    pub(super) simplify: &'a SimplifyOptions,
    /// #802: the dataset's junction pins.
    pub(super) pins: Option<&'a JunctionNodes>,
    pub(super) rows: RowLevels<'a>,
    /// Parallel to `rows.emitted`.
    pub(super) levels: Vec<RowLevel<'a>>,
    pub(super) clustering: Option<ClusterColumns<'a>>,
    /// Whether lines were coalesced, and `coalesced_count` is written.
    pub(super) coalesced: bool,
    /// Whether a zoom ceiling cut levels: a row the kept ones do not draw is
    /// not written.
    pub(super) partial: bool,
}

/// Where a geometry lies in [`Drawn::packed`], its vertices, and the cells it
/// spans, inclusive.
type Packed = (Range<usize>, usize, [i64; 4]);

/// The rows that a batch adds to the file, the vertices drawn at each level,
/// and the rows drawn at each, if they are asked for and few enough.
type Processed = (ShapedRows, Vec<usize>, Option<DrawnRows>);

/// Most input rows that one task decodes and draws.
const DRAW_ROWS: usize = 256;

/// The rows a task draws of a batch of `rows` on `threads`. A small batch may
/// be all there is, or few rows of many vertices, so it is split for the pool.
fn draw_rows_a_task(rows: usize, threads: usize) -> usize {
    if rows >= 32 * DRAW_ROWS {
        DRAW_ROWS
    } else {
        (rows / (4 * threads)).clamp(1, DRAW_ROWS)
    }
}

/// What one row draws.
struct Drawn {
    packed: Vec<u8>,
    /// Per level; levels that draw the same geometry share it.
    levels: Vec<Packed>,
    /// The cells it spans, inclusive.
    extent: Option<[i64; 4]>,
    /// Whether the row's own geometry is a polygon.
    polygon: bool,
    /// Cascade steps that changed nothing, and all of them.
    steps: (u64, u64),
}

impl RowPass<'_> {
    /// The level attributes of the file, in the order [`Self::attributes`]
    /// gives their values.
    pub(super) fn attribute_fields(&self) -> Vec<Field> {
        let mut fields = Vec::new();
        if let Some(c) = &self.clustering {
            fields.extend(self.cluster_columns(c).map(|i| c.schema.field(i).clone()));
        }
        if self.coalesced {
            fields.push(Field::new(
                COALESCED_COUNT_COLUMN,
                arrow_schema::DataType::Int32,
                false,
            ));
        }
        fields
    }

    /// The columns of `c.schema` that differ between levels.
    fn cluster_columns<'c>(&self, c: &'c ClusterColumns<'_>) -> impl Iterator<Item = usize> + 'c {
        let source = self.schema.fields().len();
        (0..c.schema.fields().len()).filter(move |i| *i >= source || c.accumulated.contains(i))
    }

    /// Per attribute, its values at each level for `rows`, which are the
    /// input's `globals`.
    fn attributes(
        &self,
        rows: &RecordBatch,
        globals: &[usize],
    ) -> Result<Vec<Vec<ArrayRef>>, ConvertError> {
        let mut attributes = Vec::new();
        if let Some(c) = &self.clustering {
            let per_level = owner_map(&self.levels, |level| {
                apply_cluster_columns(
                    rows.clone(),
                    &c.schema,
                    globals,
                    level.clusters,
                    (c.accumulated, c.category),
                )
            });
            let per_level: Vec<RecordBatch> = per_level.into_iter().collect::<Result<_, _>>()?;
            attributes.extend(
                self.cluster_columns(c)
                    .map(|i| per_level.iter().map(|b| b.column(i).clone()).collect()),
            );
        }
        if self.coalesced {
            attributes.push(
                self.rows
                    .chains
                    .iter()
                    .map(|chains| coalesced_count_column(globals, chains.as_ref()))
                    .collect(),
            );
        }
        Ok(attributes)
    }

    /// Input row `g` at every level. `canonical` is its geometry, which only
    /// a row that draws nothing but chains can lack.
    fn draw(&self, g: usize, canonical: Option<&Arc<Geometry<f64>>>) -> Drawn {
        let own = || canonical.expect("a row that draws itself was decoded");
        let mut out = Drawn {
            packed: Vec::new(),
            levels: vec![(0..0, 0, [0; 4]); self.levels.len()],
            extent: None,
            polygon: matches!(
                canonical.map(|g| g.as_ref()),
                Some(Geometry::Polygon(_) | Geometry::MultiPolygon(_))
            ),
            steps: (0, 0),
        };
        let mut fold = CascadeFold::new(self.pins);
        // Steps of the cascade taken so far.
        let mut taken = 0;
        let mut last: Option<(Arc<Geometry<f64>>, Packed)> = None;
        for (j, level) in self.levels.iter().enumerate().rev() {
            let simplified = |s: Simplified| match s {
                Simplified::Keep(s) => Some(Arc::new(s)),
                Simplified::Dropped => None,
            };
            let geom = match self.rows.draw(g, j) {
                None => None,
                Some(Draw::Chain) => self.rows.chains[j]
                    .as_ref()
                    .and_then(|chains| take_chain_geometry(chains, g))
                    .map(Arc::new),
                Some(Draw::Square) => carrier_square(own(), level.gsd_m, level.zoom).map(Arc::new),
                Some(Draw::Fold) if level.verbatim => Some(Arc::clone(own())),
                Some(Draw::Fold) if !self.simplify.cascade => simplified(simplify_cascade_pinned(
                    own(),
                    level.chain,
                    self.simplify,
                    self.diagnostics,
                    self.pins,
                )),
                Some(Draw::Fold) => {
                    // A level's chain extends the next finer one's, so each
                    // step is taken once. The first may be long: a zoom
                    // ceiling writes none of the levels finer than it (#541).
                    let mut kept = None;
                    for step in &level.chain[taken..] {
                        kept = match fold.step(own(), step, self.simplify, self.diagnostics) {
                            FoldStep::Keep { geom, shared } => {
                                out.steps.0 += u64::from(shared);
                                out.steps.1 += 1;
                                Some(geom)
                            }
                            FoldStep::Dropped => None,
                        };
                    }
                    taken = level.chain.len();
                    kept
                }
            };
            let Some(geom) = geom else { continue };
            out.levels[j] = match &last {
                Some((same, at)) if Arc::ptr_eq(same, &geom) => at.clone(),
                _ => self.pack(&geom, &mut out),
            };
            last = Some((geom, out.levels[j].clone()));
        }
        out
    }

    /// Append `g` to a row's geometries.
    fn pack(&self, g: &Geometry<f64>, out: &mut Drawn) -> Packed {
        let start = out.packed.len();
        // As the geometry column would hold it: export draws the same parts.
        let mut span = [0; 4];
        let vertices = with_member(g, |g| {
            let to_world = |c: Coord| from_metres(c.x, c.y);
            let Some(cells) = self.grid.pack_from(&mut out.packed, g, to_world) else {
                // No vertex, so nothing to draw.
                out.packed.truncate(start);
                return 0;
            };
            debug_assert_eq!(self.grid.span(&out.packed[start..]).ok(), Some(Some(cells)));
            span = cells;
            let [x0, y0, x1, y1] = cells;
            out.extent = Some(match out.extent {
                None => cells,
                Some(e) => [e[0].min(x0), e[1].min(y0), e[2].max(x1), e[3].max(y1)],
            });
            count_vertices(g)
        });
        (start..out.packed.len(), vertices, span)
    }

    /// Count the polygons that a level draws as points (#947).
    fn record_polygons_as_points(&self, drawn: &[Drawn]) {
        let polygons: Vec<&Drawn> = drawn.iter().filter(|d| d.polygon).collect();
        for (j, level) in self.levels.iter().enumerate() {
            let Some(zoom) = level.exported_zoom.filter(|_| !level.verbatim) else {
                continue;
            };
            // Only a point has one vertex.
            let count = polygons.iter().filter(|d| d.levels[j].1 == 1).count();
            let zooms = [zoom].into();
            self.diagnostics
                .record(Diagnostic::PolygonsAsPoints { count, zooms });
        }
    }

    /// Rows `range` of `batch`, whose first row is input row `row_offset`: those
    /// that the file may hold, and what each draws.
    fn draw_rows(
        &self,
        (batch, row_offset): (&RecordBatch, usize),
        range: Range<usize>,
        timers: &Pass2Timers,
    ) -> Result<(Vec<usize>, Vec<Drawn>), ConvertError> {
        let t_decode = Instant::now();
        // Rows that draw, those that draw their own geometry, and where each
        // of the first is among the second.
        let (mut kept, mut own, mut place) = (Vec::new(), Vec::new(), Vec::new());
        for i in range {
            let mut draws = (0..self.levels.len())
                .rev()
                .filter_map(|j| self.rows.draw(row_offset + i, j))
                .peekable();
            if draws.peek().is_none() {
                continue;
            }
            kept.push(i);
            place.push(draws.any(|d| d != Draw::Chain).then(|| {
                own.push(i);
                own.len() - 1
            }));
        }
        let geoms: Vec<Arc<Geometry<f64>>> =
            decode_selected_geometries(batch, &own, (self.geom_idx, self.crs), self.diagnostics)?
                .into_iter()
                .map(Arc::new)
                .collect();
        Pass2Timers::add(&timers.decode, t_decode);

        let t_simplify = Instant::now();
        let mut drawn: Vec<Drawn> = (kept.iter().zip(&place))
            .map(|(&i, at)| self.draw(row_offset + i, at.map(|at| &geoms[at])))
            .collect();
        Pass2Timers::add(&timers.simplify, t_simplify);
        if self.partial {
            (kept, drawn) = (kept.into_iter().zip(drawn))
                .filter(|(_, d)| d.extent.is_some())
                .unzip();
        }
        Ok((kept, drawn))
    }

    /// The rows of `batch` the file may hold, with what they draw, and the
    /// vertices drawn at each level.
    fn process(
        &self,
        batch: &RecordBatch,
        row_offset: usize,
        (shaper, sizing): (&RowShaper, Option<&Sizing>),
        timers: &Pass2Timers,
    ) -> Result<Option<Processed>, ConvertError> {
        // PERF (#922): decoded where they are drawn, not on one thread. No wait
        // in here runs another job, which could be a whole other batch.
        let rows = batch.num_rows();
        let task = draw_rows_a_task(rows, rayon::current_num_threads());
        let chunks = (0..rows).step_by(task);
        let chunks = chunks.map(|at| at..rows.min(at + task)).collect();
        let (mut kept, mut drawn) = (Vec::with_capacity(rows), Vec::with_capacity(rows));
        for chunk in owner_map_into(chunks, |range| {
            self.draw_rows((batch, row_offset), range, timers)
        }) {
            let (rows, draws) = chunk?;
            kept.extend(rows);
            drawn.extend(draws);
        }
        if kept.is_empty() {
            return Ok(None);
        }
        self.record_polygons_as_points(&drawn);
        let (shared, steps) = drawn
            .iter()
            .fold((0, 0), |(s, t), d| (s + d.steps.0, t + d.steps.1));
        timers.record_cascade_steps(shared, steps);

        let t_build = Instant::now();
        // The input's columns, then the row numbers the read added.
        let source = self.schema.fields().len();
        let mut rows =
            RecordBatch::try_new(self.schema.clone(), batch.columns()[..source].to_vec())?;
        let numbers = batch.column(source).as_primitive::<UInt64Type>().values();
        let input_rows: Vec<u64> = kept.iter().map(|&i| numbers[i]).collect();
        if kept.len() < batch.num_rows() {
            let take = UInt32Array::from_iter_values(kept.iter().map(|&i| i as u32));
            rows = arrow_select::take::take_record_batch(&rows, &take)?;
        }
        let globals: Vec<usize> = kept.iter().map(|&i| row_offset + i).collect();
        let attributes = self.attributes(&rows, &globals)?;
        let levels: Vec<usize> = (0..self.levels.len()).collect();
        let (geometry, tally): (Vec<BinaryArray>, Vec<_>) = owner_map(&levels, |&j| {
            let bytes = drawn.iter().map(|d| d.levels[j].0.len()).sum();
            let mut b = BinaryBuilder::with_capacity(drawn.len(), bytes);
            for d in &drawn {
                b.append_value(&d.packed[d.levels[j].0.clone()]);
            }
            let rows = (drawn.iter().zip(&input_rows))
                .filter(|(d, _)| !d.levels[j].0.is_empty())
                .map(|(d, &row)| (&d.packed[d.levels[j].0.clone()], d.levels[j].2, row));
            (b.finish(), sizing.and_then(|s| s.fan(j, rows)))
        })
        .into_iter()
        .unzip();
        let vertices = (0..self.levels.len())
            .map(|j| drawn.iter().map(|d| d.levels[j].1).sum())
            .collect();
        let out = shaper.shape(LevelsBatch {
            rows,
            input_rows,
            geometry,
            attributes,
            extents: drawn.iter().map(|d| d.extent).collect(),
        })?;
        Pass2Timers::add(&timers.build, t_build);
        Ok(Some((out, vertices, tally.into_iter().collect())))
    }

    /// Read the input once, in order, and write every row that draws.
    /// Returns the vertices drawn at each level.
    pub(super) fn run(
        &self,
        writer: &mut LevelsWriter,
        read: StreamRead<'_>,
        mut tally: Option<&mut ScanTally>,
        timers: &Pass2Timers,
    ) -> Result<Vec<usize>, ConvertError> {
        let sizing = tally.as_ref().and_then(|t| t.sizing());
        let (read_depth, _) = split_in_flight(read.in_flight);
        let rolling = read.read_tuning.profile != MemoryProfile::Bounded;
        let shaper = writer.shaper();
        let mut vertices = vec![0; self.levels.len()];
        let mut last_progress = Instant::now();
        scoped_pipe(
            read_depth,
            |tx| {
                read.source.read_with_input_rows(
                    read.row_groups,
                    read.read_tuning,
                    &mut |batch, offset, waited: Duration| {
                        Pass2Timers::add_dur(&timers.read, waited);
                        // Gone: the consumer failed, and its error is the one
                        // reported.
                        Ok(match tx.send((batch, offset)) {
                            Ok(()) => ReadFlow::Continue,
                            Err(_) => ReadFlow::Stop,
                        })
                    },
                )
            },
            |rx| -> Result<(), ConvertError> {
                let stats = for_each_window(
                    &rx,
                    (read.window, rolling),
                    |(batch, offset): &(RecordBatch, usize)| {
                        self.process(batch, *offset, (&shaper, sizing.as_deref()), timers)
                    },
                    |(batch, offset), out| {
                        if let Some((rows, drawn, boxes)) = out {
                            if let Some(tally) = tally.as_deref_mut() {
                                tally.add(boxes);
                            }
                            for (total, n) in vertices.iter_mut().zip(drawn) {
                                *total += n;
                            }
                            let t = Instant::now();
                            writer.write(rows)?;
                            Pass2Timers::add(&timers.writer_busy, t);
                        }
                        // Heartbeat (#242): a planet-scale read takes hours.
                        if last_progress.elapsed().as_secs() >= 10 {
                            last_progress = Instant::now();
                            log::info!(
                                "[convert] pass 2: {} input row(s) processed",
                                offset + batch.num_rows()
                            );
                        }
                        Ok(ReadFlow::Continue)
                    },
                )?;
                timers.record_windows(stats);
                Ok(())
            },
        )?;
        if let Some(tally) = tally {
            tally.finish();
        }
        self.diagnostics
            .log_total(|event| matches!(event, Diagnostic::PolygonsAsPoints { .. }));
        Ok(vertices)
    }
}

#[cfg(test)]
mod tests {
    use super::draw_rows_a_task;

    /// #922: a small batch still has work for every thread.
    #[test]
    fn a_small_batch_is_split_for_the_pool() {
        assert_eq!(draw_rows_a_task(8_192, 64), 256);
        assert_eq!(draw_rows_a_task(1_024, 64), 4);
        assert_eq!(draw_rows_a_task(200, 64), 1);
        assert_eq!(draw_rows_a_task(8_000, 1), 256);
    }
}
