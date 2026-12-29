//! Writes a feature-once file, in either layout.

use std::collections::VecDeque;
use std::fs::File;
use std::path::Path;
use std::sync::Arc;

use arrow_array::cast::AsArray;
use arrow_array::types::Int64Type;
use arrow_array::{
    Array, ArrayRef, BinaryArray, BooleanArray, Int32Array, Int64Array, RecordBatch, StructArray,
    UInt32Array, UInt64Array,
};
use arrow_buffer::NullBuffer;
use arrow_schema::{ArrowError, DataType, Field, Schema, SchemaRef};
use crossbeam_channel::{bounded, Receiver};
use geoparquet::metadata::GeoParquetMetadata;
use geoparquet::writer::GeoParquetRecordBatchEncoder;
use tylertoo_io::{
    ArrowColumnChunk, ArrowRowGroupWriterFactory, KeyValue, OverviewCompression,
    OverviewWriteOptions, ParquetError, SerializedFileWriter,
};

use super::super::level::{Generalization, OVERVIEWS_KEY};
use super::super::writer::{
    catch_encode_panic, covering_name_for, effective_rg_cap, encode_row_group, fold_geo_metadata,
    geo_metadata_json_deterministic, geoparquet_options, is_bbox_covering_struct,
    is_covering_column, poisoned_writer_error, recv_in_pool, wkb_encode_chunk, OverviewCodec,
    RowGroupSizePolicy, WriterError,
};
use super::{
    attribute_column, extent_type, reserved_columns, FileLevel, LevelsMeta, MetaError,
    EXTENT_COLUMN, INPUT_ROW_COLUMN, LEVELS_COLUMN,
};
use crate::resolved_schema::ResolvedSchema;
use crate::wkb_column::check_wkb_column;
use crate::world::Grid;

/// What the file is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Layout {
    /// Read back within the run: input order, no source geometry, and no row
    /// that draws nowhere.
    Working,
    /// Kept: the source's geometry with its covering, every row, and row
    /// groups of one entry level.
    Product,
}

pub(in crate::overview) struct LevelsWriterOptions {
    pub layout: Layout,
    /// The grid the geometries are packed on.
    pub grid: Grid,
    /// The levels written, coarse to fine: fixed before the first row.
    pub levels: Vec<FileLevel>,
    /// Name and type of each attribute that changes with the level, under
    /// the name it is published by. One that shares a source column's name
    /// is published in its place.
    pub attributes: Vec<Field>,
    pub generalization: Option<Generalization>,
    pub codec: OverviewCodec,
    pub zstd_level: i32,
    pub full_column_stats: bool,
    /// The source's `geo` primary column.
    pub primary_column: Option<String>,
    /// The other geometry columns, with what the footer's `geo` key says of
    /// each. The product copies those stored as bytes, whatever they hold.
    pub other_geometries: Vec<(String, serde_json::Value)>,
    /// Row groups that may encode at once.
    pub encode_concurrency: usize,
    /// How [`GroupCap::rows`] varies by level in the product, whose groups
    /// each hold one entry level. The working file's mix them.
    pub row_group_size_policy: RowGroupSizePolicy,
    /// Where a row group ends.
    pub row_group: GroupCap,
}

/// Where a row group ends. Both are counted from the rows alone, so the file
/// does not depend on how they were batched, nor on the memory profile.
#[derive(Debug, Clone, Copy)]
pub(in crate::overview) struct GroupCap {
    /// Rows in one group.
    pub rows: usize,
    /// Bytes waiting in all groups that are not yet full: the largest of them
    /// then ends. Of geometry, text and binary values, plus 8 a column.
    pub bytes: u64,
}

/// Rows with everything they draw, in input order.
pub(in crate::overview) struct LevelsBatch {
    /// The source columns, in the schema given to [`LevelsWriter::create`].
    pub rows: RecordBatch,
    /// Strictly ascending, within the batch and from one batch to the next.
    pub input_rows: Vec<u64>,
    /// Per level, each row's packed geometry; null or empty where it draws
    /// nothing.
    pub geometry: Vec<BinaryArray>,
    /// Per attribute, per level. Values where a row draws nothing are
    /// dropped.
    pub attributes: Vec<Vec<ArrayRef>>,
    /// The cells each row spans over all its levels, `[xmin, ymin, xmax,
    /// ymax]` inclusive; `None` for a row that draws nowhere.
    pub extents: Vec<Option<[i64; 4]>>,
}

