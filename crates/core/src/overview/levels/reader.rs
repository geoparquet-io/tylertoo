//! Reads one level of a feature-once file, in input order.

use std::collections::VecDeque;
use std::fs::File;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use arrow_array::cast::AsArray;
use arrow_array::types::UInt64Type;
use arrow_array::{Array, BooleanArray, RecordBatch};
use arrow_schema::{ArrowError, DataType, Field, Schema, SchemaRef};
use tylertoo_io::{ReaderMetadata, Statistics};

use super::super::convert::ConvertError;
use super::super::read::{read_in_order_capped, ReadFlow, ReadTuning};
use super::super::reader::ReaderError;
use super::super::writer::is_covering_column;
use super::{is_own_column, overviews_json, own, Footer, Group, LevelsMeta, LEVELS_COLUMN};
use crate::input::{InputError, InputSource};
use crate::input_set::{ConvertSource, RowGroupSelection};
use crate::resolved_schema::ResolvedSchema;

/// An open feature-once file, of either layout.
#[derive(Debug)]
pub(in crate::overview) struct LevelsReader {
    resolved: ResolvedSchema,
    metadata: ReaderMetadata,
    footer: Footer,
    schema: SchemaRef,
    /// The file column behind each field of [`Self::schema`].
    roots: Vec<usize>,
    /// Per level, the file with that level's children alone.
    views: Vec<ConvertSource>,
}

impl LevelsReader {
    /// Open `path` and check its footer; no page is read.
    ///
    /// # Errors
    ///
    /// The file cannot be opened, is no overview, is of an older format, or
    /// its footer contradicts itself.
    pub(in crate::overview) fn open(path: &Path) -> Result<Self, ReaderError> {
        let shown = || path.display().to_string();
        let file = File::open(path).map_err(|error| ReaderError::Open {
            path: shown(),
            error,
        })?;
        let footer_error = |error| ReaderError::Footer {
            path: shown(),
            error,
        };
        let metadata = tylertoo_io::open_parquet(file)
            .map_err(footer_error)?
            .reader_metadata()
            .clone();
        let wrong = |e: String| ReaderError::Conformance(format!("{}: {e}", shown()));
        let json = overviews_json(metadata.metadata())
            .ok_or_else(|| ReaderError::MissingOverviewsKey { path: shown() })?;
        let footer = Footer::parse(json, metadata.schema(), metadata.metadata())
            .map_err(|e| wrong(e.to_string()))?;
        let resolved = ResolvedSchema::from_parquet(metadata.schema(), metadata.metadata())
            .map_err(|e| wrong(e.to_string()))?;
        let (schema, roots) = published(&footer, &resolved);
        let views = (0..footer.meta.levels.len())
            .map(|level| view(path, &footer, &metadata, level))
            .collect::<crate::Result<_>>()
            .map_err(|e| wrong(e.to_string()))?;
        Ok(Self {
            resolved,
            metadata,
            footer,
            schema,
            roots,
            views,
        })
    }

    pub(in crate::overview) fn meta(&self) -> &LevelsMeta {
        &self.footer.meta
    }

    /// The file's own descriptor: its renames, and whether it is a subset.
    pub(in crate::overview) fn resolved_schema(&self) -> &ResolvedSchema {
        &self.resolved
    }

    /// The columns of a level, the same for every one: the properties under
    /// their published names, then [`INPUT_ROW_COLUMN`] and
    /// [`LEVELS_COLUMN`], here the level's packed geometry.
    pub(in crate::overview) fn schema(&self) -> &SchemaRef {
        &self.schema
    }

    /// The file columns a read of `projection` (into [`Self::schema`])
    /// decodes, for pricing it on [`Self::source`].
    pub(in crate::overview) fn file_columns(&self, projection: &[usize]) -> Vec<usize> {
        let mut roots: Vec<usize> = projection.iter().map(|&i| self.roots[i]).collect();
        roots.extend([self.footer.input_row, self.footer.levels]);
        roots.sort_unstable();
        roots.dedup();
        roots
    }

    /// The file as level `level` reads it: of each per-level column, only
    /// that level's child exists, so its sizes are what a read costs.
    pub(in crate::overview) fn source(&self, level: usize) -> &ConvertSource {
        &self.views[level]
    }

