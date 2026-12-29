//! Reads one level of a feature-once file, in input order.

use std::collections::{BTreeMap, VecDeque};
use std::fs::File;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use arrow_array::cast::AsArray;
use arrow_array::types::{Int32Type, UInt64Type};
use arrow_array::{Array, BooleanArray, RecordBatch, UInt32Array};
use arrow_buffer::{BooleanBuffer, BooleanBufferBuilder};
use arrow_schema::{ArrowError, DataType, Field, Schema, SchemaRef};
use rayon::prelude::*;
use tylertoo_io::{ParquetError, ProjectionMask, ReaderMetadata, RowSelection, Statistics};

use super::super::convert::ConvertError;
use super::super::read::{read_in_order_capped, ReadFlow, ReadTuning};
use super::super::reader::ReaderError;
use super::super::writer::is_covering_column;
use super::LEVELS_COLUMN;
use super::{is_own_column, overviews_json, own, FileLevel, Footer, Group, LevelsMeta};
use crate::input::{InputError, InputSource};
use crate::input_set::{ConvertSource, LeafView, RowGroupSelection, ViewRows};
use crate::resolved_schema::ResolvedSchema;
use crate::MemoryProfile;

/// An open feature-once file, of either layout.
#[derive(Debug)]
pub(in crate::overview) struct LevelsReader {
    path: PathBuf,
    resolved: ResolvedSchema,
    metadata: ReaderMetadata,
    footer: Footer,
    schema: SchemaRef,
    /// The file column behind each field of [`Self::schema`].
    roots: Vec<usize>,
    /// Whether the rows are in input order, so that no read merges.
    ordered: bool,
    /// Per level, the file with that level's children alone.
    views: Vec<ConvertSource>,
}