/// The part of a [`LevelsWriter`] that depends on no row before: it makes a
/// [`LevelsBatch`] into rows of the file. Shared, so that batches are shaped
/// side by side before the writer takes them one after the other.
pub(in crate::overview) struct RowShaper {
    layout: Layout,
    levels: Vec<FileLevel>,
    attributes: Vec<Field>,
    source_schema: SchemaRef,
    /// The source columns kept.
    keep: Vec<usize>,
    /// Source columns the geoparquet encoder reads as WKB.
    wkb_columns: Vec<(usize, String)>,
    /// The schema of the rows as they wait: kept source columns, then ours.
    schema: SchemaRef,
}

/// What [`RowShaper::shape`] makes of a batch.
pub(in crate::overview) struct ShapedRows {
    /// In [`RowShaper::schema`].
    rows: RecordBatch,
    /// Each row's entry level as an index into the file's levels (`None`:
    /// this layout leaves the row out).
    entries: Vec<Option<usize>>,
    /// What each counts for against [`GroupCap::bytes`].
    weights: Vec<u64>,
    /// Rows that draw something, per level.
    drawn: Vec<u64>,
    /// The first and last input row; `None` without rows.
    span: Option<(u64, u64)>,
}

/// What [`LevelsWriter::finish`] wrote.
#[derive(Debug, Clone, PartialEq)]
pub(in crate::overview) struct Written {
    pub meta: LevelsMeta,
    pub rows: u64,
    /// Rows that draw something, per level.
    pub drawn: Vec<u64>,
}

/// Rows waiting for their row group to fill.
#[derive(Default)]
struct Pending {
    batches: Vec<RecordBatch>,
    rows: usize,
    bytes: u64,
}

/// Batches joined into one once this many wait: a coarse level gets a few
/// rows from each batch, and every fragment carries the arrays of every
/// column.
const MAX_FRAGMENTS: usize = 64;

type Encoded = Result<(Vec<ArrowColumnChunk>, Option<GeoParquetMetadata>), String>;

pub(in crate::overview) struct LevelsWriter {
    writer: SerializedFileWriter<File>,
    factory: ArrowRowGroupWriterFactory,
    output: crate::atomic_output::PendingOutput,
    options: LevelsWriterOptions,
    meta: LevelsMeta,
    shaper: Arc<RowShaper>,
    /// The schema of the file: [`RowShaper::schema`], or what the geoparquet encoder makes
    /// of it.
    file_schema: SchemaRef,
    /// Whether waiting batches can be joined: two dictionaries need not fit
    /// one narrow key.
    joinable: bool,
    /// Per level in the product, one in the working file.
    pending: Vec<Pending>,
    inflight: VecDeque<Receiver<Encoded>>,
    groups_submitted: usize,
    geo: Option<GeoParquetMetadata>,
    /// The primary geometry and its covering, both columns of the product.
    covered: Option<(String, String)>,
    last_input_row: Option<u64>,
    rows: u64,
    drawn: Vec<u64>,
    failed: bool,
    /// The next row group's encode panics (#426).
    #[cfg(test)]
    pub(in crate::overview) panic_in_encode: bool,
}

impl LevelsWriter {
    /// The footer's `geo:overviews`, whose feature counts are not in yet.
    pub(in crate::overview) fn meta(&self) -> &LevelsMeta {
        &self.meta
    }
}