    /// The row groups holding rows of level `level`, in the order
    /// [`Self::read_level`] needs. `cells`, inclusive boxes on the grid, keeps
    /// those that may touch one of them.
    pub(in crate::overview) fn row_groups(
        &self,
        level: usize,
        cells: Option<&[[i64; 4]]>,
    ) -> Vec<usize> {
        let index = i64::from(self.footer.meta.levels[level].index);
        let touches = |g: &Group| match (cells, g.extent) {
            (Some(boxes), Some(e)) => boxes
                .iter()
                .any(|b| b[0] <= e[2] && e[0] <= b[2] && b[1] <= e[3] && e[1] <= b[3]),
            _ => true,
        };
        let mut found: Vec<(u64, usize)> = self
            .footer
            .groups
            .iter()
            .enumerate()
            .filter_map(|(i, g)| g.as_ref().map(|g| (i, g)))
            .filter(|(_, g)| g.levels.0 <= index && touches(g))
            .map(|(i, g)| (g.rows.0, i))
            .collect();
        found.sort_unstable();
        found.into_iter().map(|(_, i)| i).collect()
    }

    /// The one value an integer per-level attribute holds wherever a row
    /// draws, from statistics alone; `None` when it varies or they do not
    /// say. A counter that is 1 everywhere is not worth publishing.
    pub(in crate::overview) fn attribute_constant(&self, name: &str) -> Option<i64> {
        let (root, _) = self.footer.attributes.iter().find(|(_, n)| n == name)?;
        let metadata = self.metadata.metadata();
        let descr = metadata.file_metadata().schema_descr();
        let mut range: Option<(i64, i64)> = None;
        for group in metadata.row_groups() {
            for leaf in (0..descr.num_columns()).filter(|&l| descr.get_column_root_idx(l) == *root)
            {
                let stats = group.column(leaf).statistics()?;
                if stats.null_count_opt() == Some(group.num_rows().max(0) as u64) {
                    continue;
                }
                let (lo, hi) = match stats {
                    Statistics::Int32(s) => (i64::from(*s.min_opt()?), i64::from(*s.max_opt()?)),
                    Statistics::Int64(s) => (*s.min_opt()?, *s.max_opt()?),
                    _ => return None,
                };
                range = Some(range.map_or((lo, hi), |(a, b)| (a.min(lo), b.max(hi))));
            }
        }
        let (lo, hi) = range?;
        (lo == hi).then_some(lo)
    }

    /// Read what level `level` draws from `row_groups`
    /// ([`Self::row_groups`]): every row whose geometry there is not empty,
    /// by ascending `input_row`, with the columns `projection` lists of
    /// [`Self::schema`], in its order. [`INPUT_ROW_COLUMN`] and
    /// [`LEVELS_COLUMN`] are always there, last.
    ///
    /// The product stores a level in several groups whose input rows
    /// interleave: they are read by their first input row and merged, holding
    /// about one decoded row group per entry level. The working file's groups
    /// follow one another, so its rows pass through.
    ///
    /// # Errors
    ///
    /// A read error, rows out of the order the footer promises, or
    /// `on_batch`'s own.
    pub(in crate::overview) fn read_level(
        &self,
        level: usize,
        row_groups: &[usize],
        projection: &[usize],
        (tuning, max_depth): (ReadTuning, Option<usize>),
        mut on_batch: impl FnMut(RecordBatch, Duration) -> Result<ReadFlow, ConvertError>,
    ) -> Result<(), ConvertError> {
        if row_groups.is_empty() {
            return Ok(());
        }
        let properties = self.schema.fields().len() - 2;
        let mut published: Vec<usize> = projection
            .iter()
            .copied()
            .filter(|&i| i < properties)
            .collect();
        published.extend([properties, properties + 1]);
        let schema = Arc::new(self.schema.project(&published)?);
        let read = self.file_columns(projection);
        // Where each published column lies in a decoded batch.
        let at: Vec<usize> = published
            .iter()
            .map(|&i| read.binary_search(&self.roots[i]).expect("read"))
            .collect();
        let flatten = |batch: &RecordBatch| {
            let columns = at
                .iter()
                .map(|&i| match self.is_per_level(read[i]) {
                    true => batch.column(i).as_struct().column(0).clone(),
                    false => batch.column(i).clone(),
                })
                .collect();
            RecordBatch::try_new(schema.clone(), columns)
        };

        let counts = self.metadata.metadata().row_groups();
        let groups: Vec<(Group, usize)> = row_groups
            .iter()
            .filter_map(|&g| {
                let rows = usize::try_from(counts[g].num_rows()).unwrap_or(0);
                self.footer.groups[g].map(|group| (group, rows))
            })
            .collect();
        let selection = RowGroupSelection::from_parts(vec![row_groups.to_vec()]);
        // The rows a decoded batch may hold bound a merged one too, by their
        // bytes. `gather` splits what a row count cannot bound.
        let batch_rows = self.views[level].read_batch_rows(
            Some(&selection),
            Some(&read),
            tuning.batch_size.max(1),
            tylertoo_io::BYTE_ARRAY_BATCH_LIMIT,
        )?;
        let mut merge = Merge::new(&groups, batch_rows.max(1));
        let mut flow = ReadFlow::Continue;
        read_in_order_capped(
            &self.views[level],
            Some(&selection),
            Some(&read),
            (tuning, max_depth),
            |batch, _, waited| {
                merge.waited += waited;
                flow = merge.push(&flatten(&batch)?, &mut on_batch)?;
                Ok(flow)
            },
        )?;
        if matches!(flow, ReadFlow::Continue) {
            merge.finish(&mut on_batch)?;
        }
        Ok(())
    }