impl LevelsReader {
    /// Open `path` and check its footer. The only pages read are those of
    /// `level`, of the row groups that hold more than one.
    ///
    /// # Errors
    ///
    /// The file cannot be opened, is no overview, is of an older format, or
    /// its footer contradicts itself.
    pub(in crate::overview) fn open(path: &Path) -> Result<Self, ReaderError> {
        let shown = || crate::input::redact_path(path);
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
        let ordered = in_order(&footer.groups);
        let mut selections = match ordered {
            true => selections(path, &footer, &metadata).map_err(footer_error)?,
            false => Vec::new(),
        };
        let views = (0..footer.meta.levels.len())
            .map(|level| {
                let rows = ordered.then(|| ViewRows {
                    decoded: Arc::new(selections.iter_mut().map(|g| g[level].take()).collect()),
                    filled: Some(LEVELS_COLUMN.into()),
                });
                view(path, &footer, &metadata, level..level + 1, rows)
            })
            .collect::<crate::Result<_>>()
            .map_err(|e| wrong(e.to_string()))?;
        Ok(Self {
            path: path.to_path_buf(),
            resolved,
            metadata,
            footer,
            schema,
            roots,
            ordered,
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

    /// The first and last input row of row group `row_group`.
    pub(in crate::overview) fn group_rows(&self, row_group: usize) -> Option<(u64, u64)> {
        self.footer.groups[row_group].map(|g| g.rows)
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
                // An unsigned column's bounds, read as signed ones (#399).
                if lo > hi {
                    return None;
                }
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
    /// about one decoded row group per entry level. A working file is in order,
    /// so its rows pass through, in batches of any size up to the asked one.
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
        let flatten = |batch: &RecordBatch| self.at_level(batch, &schema, (&read, &at), 0);

        let selection = RowGroupSelection::from_parts(vec![row_groups.to_vec()]);
        // The rows a decoded batch may hold bound a merged one too, by their
        // bytes. `gather` splits what a row count cannot bound.
        let batch_rows = self.views[level].read_batch_rows(
            Some(&selection),
            Some(&read),
            tuning.batch_size.max(1),
            tylertoo_io::BYTE_ARRAY_BATCH_LIMIT,
        )?;
        if self.ordered {
            let mut last = None;
            return read_in_order_capped(
                &self.views[level],
                Some(&selection),
                Some(&read),
                (tuning, max_depth),
                |batch, _, waited| {
                    let batch = flatten(&batch)?;
                    ascend(&mut last, input_rows(&batch))?;
                    on_batch(batch, waited)
                },
            );
        }
        let counts = self.metadata.metadata().row_groups();
        let groups: Vec<(Group, usize)> = row_groups
            .iter()
            .filter_map(|&g| {
                let rows = usize::try_from(counts[g].num_rows()).unwrap_or(0);
                self.footer.groups[g].map(|group| (group, rows))
            })
            .collect();
        let mut merge = Merge::new(&groups, batch_rows.max(1), build_ahead(&tuning));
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

    /// `batch`, of the file columns `read`, as `schema`, whose columns lie
    /// `at` those places in it, at the level of each struct's child `child`.
    fn at_level(
        &self,
        batch: &RecordBatch,
        schema: &SchemaRef,
        (read, at): (&[usize], &[usize]),
        child: usize,
    ) -> Result<RecordBatch, arrow_schema::ArrowError> {
        let columns = at
            .iter()
            .map(|&i| match self.is_per_level(read[i]) {
                true => batch.column(i).as_struct().column(child).clone(),
                false => batch.column(i).clone(),
            })
            .collect();
        RecordBatch::try_new(schema.clone(), columns)
    }

    /// Of row group `row_group`, the rows of `wanted`, which holds levels and
    /// ascending input rows for each: with every column, as that level has
    /// them, and beside their input rows. Decodes the group once, however
    /// many levels are asked for, and of it only these rows.
    pub(in crate::overview) fn read_rows(
        &self,
        row_group: usize,
        wanted: &BTreeMap<usize, Vec<u64>>,
        mut on_batch: impl FnMut(usize, &RecordBatch, &[u64]) -> Result<ReadFlow, ConvertError>,
    ) -> Result<(), ConvertError> {
        let Some(group) = self.footer.groups[row_group] else {
            return Ok(());
        };
        let open = |roots: &[usize], leaves: Option<&[usize]>| {
            let descr = self.metadata.metadata().file_metadata().schema_descr();
            let mut mask = ProjectionMask::roots(descr, roots.iter().copied());
            if let Some(leaves) = leaves {
                mask.intersect(&ProjectionMask::leaves(descr, leaves.iter().copied()));
            }
            let file = File::open(&self.path)?;
            let file = tylertoo_io::open_parquet_with_metadata(file, self.metadata.clone());
            Ok::<_, ConvertError>(file.with_projection(mask).with_row_groups(vec![row_group]))
        };
        // Where each wanted row is. Input rows ascend in a group.
        let rows = usize::try_from(self.metadata.metadata().row_group(row_group).num_rows());
        let rows = rows.unwrap_or(0);
        let mut ids: Vec<u64> = Vec::new();
        if (group.rows.1 - group.rows.0).checked_add(1) != Some(rows as u64) {
            let pages = open(&[self.footer.input_row], None)?.build();
            for batch in pages? {
                let batch = batch?;
                ids.extend_from_slice(batch.column(0).as_primitive::<UInt64Type>().values());
            }
        }
        let place = |row: &u64| match ids.is_empty() {
            true => usize::try_from(row.checked_sub(group.rows.0)?).ok(),
            false => ids.binary_search(row).ok(),
        };
        let mut found = BooleanBufferBuilder::new(rows);
        found.append_n(rows, false);
        for i in wanted.values().flatten().filter_map(place) {
            if i < rows {
                found.set_bit(i, true);
            }
        }
        let found = found.finish();
        if found.count_set_bits() == 0 {
            return Ok(());
        }
        let mut selected = vec![None; row_group + 1];
        selected[row_group] = Some(RowSelection::from_boolean_buffer(found));

        let every: Vec<usize> = (0..self.schema.fields().len()).collect();
        let read = self.file_columns(&every);
        let at: Vec<usize> = every
            .iter()
            .map(|&i| read.binary_search(&self.roots[i]).expect("read"))
            .collect();
        let leaves: Vec<usize> = wanted
            .keys()
            .flat_map(|&level| self.views[level].leaves().unwrap_or(&[]))
            .copied()
            .collect();
        let batches = open(&read, Some(&leaves))?
            .with_selected_rows(Arc::new(selected))
            .build();
        for batch in batches? {
            let batch = batch?;
            // A level's child comes before those of the levels after it.
            for (child, (&level, rows)) in wanted.iter().enumerate() {
                let batch = self.at_level(&batch, &self.schema, (&read, &at), child)?;
                let packed = batch.column(every.len() - 1).as_binary::<i32>();
                let ids = input_rows(&batch);
                let of_level = (0..batch.num_rows()).filter(|&i| {
                    packed.is_valid(i)
                        && packed.value_length(i) > 0
                        && rows.binary_search(&ids[i]).is_ok()
                });
                let kept = UInt32Array::from_iter_values(of_level.map(|i| i as u32));
                if kept.is_empty() {
                    continue;
                }
                let batch = match kept.len() == batch.num_rows() {
                    true => batch,
                    false => arrow_select::take::take_record_batch(&batch, &kept)?,
                };
                if matches!(on_batch(level, &batch, input_rows(&batch))?, ReadFlow::Stop) {
                    return Ok(());
                }
            }
        }
        Ok(())
    }

    /// Whether one read of the file gives any level's rows in input order.
    pub(in crate::overview) fn is_ordered(&self) -> bool {
        self.ordered
    }

    /// The file with the children of the first `levels` levels alone, and the
    /// rows that draw at any of them. Only of a file that
    /// [`Self::is_ordered`].
    pub(in crate::overview) fn coarse_source(
        &self,
        levels: usize,
    ) -> Result<ConvertSource, ConvertError> {
        let rows = self.views[levels - 1].view_rows().map(|rows| ViewRows {
            decoded: Arc::clone(&rows.decoded),
            filled: None,
        });
        view(&self.path, &self.footer, &self.metadata, 0..levels, rows)
            .map_err(|e| unordered(&e.to_string()))
    }

    /// The rows of `batch`, every column of [`Self::coarse_source`], that draw at `level`, as
    /// [`Self::read_level`] gives them with every column.
    pub(in crate::overview) fn drawn_at(
        &self,
        batch: &RecordBatch,
        level: usize,
    ) -> Result<RecordBatch, ArrowError> {
        let every: Vec<usize> = (0..self.schema.fields().len()).collect();
        let read = self.file_columns(&every);
        let at: Vec<usize> = (self.roots.iter())
            .map(|root| read.binary_search(root).expect("read"))
            .collect();
        let batch = self.at_level(batch, &self.schema, (&read, &at), level)?;
        let packed = batch.column(at.len() - 1).as_binary::<i32>();
        let drawn: BooleanArray = (0..packed.len())
            .map(|i| Some(packed.is_valid(i) && packed.value_length(i) > 0))
            .collect();
        arrow_select::filter::filter_record_batch(&batch, &drawn)
    }

    /// Whether `level` draws anything, whatever the footer counts.
    pub(in crate::overview) fn draws_any(&self, level: usize) -> Result<bool, ConvertError> {
        let mut any = false;
        let groups = self.row_groups(level, None);
        self.read_level(level, &groups, &[], (one_by_one(), None), |batch, _| {
            any |= batch.num_rows() > 0;
            Ok(if any {
                ReadFlow::Stop
            } else {
                ReadFlow::Continue
            })
        })?;
        Ok(any)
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
            self.read_level(level, &groups, &every, (one_by_one(), None), |batch, _| {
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

/// Per row group and level, the rows in at that level, `None` for all of them:
/// from the `level` pages of the groups that hold more than one.
fn selections(
    path: &Path,
    footer: &Footer,
    metadata: &ReaderMetadata,
) -> Result<Vec<Vec<Option<RowSelection>>>, ParquetError> {
    let levels = &footer.meta.levels;
    footer
        .groups
        .par_iter()
        .enumerate()
        .map(|(i, group)| {
            if group.is_none_or(|g| g.levels.0 == g.levels.1) {
                return Ok(vec![None; levels.len()]);
            }
            let rows = usize::try_from(metadata.metadata().row_group(i).num_rows()).unwrap_or(0);
            let pages =
                tylertoo_io::open_parquet_with_metadata(File::open(path)?, metadata.clone())
                    .with_projection_roots([footer.level])
                    .with_row_groups(vec![i])
                    .with_batch_rows(rows.max(1))
                    .build()?;
            let mut entries = Vec::new();
            for batch in pages {
                entries.extend_from_slice(batch?.column(0).as_primitive::<Int32Type>().values());
            }
            let rows_in = |level: &FileLevel| {
                let index = i32::from(level.index);
                let rows = BooleanBuffer::collect_bool(entries.len(), |i| entries[i] <= index);
                (rows.count_set_bits() < rows.len())
                    .then(|| RowSelection::from_boolean_buffer(rows))
            };
            Ok(levels.iter().map(rows_in).collect())
        })
        .collect()
}

/// Whether every row group's input rows come after those of the one before.
fn in_order(groups: &[Option<Group>]) -> bool {
    let groups: Vec<_> = groups.iter().flatten().collect();
    groups.windows(2).all(|w| w[0].rows.1 < w[1].rows.0)
}

/// The file restricted to the children of `levels` of every per-level column,
/// and to `rows`.
fn view(
    path: &Path,
    footer: &Footer,
    metadata: &ReaderMetadata,
    levels: Range<usize>,
    rows: Option<ViewRows>,
) -> crate::Result<ConvertSource> {
    let per_level =
        |root: usize| root == footer.levels || footer.attributes.iter().any(|(r, _)| *r == root);
    let descr = metadata.metadata().file_metadata().schema_descr();
    // A child can span several leaves (an attribute of a nested type), so
    // leaves are told apart by the child's name.
    let kept = footer.meta.levels[levels.clone()].iter();
    let kept: Vec<String> = kept.map(FileLevel::child).collect();
    let leaves = (0..descr.num_columns())
        .filter(|&leaf| {
            !per_level(descr.get_column_root_idx(leaf))
                || (descr.column(leaf).path().parts().get(1)).is_some_and(|c| kept.contains(c))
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
                    .with_data_type(DataType::Struct(children[levels.clone()].into())),
            ),
            _ => field.clone(),
        })
        .collect();
    let schema = Schema::new_with_metadata(fields, metadata.schema().metadata().clone());
    Ok(ConvertSource::leaf_view(
        InputSource::Local(path.to_path_buf()),
        ResolvedSchema::resolve(&schema)?,
        metadata.clone(),
        LeafView { leaves, rows },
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
    /// PERF (#870): each run's [`Run::head`], or `u64::MAX`: every few rows
    /// the merge compares them all.
    heads: Vec<u64>,
    /// The group being read and its rows already seen.
    group: usize,
    seen: usize,
    /// The batch being filled.
    next: Picks,
    /// Full batches being built, in order, up to `ahead` ([`build_ahead`]).
    building: VecDeque<Building>,
    ahead: usize,
    batch_rows: usize,
    waited: Duration,
}

/// The rows of one batch: the decoded batches they come from, and for each
/// row which of those and where.
#[derive(Default)]
struct Picks {
    sources: Vec<RecordBatch>,
    rows: Vec<(usize, usize)>,
}

/// The rows of one batch, built on a thread of its own.
type Building = std::thread::JoinHandle<Result<Vec<RecordBatch>, ArrowError>>;

/// Batches a merge builds at once: the copy is most of its work, and reading
/// and picking the next batch's rows go on beside it. Each is held twice,
/// decoded and built, so a read told to hold little builds one.
/// shortcut: outside the read's grant, charge it if a product's export peaks
/// past its budget.
pub(super) fn build_ahead(tuning: &ReadTuning) -> usize {
    match tuning.profile {
        MemoryProfile::Bounded => 1,
        MemoryProfile::Auto | MemoryProfile::Speed => tuning.workers.clamp(1, 8),
    }
}

/// A decoded batch, which of its rows draw, and their input rows.
struct Waiting {
    batch: RecordBatch,
    drawn: Vec<u32>,
    input: Vec<u64>,
}

#[derive(Default)]
struct Run {
    waiting: VecDeque<Waiting>,
    /// The front batch's next row that draws, and the batch's place in
    /// [`Picks::sources`].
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

/// A read with one worker and small batches.
fn one_by_one() -> ReadTuning {
    ReadTuning {
        budget: super::super::memory::MemoryBudget::with_available(None),
        batch_size: 256,
        workers: 1,
        avg_geom_bytes: None,
        footer: None,
        profile: MemoryProfile::Bounded,
    }
}

/// Which rows draw something.
fn draws(batch: &RecordBatch) -> BooleanBuffer {
    let geometry = batch.column(batch.num_columns() - 1).as_binary::<i32>();
    BooleanBuffer::collect_bool(geometry.len(), |i| {
        geometry.is_valid(i) && geometry.value_length(i) > 0
    })
}

const DISORDER: &str = "input_row does not ascend as its footer says";

/// Check that `rows` go on from `last`.
fn ascend(last: &mut Option<u64>, rows: &[u64]) -> Result<(), ConvertError> {
    let after = |&first: &u64| last.is_none_or(|last| last < first);
    if !rows.first().is_none_or(after) || rows.windows(2).any(|w| w[0] >= w[1]) {
        return Err(unordered(DISORDER));
    }
    *last = rows.last().copied().or(*last);
    Ok(())
}

impl Run {
    fn head(&self) -> u64 {
        self.waiting.front().map_or(u64::MAX, |w| w.input[self.at])
    }
}

type Sink<'s> = dyn FnMut(RecordBatch, Duration) -> Result<ReadFlow, ConvertError> + 's;

impl<'a> Merge<'a> {
    fn new(groups: &'a [(Group, usize)], batch_rows: usize, ahead: usize) -> Self {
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
            heads: vec![u64::MAX; ends.len()],
            group: 0,
            seen: 0,
            next: Picks::default(),
            building: VecDeque::new(),
            ahead,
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
        if group.rows.0 > rows[0] || rows[rows.len() - 1] > group.rows.1 {
            return Err(unordered(DISORDER));
        }
        ascend(&mut run.last, rows)?;
        let drawn: Vec<u32> = draws(piece).set_indices_u32().collect();
        if !drawn.is_empty() {
            let input = drawn.iter().map(|&row| rows[row as usize]).collect();
            let batch = piece.clone();
            run.waiting.push_back(Waiting {
                batch,
                drawn,
                input,
            });
            self.heads[self.run_of[self.group]] = run.head();
        }
        Ok(())
    }

    /// Hand on every waiting row below `bound`.
    fn release(&mut self, bound: u64, sink: &mut Sink<'_>) -> Result<ReadFlow, ConvertError> {
        loop {
            // The least head, and the least of the others.
            let (mut run, mut head, mut limit) = (0, u64::MAX, bound);
            for (r, &other) in self.heads.iter().enumerate() {
                if other < head {
                    limit = limit.min(head);
                    (run, head) = (r, other);
                } else {
                    limit = limit.min(other);
                }
            }
            // `bound` is past every row once nothing is left to read.
            if head >= bound {
                return Ok(ReadFlow::Continue);
            }
            if limit <= head {
                return Err(unordered("an input_row is in two row groups"));
            }
            let head = &mut self.heads[run];
            let run = &mut self.runs[run];
            let front = &run.waiting[0];
            // Runs interleave every few rows, so look near before far.
            let (mut end, last) = (run.at + 1, front.drawn.len());
            while end < last.min(run.at + 32) && front.input[end] < limit {
                end += 1;
            }
            if end == run.at + 32 {
                end += front.input[end..].partition_point(|&row| row < limit);
            }
            let end = end.min(run.at + self.batch_rows - self.next.rows.len());
            let source = *run.source.get_or_insert_with(|| {
                self.next.sources.push(front.batch.clone());
                self.next.sources.len() - 1
            });
            let rows = &front.drawn[run.at..end];
            self.next
                .rows
                .extend(rows.iter().map(|&row| (source, row as usize)));
            run.at = end;
            if run.at == last {
                run.waiting.pop_front();
                run.at = 0;
                run.source = None;
            }
            *head = run.head();
            if self.next.rows.len() == self.batch_rows {
                for run in &mut self.runs {
                    run.source = None;
                }
                if let ReadFlow::Stop = self.build(sink)? {
                    return Ok(ReadFlow::Stop);
                }
            }
        }
    }

    /// Build the batch just filled, and hand on the oldest one once `ahead`
    /// are held.
    fn build(&mut self, sink: &mut Sink<'_>) -> Result<ReadFlow, ConvertError> {
        let picks = std::mem::take(&mut self.next);
        if self.ahead == 1 {
            return self.hand_on(gather(&picks.sources, &picks.rows)?, sink);
        }
        // Threads of its own, not the pool: the pool's workers may be waiting
        // for these rows.
        let thread = std::thread::Builder::new().name("tylertoo-merge".into());
        self.building
            .push_back(thread.spawn(move || gather(&picks.sources, &picks.rows))?);
        match self.building.len() < self.ahead {
            true => Ok(ReadFlow::Continue),
            false => self.hand_on_oldest(sink),
        }
    }

    fn hand_on_oldest(&mut self, sink: &mut Sink<'_>) -> Result<ReadFlow, ConvertError> {
        let Some(built) = self.building.pop_front() else {
            return Ok(ReadFlow::Continue);
        };
        let built = built.join();
        self.hand_on(
            built.unwrap_or_else(|e| std::panic::resume_unwind(e))?,
            sink,
        )
    }

    fn hand_on(
        &mut self,
        batches: Vec<RecordBatch>,
        sink: &mut Sink<'_>,
    ) -> Result<ReadFlow, ConvertError> {
        for batch in batches {
            if let ReadFlow::Stop = sink(batch, std::mem::take(&mut self.waited))? {
                return Ok(ReadFlow::Stop);
            }
        }
        Ok(ReadFlow::Continue)
    }

    fn finish(mut self, sink: &mut Sink<'_>) -> Result<(), ConvertError> {
        let mut flow = self.release(u64::MAX, sink)?;
        if let ReadFlow::Continue = flow {
            flow = self.build(sink)?;
        }
        while matches!(flow, ReadFlow::Continue) && !self.building.is_empty() {
            flow = self.hand_on_oldest(sink)?;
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
    match tylertoo_io::interleave_delivered(&sources[0].schema(), sources, picked) {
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