impl RowShaper {
    /// The rows `batch` adds to the file.
    ///
    /// # Errors
    ///
    /// The batch has another shape than the writer's options say, or its
    /// input rows do not ascend.
    pub(in crate::overview) fn shape(&self, batch: LevelsBatch) -> Result<ShapedRows, WriterError> {
        self.check_shape(&batch)?;
        let span = batch
            .input_rows
            .first()
            .copied()
            .zip(batch.input_rows.last().copied());
        let n = batch.input_rows.len();
        let finest = self.levels.len() - 1;
        let draws: Vec<BooleanArray> = batch
            .geometry
            .iter()
            .map(|c| {
                (0..n)
                    .map(|i| Some(c.is_valid(i) && c.value_length(i) > 0))
                    .collect()
            })
            .collect();
        let drawn = draws.iter().map(|d| d.true_count() as u64).collect();
        let first: Vec<Option<usize>> = (0..n)
            .map(|i| draws.iter().position(|d| d.value(i)))
            .collect();
        if let Some(i) = (0..n).find(|&i| first[i].is_some() != batch.extents[i].is_some()) {
            return Err(refused(format!(
                "input row {} must have an extent exactly when it draws",
                batch.input_rows[i]
            )));
        }
        let entries: Vec<Option<usize>> = match self.layout {
            Layout::Working => first,
            Layout::Product => first.iter().map(|e| Some(e.unwrap_or(finest))).collect(),
        };
        let mut columns: Vec<ArrayRef> = self
            .keep
            .iter()
            .map(|&i| batch.rows.column(i).clone())
            .collect();
        columns.push(Arc::new(Int32Array::from_iter_values(
            entries
                .iter()
                .map(|e| i32::from(self.levels[e.unwrap_or(finest)].index)),
        )));
        columns.push(Arc::new(UInt64Array::from(batch.input_rows)));
        columns.push(Arc::new(extent_column(&batch.extents)));
        let geometry = batch
            .geometry
            .into_iter()
            .enumerate()
            .map(|(level, child)| {
                let within: Vec<bool> = entries
                    .iter()
                    .map(|e| e.is_some_and(|e| e <= level))
                    .collect();
                Arc::new(with_validity(child, within)) as ArrayRef
            })
            .collect();
        columns.push(self.per_level(LEVELS_COLUMN, geometry)?);
        for (field, values) in self.attributes.iter().zip(batch.attributes) {
            let values = values
                .iter()
                .zip(&draws)
                .map(|(v, d)| arrow_select::nullif::nullif(v, &arrow_arith::boolean::not(d)?))
                .collect::<Result<_, _>>()?;
            columns.push(self.per_level(&attribute_column(field.name()), values)?);
        }
        let rows = RecordBatch::try_new(self.schema.clone(), columns)?;
        Ok(ShapedRows {
            weights: weights(&rows),
            rows,
            entries,
            drawn,
            span,
        })
    }

    fn check_shape(&self, batch: &LevelsBatch) -> Result<(), WriterError> {
        let n = batch.rows.num_rows();
        let levels = self.levels.len();
        let shaped = batch.rows.schema().fields() == self.source_schema.fields()
            && batch.input_rows.len() == n
            && batch.extents.len() == n
            && batch.geometry.len() == levels
            && batch.geometry.iter().all(|c| c.len() == n)
            && batch.attributes.len() == self.attributes.len()
            && batch
                .attributes
                .iter()
                .zip(&self.attributes)
                .all(|(levels_of, f)| {
                    levels_of.len() == levels
                        && levels_of
                            .iter()
                            .all(|a| a.len() == n && a.data_type() == f.data_type())
                });
        if !shaped {
            return Err(refused(
                "a batch does not have the file's columns and levels",
            ));
        }
        if let Some(w) = batch.input_rows.windows(2).find(|w| w[0] >= w[1]) {
            return Err(out_of_order(w[1]));
        }
        for (i, name) in &self.wkb_columns {
            check_wkb_column(batch.rows.column(*i).as_ref()).map_err(|(row, e)| {
                WriterError::GeoParquet(format!(
                    "invalid geometry in column {name:?} (input row {}): {e}",
                    batch.input_rows[row]
                ))
            })?;
        }
        Ok(())
    }

    fn per_level(&self, column: &str, children: Vec<ArrayRef>) -> Result<ArrayRef, WriterError> {
        let DataType::Struct(fields) = self.schema.field_with_name(column)?.data_type() else {
            unreachable!("a per-level column is a struct")
        };
        Ok(Arc::new(StructArray::try_new(
            fields.clone(),
            children,
            None,
        )?))
    }
}

impl From<MetaError> for WriterError {
    fn from(e: MetaError) -> Self {
        WriterError::Overview(e.to_string())
    }
}

fn out_of_order(input_row: u64) -> WriterError {
    refused(format!("input row {input_row} came out of order"))
}

fn refused(message: impl Into<String>) -> WriterError {
    WriterError::Overview(message.into())
}