    /// Every level's selection, statistics and rows, as the export asks for
    /// them. Returns the rows read ([`super::super::reader::fuzz_overview_file`]).
    #[cfg(feature = "fuzzing")]
    pub(in crate::overview) fn fuzz_read(&self) -> Result<usize, ConvertError> {
        let every: Vec<usize> = (0..self.schema.fields().len()).collect();
        for (_, name) in &self.footer.attributes {
            let _ = self.attribute_constant(name);
        }
        let mut rows = 0;
        for level in 0..self.views.len() {
            let _ = self.row_groups(level, Some(&[[0, 0, 1 << 31, 1 << 31]]));
            let groups = self.row_groups(level, None);
            let tuning = ReadTuning {
                budget: super::super::memory::MemoryBudget::with_available(None),
                batch_size: 256,
                workers: 1,
                avg_geom_bytes: None,
                footer: None,
                profile: crate::MemoryProfile::Bounded,
            };
            self.read_level(level, &groups, &every, (tuning, None), |batch, _| {
                rows += batch.num_rows();
                Ok(ReadFlow::Continue)
            })?;
        }
        Ok(rows)
    }

    fn is_per_level(&self, root: usize) -> bool {
        root == self.footer.levels || self.footer.attributes.iter().any(|(r, _)| *r == root)
    }
}

/// [`LevelsReader::schema`] and the file column behind each of its fields.
fn published(footer: &Footer, resolved: &ResolvedSchema) -> (SchemaRef, Vec<usize>) {
    let file = resolved.schema();
    let child = |root: usize, name: &str| match file.field(root).data_type() {
        DataType::Struct(c) => Field::new(name, c[0].data_type().clone(), true),
        _ => unreachable!("checked by the footer parse"),
    };
    // Not `ResolvedSchema::properties`: without a `geo` key, as in a working
    // file, it takes a column for the geometry by its name alone.
    let covering = resolved
        .covering()
        .and_then(|c| c.xmin_path.first())
        .map(String::as_str);
    let mut attributes = footer.attributes.clone();
    let mut fields = Vec::new();
    for (i, field) in file.fields().iter().enumerate() {
        let geometry = resolved.geometry_columns().contains(field.name())
            || (covering.is_some()
                && is_covering_column(field, resolved.primary_column(), covering));
        if is_own_column(field) || geometry {
            continue;
        }
        match attributes.iter().position(|(_, name)| name == field.name()) {
            Some(a) => {
                let (root, name) = attributes.remove(a);
                fields.push((child(root, &name), root));
            }
            None => fields.push(((**field).clone(), i)),
        }
    }
    fields.extend(
        attributes
            .iter()
            .map(|(root, name)| (child(*root, name), *root)),
    );
    fields.push((file.field(footer.input_row).clone(), footer.input_row));
    fields.push((
        own(Field::new(LEVELS_COLUMN, DataType::Binary, true), ""),
        footer.levels,
    ));
    let (fields, roots): (Vec<Field>, Vec<usize>) = fields.into_iter().unzip();
    (Arc::new(Schema::new(fields)), roots)
}

/// The file restricted to level `level`'s child of every per-level column.
fn view(
    path: &Path,
    footer: &Footer,
    metadata: &ReaderMetadata,
    level: usize,
) -> crate::Result<ConvertSource> {
    let per_level =
        |root: usize| root == footer.levels || footer.attributes.iter().any(|(r, _)| *r == root);
    let descr = metadata.metadata().file_metadata().schema_descr();
    // A child can span several leaves (an attribute of a nested type), so
    // leaves are told apart by the child's name.
    let child = footer.meta.levels[level].child();
    let leaves = (0..descr.num_columns())
        .filter(|&leaf| {
            !per_level(descr.get_column_root_idx(leaf))
                || descr.column(leaf).path().parts().get(1) == Some(&child)
        })
        .collect();
    let fields: Vec<Arc<Field>> = metadata
        .schema()
        .fields()
        .iter()
        .enumerate()
        .map(|(root, field)| match field.data_type() {
            DataType::Struct(children) if per_level(root) => Arc::new(
                (**field)
                    .clone()
                    .with_data_type(DataType::Struct([children[level].clone()].into())),
            ),
            _ => field.clone(),
        })
        .collect();
    let schema = Schema::new_with_metadata(fields, metadata.schema().metadata().clone());
    Ok(ConvertSource::leaf_view(
        InputSource::Local(path.to_path_buf()),
        ResolvedSchema::resolve(&schema)?,
        metadata.clone(),
        leaves,
    ))
}

/// Merges row groups, read by ascending first `input_row`, into one ascending
/// stream of the rows that draw.
struct Merge<'a> {
    groups: &'a [(Group, usize)],
    /// Per group, the run it continues: groups that follow one another. A
    /// product has a run per entry level, a working file one.
    run_of: Vec<usize>,
    runs: Vec<Run>,
    /// The group being read and its rows already seen.
    group: usize,
    seen: usize,
    /// The next batch: the batches it draws on, and per row which one and
    /// where.
    sources: Vec<RecordBatch>,
    picked: Vec<(usize, usize)>,
    batch_rows: usize,
    waited: Duration,
}

#[derive(Default)]
struct Run {
    waiting: VecDeque<RecordBatch>,
    /// The front batch's next row, and its place in [`Merge::sources`].
    at: usize,
    source: Option<usize>,
    last: Option<u64>,
}

fn input_rows(batch: &RecordBatch) -> &[u64] {
    batch
        .column(batch.num_columns() - 2)
        .as_primitive::<UInt64Type>()
        .values()
}

impl Run {
    fn head(&self) -> u64 {
        self.waiting
            .front()
            .map_or(u64::MAX, |b| input_rows(b)[self.at])
    }
}

type Sink<'s> = dyn FnMut(RecordBatch, Duration) -> Result<ReadFlow, ConvertError> + 's;

impl<'a> Merge<'a> {
    fn new(groups: &'a [(Group, usize)], batch_rows: usize) -> Self {
        let mut ends: Vec<u64> = Vec::new();
        let run_of = groups
            .iter()
            .map(|(g, _)| {
                let run = ends
                    .iter()
                    .position(|&end| end < g.rows.0)
                    .unwrap_or(ends.len());
                if run == ends.len() {
                    ends.push(0);
                }
                ends[run] = g.rows.1;
                run
            })
            .collect();
        Self {
            groups,
            run_of,
            runs: ends.iter().map(|_| Run::default()).collect(),
            group: 0,
            seen: 0,
            sources: Vec::new(),
            picked: Vec::new(),
            batch_rows,
            waited: Duration::ZERO,
        }
    }

    /// Take the next decoded rows, which may span row groups, and hand on
    /// every row no later one can come before.
    fn push(&mut self, batch: &RecordBatch, sink: &mut Sink<'_>) -> Result<ReadFlow, ConvertError> {
        let mut at = 0;
        while at < batch.num_rows() {
            let Some(&(group, rows)) = self.groups.get(self.group) else {
                return Err(unordered("more rows than its footer says"));
            };
            let take = (rows - self.seen).min(batch.num_rows() - at);
            if take > 0 {
                let piece = batch.slice(at, take);
                self.accept(group, &piece)?;
            }
            at += take;
            self.seen += take;
            let mut bound = u64::MAX;
            if self.seen < rows {
                bound = input_rows(batch)[at - 1].saturating_add(1);
            } else {
                self.group += 1;
                self.seen = 0;
            }
            let next = self.group + usize::from(self.seen > 0);
            bound = bound.min(self.groups.get(next).map_or(u64::MAX, |(g, _)| g.rows.0));
            if let ReadFlow::Stop = self.release(bound, sink)? {
                return Ok(ReadFlow::Stop);
            }
        }
        Ok(ReadFlow::Continue)
    }

    /// Queue `piece` of `group` once its rows are shown to be where the
    /// footer says: the merge's order rests on it.
    fn accept(&mut self, group: Group, piece: &RecordBatch) -> Result<(), ConvertError> {
        let run = &mut self.runs[self.run_of[self.group]];
        let rows = input_rows(piece);
        let ordered = rows.windows(2).all(|w| w[0] < w[1])
            && run.last.is_none_or(|last| last < rows[0])
            && group.rows.0 <= rows[0]
            && rows[rows.len() - 1] <= group.rows.1;
        if !ordered {
            return Err(unordered("input_row does not ascend as its footer says"));
        }
        run.last = rows.last().copied();
        let geometry = piece.column(piece.num_columns() - 1).as_binary::<i32>();
        let draws: BooleanArray = (0..geometry.len())
            .map(|i| Some(geometry.is_valid(i) && geometry.value_length(i) > 0))
            .collect();
        let drawn = match draws.true_count() {
            0 => return Ok(()),
            n if n == piece.num_rows() => piece.clone(),
            _ => arrow_select::filter::filter_record_batch(piece, &draws)?,
        };
        run.waiting.push_back(drawn);
        Ok(())
    }