/// [`fold_geo_metadata`], for columns that can be null in every row of a batch,
/// which then has an endless bbox, and hold 2D and 3D geometries, which then
/// have one of X and Y.
fn fold_group(
    acc: &mut Option<GeoParquetMetadata>,
    mut other: GeoParquetMetadata,
) -> Result<(), String> {
    for (name, column) in &mut other.columns {
        column.bbox.take_if(|b| b.iter().any(|v| !v.is_finite()));
        let folded = acc.as_mut().and_then(|a| a.columns.get_mut(name));
        if let (Some(b), Some(a)) = (&mut column.bbox, folded.and_then(|c| c.bbox.as_mut())) {
            if a.len() != b.len() {
                for bbox in [a, b].into_iter().filter(|bbox| bbox.len() == 6) {
                    *bbox = vec![bbox[0], bbox[1], bbox[3], bbox[4]];
                }
            }
        }
    }
    fold_geo_metadata(acc, other)
}

impl LevelsWriter {
    /// Start a file at `path`, which appears when [`Self::finish`] succeeds.
    ///
    /// # Errors
    ///
    /// The options or `source_schema` cannot make a file (a source column
    /// takes a [reserved](reserved_columns) name, a product has no geometry),
    /// or the file cannot be created.
    pub(in crate::overview) fn create(
        path: &Path,
        source_schema: &SchemaRef,
        options: LevelsWriterOptions,
    ) -> Result<Self, WriterError> {
        let mut meta = LevelsMeta::new(
            options.grid,
            options.levels.clone(),
            options.generalization.clone(),
        )?;
        let reserved = reserved_columns(options.attributes.iter().map(|a| a.name().as_str()));
        for f in source_schema.fields() {
            if reserved.iter().any(|r| r.eq_ignore_ascii_case(f.name())) {
                return Err(refused(format!(
                    "the source column {:?} takes the name of one the format adds; rename it",
                    f.name()
                )));
            }
        }
        let resolved = ResolvedSchema::resolve(source_schema)
            .map_err(|e| WriterError::GeoParquet(e.to_string()))?;
        let others = || options.other_geometries.iter().map(|(name, _)| name);
        let mut geometry = resolved.geometry_columns().to_vec();
        geometry.extend(others().cloned());
        let product = options.layout == Layout::Product;
        let primary = options.primary_column.as_deref();
        let primary = primary.or(resolved.geometry_name());
        if product && primary.is_none() {
            return Err(WriterError::NoGeometryColumn);
        }
        let mut covering = primary.map(covering_name_for).unwrap_or_default();
        // The encoder computes a covering of its own (§4.4).
        let replaced = source_schema
            .index_of(&covering)
            .ok()
            .filter(|&i| product && is_bbox_covering_struct(source_schema.field(i)));
        let keep: Vec<usize> = source_schema
            .fields()
            .iter()
            .enumerate()
            .filter(|(_, f)| match options.layout {
                Layout::Product => true,
                Layout::Working => {
                    !geometry.contains(f.name())
                        && !is_covering_column(f, resolved.geometry_name(), None)
                }
            })
            .map(|(i, _)| i)
            .filter(|&i| Some(i) != replaced)
            .collect();
        let mut fields: Vec<Arc<Field>> = keep
            .iter()
            .map(|&i| source_schema.fields()[i].clone())
            .collect();
        // A renamed geometry or covering that is not kept has no rename here.
        if let Some(generalization) = &mut meta.generalization {
            let renames = generalization.renamed_columns.take().map(|mut renames| {
                renames.retain(|output, _| fields.iter().any(|f| f.name() == output));
                renames
            });
            generalization.renamed_columns = renames.filter(|r| !r.is_empty());
        }
        fields.extend(
            meta.own_fields(&options.attributes)
                .into_iter()
                .map(Arc::new),
        );
        while (fields.iter()).any(|f| f.name().eq_ignore_ascii_case(&covering)) {
            covering.push('_');
        }
        let covered = primary.map(|p| (p.to_string(), covering));
        let mut metadata = source_schema.metadata().clone();
        metadata.remove(OVERVIEWS_KEY);
        let schema = Arc::new(Schema::new_with_metadata(fields, metadata));
        let file_schema = match &covered {
            Some((p, c)) if product => {
                GeoParquetRecordBatchEncoder::try_new(&schema, &geoparquet_options((p, c)))
                    .map_err(|e| WriterError::GeoParquet(e.to_string()))?
                    .target_schema()
            }
            _ => schema.clone(),
        };

        let blob_leaves = options
            .levels
            .iter()
            .map(|l| vec![LEVELS_COLUMN.to_string(), l.child()])
            .collect();
        let mut delta_leaves = vec![vec![INPUT_ROW_COLUMN.to_string()]];
        if let DataType::Struct(cells) = extent_type() {
            delta_leaves.extend(
                cells
                    .iter()
                    .map(|c| vec![EXTENT_COLUMN.into(), c.name().clone()]),
            );
        }
        let io_options = OverviewWriteOptions {
            compression: match options.codec {
                OverviewCodec::Zstd => OverviewCompression::Zstd(options.zstd_level),
                OverviewCodec::Lz4 => OverviewCompression::Lz4,
            },
            full_column_stats: options.full_column_stats,
            geometry_columns: geometry,
            covering_columns: covered.iter().map(|(_, c)| c.clone()).collect(),
            blob_leaves,
            delta_leaves,
        };
        let (file, output) = crate::atomic_output::create(path)?;
        let (writer, factory) =
            tylertoo_io::overview_writer(file, file_schema.clone(), &schema, &io_options)?
                .into_serialized_writer()?;
        let bands = if product { meta.levels.len() } else { 1 };
        Ok(Self {
            writer,
            factory,
            output,
            drawn: vec![0; meta.levels.len()],
            shaper: Arc::new(RowShaper {
                layout: options.layout,
                levels: options.levels.clone(),
                attributes: options.attributes.clone(),
                source_schema: source_schema.clone(),
                keep,
                wkb_columns: if product {
                    resolved.wkb_columns()
                } else {
                    Vec::new()
                },
                schema: schema.clone(),
            }),
            meta,
            joinable: !schema
                .flattened_fields()
                .iter()
                .any(|f| matches!(f.data_type(), DataType::Dictionary(..))),
            file_schema,
            pending: (0..bands).map(|_| Pending::default()).collect(),
            inflight: VecDeque::new(),
            groups_submitted: 0,
            geo: None,
            covered,
            last_input_row: None,
            rows: 0,
            failed: false,
            #[cfg(test)]
            panic_in_encode: false,
            options,
        })
    }