    /// Hand on every waiting row below `bound`.
    fn release(&mut self, bound: u64, sink: &mut Sink<'_>) -> Result<ReadFlow, ConvertError> {
        loop {
            let heads = || self.runs.iter().map(Run::head).enumerate();
            let Some((run, head)) = heads().min_by_key(|&(_, head)| head) else {
                return Ok(ReadFlow::Continue);
            };
            // `bound` is past every row once nothing is left to read.
            if self.runs[run].waiting.is_empty() || head >= bound {
                return Ok(ReadFlow::Continue);
            }
            let limit = heads()
                .filter(|&(r, _)| r != run)
                .map(|(_, head)| head)
                .min()
                .map_or(bound, |other| other.min(bound));
            if limit <= head {
                return Err(unordered("an input_row is in two row groups"));
            }
            let run = &mut self.runs[run];
            let front = &run.waiting[0];
            let rows = &input_rows(front)[run.at..];
            // Runs interleave every few rows, so look near before far.
            let near = rows.iter().take(32).take_while(|&&row| row < limit).count();
            let below = match near {
                32 => 32 + rows[32..].partition_point(|&row| row < limit),
                near => near,
            };
            let take = below.min(self.batch_rows - self.picked.len());
            let source = *run.source.get_or_insert_with(|| {
                self.sources.push(front.clone());
                self.sources.len() - 1
            });
            self.picked
                .extend((run.at..run.at + take).map(|row| (source, row)));
            run.at += take;
            if run.at == front.num_rows() {
                run.waiting.pop_front();
                run.at = 0;
                run.source = None;
            }
            if self.picked.len() == self.batch_rows {
                if let ReadFlow::Stop = self.emit(sink)? {
                    return Ok(ReadFlow::Stop);
                }
            }
        }
    }

    fn emit(&mut self, sink: &mut Sink<'_>) -> Result<ReadFlow, ConvertError> {
        let sources = std::mem::take(&mut self.sources);
        let picked = std::mem::take(&mut self.picked);
        for run in &mut self.runs {
            run.source = None;
        }
        for batch in gather(&sources, &picked)? {
            if let ReadFlow::Stop = sink(batch, std::mem::take(&mut self.waited))? {
                return Ok(ReadFlow::Stop);
            }
        }
        Ok(ReadFlow::Continue)
    }

    fn finish(mut self, sink: &mut Sink<'_>) -> Result<(), ConvertError> {
        if let ReadFlow::Continue = self.release(u64::MAX, sink)? {
            self.emit(sink)?;
        }
        Ok(())
    }
}

/// The rows `picked` of `sources` as one batch, or as several where one would
/// overflow a 32-bit offset, or a narrow dictionary key inside a list (#857).
fn gather(
    sources: &[RecordBatch],
    picked: &[(usize, usize)],
) -> Result<Vec<RecordBatch>, ArrowError> {
    let (Some(&(source, first)), Some(&(last_source, last))) = (picked.first(), picked.last())
    else {
        return Ok(Vec::new());
    };
    if source == last_source && last + 1 - first == picked.len() && sources.len() == 1 {
        return Ok(vec![sources[source].slice(first, picked.len())]);
    }
    let all: Vec<&RecordBatch> = sources.iter().collect();
    match arrow_select::interleave::interleave_record_batch(&all, picked) {
        Ok(batch) => Ok(vec![batch]),
        Err(ArrowError::OffsetOverflowError(_) | ArrowError::DictionaryKeyOverflowError)
            if picked.len() > 1 =>
        {
            let (a, b) = picked.split_at(picked.len() / 2);
            let mut out = gather(sources, a)?;
            out.extend(gather(sources, b)?);
            Ok(out)
        }
        Err(e) => Err(e),
    }
}

fn unordered(what: &str) -> ConvertError {
    InputError::Arrow(ArrowError::ParquetError(format!(
        "the overview file is damaged: {what}"
    )))
    .into()
}

#[cfg(test)]
impl LevelsReader {
    pub(super) fn footer(&self) -> &Footer {
        &self.footer
    }
}