    /// What makes the rows [`Self::write`] takes.
    pub(in crate::overview) fn shaper(&self) -> Arc<RowShaper> {
        self.shaper.clone()
    }

    /// Add rows, in input order. An error leaves the writer unusable.
    ///
    /// # Errors
    ///
    /// The rows do not come after those before them, or a row group failed
    /// to encode or to be written.
    pub(in crate::overview) fn write(&mut self, rows: ShapedRows) -> Result<(), WriterError> {
        self.guarded(|w| w.write_rows(rows))
    }

    fn guarded<T>(
        &mut self,
        body: impl FnOnce(&mut Self) -> Result<T, WriterError>,
    ) -> Result<T, WriterError> {
        if self.failed {
            return Err(poisoned_writer_error());
        }
        let out = body(self);
        self.failed = out.is_err();
        out
    }

    fn write_rows(&mut self, shaped: ShapedRows) -> Result<(), WriterError> {
        let ShapedRows {
            rows,
            entries,
            weights,
            drawn,
            span,
        } = shaped;
        let Some((first, last)) = span else {
            return Ok(());
        };
        if self.last_input_row.is_some_and(|last| last >= first) {
            return Err(out_of_order(first));
        }
        self.last_input_row = Some(last);
        for (total, n) in self.drawn.iter_mut().zip(drawn) {
            *total += n;
        }
        self.rows += entries.iter().flatten().count() as u64;
        let product = self.options.layout == Layout::Product;
        let cap = self.options.row_group;
        let caps: Vec<usize> = if product {
            let zooms = || self.meta.levels.iter().map(|l| l.zoom);
            let finest = zooms().next_back().flatten();
            let policy = self.options.row_group_size_policy;
            zooms()
                .map(|zoom| effective_rg_cap(cap.rows, policy, zoom, finest))
                .collect()
        } else {
            vec![cap.rows]
        };
        // Rows of this batch bound for each band's next row group.
        let mut taken: Vec<Vec<u32>> = vec![Vec::new(); self.pending.len()];
        let mut waiting: u64 = self.pending.iter().map(|p| p.bytes).sum();
        for (row, entry) in entries.iter().enumerate() {
            let Some(entry) = *entry else { continue };
            let band = if product { entry } else { 0 };
            taken[band].push(row as u32);
            let p = &mut self.pending[band];
            p.rows += 1;
            p.bytes += weights[row];
            waiting += weights[row];
            let full = if p.rows >= caps[band] {
                Some(band)
            } else if waiting >= cap.bytes {
                (0..self.pending.len()).max_by_key(|&b| (self.pending[b].bytes, b))
            } else {
                None
            };
            if let Some(band) = full {
                waiting -= self.pending[band].bytes;
                self.take(band, &rows, &mut taken[band])?;
                self.submit(band)?;
            }
        }
        for (band, taken) in taken.iter_mut().enumerate() {
            self.take(band, &rows, taken)?;
        }
        Ok(())
    }

    /// Move rows `taken` of `rows` to `band`'s waiting ones.
    fn take(
        &mut self,
        band: usize,
        rows: &RecordBatch,
        taken: &mut Vec<u32>,
    ) -> Result<(), WriterError> {
        if taken.is_empty() {
            return Ok(());
        }
        let rows = rows_at(rows, std::mem::take(taken))?;
        let p = &mut self.pending[band];
        p.batches.push(rows);
        if self.joinable && p.batches.len() >= MAX_FRAGMENTS {
            p.batches = vec![tylertoo_io::concat_delivered(
                &self.shaper.schema,
                &p.batches,
            )?];
        }
        Ok(())
    }

    /// Hand `band`'s waiting rows to the pool as the file's next row group.
    fn submit(&mut self, band: usize) -> Result<(), WriterError> {
        let group = std::mem::take(&mut self.pending[band]);
        if group.batches.is_empty() {
            return Ok(());
        }
        while self.inflight.len() >= self.options.encode_concurrency.max(1) {
            self.append_oldest()?;
        }
        let ordinal = self.groups_submitted;
        self.groups_submitted += 1;
        let writers = self.factory.create_column_writers(ordinal)?;
        let (schema, file_schema) = (self.shaper.schema.clone(), self.file_schema.clone());
        let product = self.options.layout == Layout::Product;
        let covered = self.covered.clone().filter(|_| product);
        let (tx, rx) = bounded::<Encoded>(1);
        #[cfg(test)]
        let panics = std::mem::take(&mut self.panic_in_encode);
        rayon::spawn(move || {
            // See `catch_encode_panic`: a panic must not reach rayon (#426).
            let task = format!("overview row group {ordinal} encode");
            let encoded = catch_encode_panic(&task, move || -> Encoded {
                #[cfg(test)]
                assert!(!panics, "injected encode panic");
                let mut geo = None;
                let mut batches = group.batches;
                if let Some((primary, covering)) = &covered {
                    for batch in &mut batches {
                        let (encoded, meta) =
                            wkb_encode_chunk(&schema, (primary, covering), batch)?;
                        fold_group(&mut geo, meta)?;
                        *batch = encoded;
                    }
                }
                let chunks =
                    encode_row_group(writers, batches, &file_schema).map_err(|e| e.to_string())?;
                Ok((chunks, geo))
            })
            .unwrap_or_else(Err);
            let _ = tx.send(encoded);
        });
        self.inflight.push_back(rx);
        Ok(())
    }

    /// Append the oldest row group still encoding, waiting for it.
    fn append_oldest(&mut self) -> Result<(), WriterError> {
        let Some(rx) = self.inflight.pop_front() else {
            return Ok(());
        };
        let failure = |m: String| WriterError::Parquet(ParquetError::General(m));
        let (chunks, geo) = recv_in_pool(&rx)
            .map_err(|_| failure("a row group's encode did not run".to_string()))?
            .map_err(failure)?;
        if let Some(geo) = geo {
            fold_group(&mut self.geo, geo).map_err(WriterError::GeoParquet)?;
        }
        let mut group = self.writer.next_row_group()?;
        for chunk in chunks {
            chunk.append_to_row_group(&mut group)?;
        }
        group.close()?;
        Ok(())
    }

    /// Write the rows still waiting and the footer, and publish the file.
    ///
    /// # Errors
    ///
    /// An earlier write failed, no row draws at any level
    /// ([`WriterError::AllLevelsEmpty`]), or the file cannot be completed.
    pub(in crate::overview) fn finish(mut self) -> Result<Written, WriterError> {
        self.guarded(|w| {
            for band in 0..w.pending.len() {
                w.submit(band)?;
            }
            while !w.inflight.is_empty() {
                w.append_oldest()?;
            }
            Ok(())
        })?;
        if self.drawn.iter().all(|&n| n == 0) {
            return Err(WriterError::AllLevelsEmpty {
                expected: self.drawn.len(),
            });
        }
        for (level, &drawn) in self.meta.levels.iter_mut().zip(&self.drawn) {
            level.features = drawn;
        }
        let mut put = |key: &str, value: String| {
            self.writer
                .append_key_value_metadata(KeyValue::new(key.to_string(), value));
        };
        if let Some(geo) = &self.geo {
            let others = std::mem::take(&mut self.options.other_geometries);
            put("geo", geo_metadata_json_deterministic(geo, others)?);
        }
        put(OVERVIEWS_KEY, serde_json::to_string(&self.meta)?);
        self.writer.close()?;
        self.output.publish()?;
        Ok(Written {
            meta: self.meta,
            rows: self.rows,
            drawn: self.drawn,
        })
    }
}

/// `child` with every row in `within` valid, those that draw nothing being
/// empty, and every other row null.
fn with_validity(child: BinaryArray, within: Vec<bool>) -> BinaryArray {
    let stray =
        (0..child.len()).any(|i| child.value_length(i) > 0 && !(child.is_valid(i) && within[i]));
    if stray {
        // A null slot over bytes: copy, so that nothing reads them.
        return (0..child.len())
            .map(|i| {
                within[i].then(|| {
                    if child.is_valid(i) {
                        child.value(i)
                    } else {
                        &[]
                    }
                })
            })
            .collect();
    }
    let (offsets, values, _) = child.into_parts();
    BinaryArray::new(offsets, values, Some(NullBuffer::from(within)))
}

fn extent_column(extents: &[Option<[i64; 4]>]) -> StructArray {
    let DataType::Struct(fields) = super::extent_type() else {
        unreachable!("the extent is a struct")
    };
    let side = |i: usize| -> ArrayRef {
        Arc::new(Int64Array::from_iter_values(
            extents.iter().map(|e| e.map_or(0, |e| e[i])),
        ))
    };
    StructArray::new(
        fields,
        (0..4).map(side).collect(),
        Some(extents.iter().map(Option::is_some).collect()),
    )
}

/// The rows of `rows` at `taken`, which ascends and is not empty. A run of
/// rows shares the batch's buffers: nearly every batch of a working file is
/// cut in two by the end of a row group. Not a run under a quarter of the
/// batch, which would hold the rest of it, uncounted, until its group fills.
pub(super) fn rows_at(rows: &RecordBatch, taken: Vec<u32>) -> Result<RecordBatch, ArrowError> {
    let (first, last) = (taken[0] as usize, taken[taken.len() - 1] as usize);
    if last - first + 1 == taken.len() && taken.len() >= rows.num_rows() / 4 {
        return Ok(rows.slice(first, taken.len()));
    }
    arrow_select::take::take_record_batch(rows, &UInt32Array::from(taken))
}

/// Bytes each row counts for against [`GroupCap::bytes`].
///
/// shortcut: values inside lists, maps and source structs count nothing; add
/// them if a source with large nested values makes row groups too big.
fn weights(rows: &RecordBatch) -> Vec<u64> {
    let mut weights = vec![8 * rows.num_columns() as u64; rows.num_rows()];
    for (field, column) in rows.schema().fields().iter().zip(rows.columns()) {
        match (super::is_own_column(field), column.data_type()) {
            (true, DataType::Struct(_)) => column
                .as_struct()
                .columns()
                .iter()
                .for_each(|c| add_lengths(c, &mut weights)),
            _ => add_lengths(column, &mut weights),
        }
    }
    weights
}

fn add_lengths(column: &ArrayRef, weights: &mut [u64]) {
    if !matches!(
        column.data_type(),
        DataType::Utf8
            | DataType::LargeUtf8
            | DataType::Utf8View
            | DataType::Binary
            | DataType::LargeBinary
            | DataType::BinaryView
    ) {
        return;
    }
    let Ok(lengths) = arrow_string::length::length(column) else {
        return;
    };
    let Ok(lengths) = arrow_cast::cast(&lengths, &DataType::Int64) else {
        return;
    };
    for (w, n) in weights.iter_mut().zip(lengths.as_primitive::<Int64Type>()) {
        *w += n.unwrap_or(0).max(0) as u64;
    }
}
