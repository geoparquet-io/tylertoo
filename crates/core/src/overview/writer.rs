//! What an overview file's writer needs beside its layout
//! ([`super::levels::writer`]): the options' types, the reserved column
//! names, and the parallel WKB and Parquet encodes with their `geo` footer.

use std::panic::AssertUnwindSafe;
use std::time::Duration;

use arrow_array::RecordBatch;
use arrow_schema::{DataType, Field, Schema, SchemaRef};
use crossbeam_channel::{Receiver, RecvError, RecvTimeoutError};
use tylertoo_io::ParquetError;
use tylertoo_io::{compute_leaves, ArrowColumnChunk, ArrowColumnWriter};

use geoparquet::metadata::GeoParquetMetadata;
use geoparquet::writer::{
    GeoParquetRecordBatchEncoder, GeoParquetWriterEncoding, GeoParquetWriterOptions,
    GeoParquetWriterOptionsBuilder,
};

/// Name of the mandatory level column (§4.1).
pub const LEVEL_COLUMN: &str = "level";

/// The overview's optional `input_row` column (#768): each row's position
/// in the convert's input, counted over every part and row group in file
/// order (pruned ones too), so a shard numbers a row as the whole build
/// does. Export ranks points by it (`export::point_rank`); it is never
/// published as a property.
pub(crate) const INPUT_ROW_COLUMN: &str = "input_row";

/// Field metadata key the convert puts on its own `input_row` column.
/// Without it, a column of that name is a user property: published, and
/// never taken for a rank.
pub(crate) const INPUT_ROW_MARKER: &str = "tylertoo:input_row";

/// Whether `field` is the convert's own `input_row` column
/// ([`INPUT_ROW_MARKER`]).
pub(crate) fn is_input_row_column(field: &arrow_schema::Field) -> bool {
    field.name() == INPUT_ROW_COLUMN && field.metadata().contains_key(INPUT_ROW_MARKER)
}

/// Whether `field` is one of the columns an overview reserves for itself and
/// never publishes: `level` (case-insensitively, as the collision renames
/// match it) or the convert's `input_row` ([`is_input_row_column`]).
pub(crate) fn is_unpublished_column(field: &arrow_schema::Field) -> bool {
    field.name().eq_ignore_ascii_case(LEVEL_COLUMN)
        || is_input_row_column(field)
        || super::levels::is_own_column(field)
}

/// Default ZSTD compression level (spec §4.5 recommends ZSTD).
pub const DEFAULT_ZSTD_LEVEL: i32 = 3;

/// The codec of an overview file's column chunks.
///
/// ZSTD at [`DEFAULT_ZSTD_LEVEL`], or LZ4 (`LZ4_RAW`) for a
/// temporary intermediate (`tiles --temp-compression`). LZ4 saves 5-7% of a `tiles`
/// run's user CPU for a file 1.4-1.6x larger.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
#[cfg_attr(feature = "cli", derive(clap::ValueEnum))]
pub enum OverviewCodec {
    // No doc comments: clap would print them as per-value help.
    Lz4,
    Zstd,
}

/// Default maximum row-group size in rows (§4.5, configurable).
pub const DEFAULT_MAX_ROW_GROUP_SIZE: usize = 10_000;

/// How the per-level row-group cap is derived from `max_row_group_size`
/// (issue #202).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum RowGroupSizePolicy {
    /// Every level uses `max_row_group_size` as its cap (the shipped default).
    #[default]
    Constant,
    /// The cap **doubles per zoom step below the finest level's zoom**:
    /// `cap(level) = max_row_group_size << (finest_zoom − level_zoom)`,
    /// saturating. Rationale: a viewport rendered at zoom `z` covers ~4× the
    /// ground area of one at `z+1`, so the coarser a level is, the larger the
    /// slice of its band any real viewport reads anyway — bigger row groups
    /// there cost little pruning but cut request round trips. The finest
    /// level keeps the exact `max_row_group_size` cap for tight
    /// bbox pruning. Levels without zoom metadata fall back to the base cap.
    ZoomScaled,
}

impl RowGroupSizePolicy {
    /// The CLI / Python spelling, the inverse of [`FromStr`](std::str::FromStr).
    pub fn as_str(self) -> &'static str {
        match self {
            RowGroupSizePolicy::Constant => "constant",
            RowGroupSizePolicy::ZoomScaled => "zoom-scaled",
        }
    }
}

/// The spelling [`RowGroupSizePolicy::as_str`] gives.
impl std::fmt::Display for RowGroupSizePolicy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for RowGroupSizePolicy {
    type Err = String;

    /// Parse the CLI / Python spelling (constant|zoom-scaled), case-sensitively.
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "constant" => Ok(RowGroupSizePolicy::Constant),
            "zoom-scaled" => Ok(RowGroupSizePolicy::ZoomScaled),
            other => Err(format!(
                "invalid row group size policy '{other}' (constant|zoom-scaled)"
            )),
        }
    }
}

/// Errors writing an overview file.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum WriterError {
    /// Underlying parquet error.
    #[error("parquet error: {}", crate::input::parquet_error_detail(.0))]
    // #437: hidden, so the third-party payload type is not stable API.
    #[doc(hidden)]
    Parquet(#[source] tylertoo_io::ParquetError),
    /// Arrow error (e.g. building a record batch).
    #[error("arrow error: {0}")]
    // #437: hidden, so the third-party payload type is not stable API.
    #[doc(hidden)]
    Arrow(#[source] arrow_schema::ArrowError),
    /// I/O error.
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    /// JSON serialization error for the footer metadata.
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),
    /// The geoparquet encoder failed (metadata / covering generation).
    #[error("geoparquet encoder error: {0}")]
    GeoParquet(String),
    /// The levels, columns or rows given cannot make a feature-once overview.
    #[error("{0}")]
    Overview(String),
    /// The source schema has no geometry column (no geoarrow-extension field).
    #[error("source schema has no geometry column")]
    NoGeometryColumn,
    /// Every declared level was empty: nothing was written, so no valid
    /// overview file can be produced (`levels` MUST be non-empty, §3.3).
    #[error(
        "all {expected} declared level(s) were empty — no output rows at any \
         level (empty input, or every feature dropped at every scale)"
    )]
    #[non_exhaustive]
    AllLevelsEmpty {
        /// Levels declared in the options.
        expected: usize,
    },
}

#[doc(hidden)]
impl From<arrow_schema::ArrowError> for WriterError {
    fn from(e: arrow_schema::ArrowError) -> Self {
        WriterError::Arrow(e)
    }
}

#[doc(hidden)]
impl From<tylertoo_io::ParquetError> for WriterError {
    fn from(e: tylertoo_io::ParquetError) -> Self {
        WriterError::Parquet(e)
    }
}

/// One in-flight WKB-encode chunk (#304): the GeoParquet-encoded batch plus
/// the task-local encoder's `geo` covering contribution (per-column bbox +
/// geometry types), to be folded on the writer thread in submission order.
/// The error is stringly-typed because `GeoArrowError` is produced inside the
/// Rayon task.
pub(super) type WkbEncodeResult = Result<(RecordBatch, GeoParquetMetadata), String>;

/// The error a writer returns once an encode has failed (#426).
pub(super) fn poisoned_writer_error() -> WriterError {
    WriterError::Parquet(ParquetError::General(
        "writer is poisoned by a previous encode-task failure; \
         no further writes are accepted"
            .to_string(),
    ))
}

/// Wait for a task this writer handed to rayon, without starving it.
///
/// Off the pool (the CLI's main thread) this is a plain blocking `recv`.
/// On a pool worker, which is where the writer runs when a library caller
/// converts inside `pool.install` or a rayon-parallel loop, a blocking
/// `recv` parks the worker the spawned task may be queued behind: with one
/// thread nothing ever ran it (`tests/rayon_pool_reentry.rs`). So the
/// worker runs queued pool work while it waits, and naps briefly only when
/// the pool has none (the task is running on another worker).
pub(super) fn recv_in_pool<T>(rx: &Receiver<T>) -> Result<T, RecvError> {
    if rayon::current_thread_index().is_none() {
        return rx.recv();
    }
    loop {
        match rx.recv_timeout(Duration::ZERO) {
            Ok(value) => return Ok(value),
            Err(RecvTimeoutError::Disconnected) => return Err(RecvError),
            Err(RecvTimeoutError::Timeout) => {
                if rayon::yield_now() != Some(rayon::Yield::Executed) {
                    match rx.recv_timeout(Duration::from_millis(1)) {
                        Ok(value) => return Ok(value),
                        Err(RecvTimeoutError::Disconnected) => return Err(RecvError),
                        Err(RecvTimeoutError::Timeout) => {}
                    }
                }
            }
        }
    }
}

/// Run one detached encode task's body, turning a panic into an error string
/// instead of letting it escape into rayon-core (#426).
///
/// `rayon::spawn` jobs are *detached*: rayon-core runs them under
/// `Registry::catch_unwind`, which — with no `panic_handler` on the pool, and
/// the global pool has none — drops an `AbortIfPanic` guard and calls
/// `process::abort()`. A panicking encode task would therefore SIGABRT the
/// whole process: no unwind, no destructors (temp spools and part-files left
/// behind), and no error for the caller to report. Installing a global
/// `panic_handler` would fix it for the pool, but this is a library: the
/// global Rayon pool belongs to the host application (CLI, Python, or an
/// embedder), so we keep the panic inside our own task instead.
///
/// The caught payload is delivered over the very channel the encode's `Err`
/// travels on, so it surfaces as an ordinary [`WriterError`] from
/// the writer's next call and every caller's `Drop` runs.
///
/// `AssertUnwindSafe` is sound here: the task body owns everything it touches
/// (the column writers, batches, and schema handles moved into the spawn) and
/// shares nothing mutable with the writer thread — its only channel back is
/// the result `Sender`, which carries this error. Any partially-built state is
/// dropped with the task; nothing observes it afterwards.
pub(super) fn catch_encode_panic<T>(task: &str, body: impl FnOnce() -> T) -> Result<T, String> {
    std::panic::catch_unwind(AssertUnwindSafe(body)).map_err(|payload| {
        let detail = if let Some(msg) = payload.downcast_ref::<&'static str>() {
            (*msg).to_string()
        } else if let Some(msg) = payload.downcast_ref::<String>() {
            msg.clone()
        } else {
            "non-string panic payload".to_string()
        };
        format!("{task} panicked: {detail}")
    })
}

/// Encode one row group's Arrow columns into Parquet [`ArrowColumnChunk`]s
/// (dictionary/RLE/delta + ZSTD compression) — the CPU-heavy step run on the
/// Rayon pool (#296). `batches` are the row group's target-schema slices in row
/// order; `target_schema` maps each column to its leaf writer(s) via
/// [`compute_leaves`].
///
/// Columns are encoded serially within a row group (the WKB geometry column
/// dominates and is a single leaf, so intra-group column parallelism would not
/// help); the win comes from many row groups encoding concurrently. Feeding
/// batch-by-batch, resetting the writer iterator per batch, matches how
/// `ArrowRowGroupWriter` feeds the same writers internally, so the produced
/// column chunks — and their row order — are identical to a serial encode.
pub(super) fn encode_row_group(
    mut writers: Vec<ArrowColumnWriter>,
    batches: Vec<RecordBatch>,
    target_schema: &Schema,
) -> Result<Vec<ArrowColumnChunk>, ParquetError> {
    for batch in &batches {
        // One writer per leaf column, consumed in field → leaf order (the order
        // `create_column_writers` built them in).
        let mut writer_iter = writers.iter_mut();
        for (col_idx, field) in target_schema.fields().iter().enumerate() {
            for leaf in compute_leaves(field, batch.column(col_idx))? {
                writer_iter
                    .next()
                    .expect("one ArrowColumnWriter per leaf column")
                    .write(&leaf)?;
            }
        }
    }
    writers.into_iter().map(|w| w.close()).collect()
}

/// The geoparquet encoder options every overview encoder shares: WKB encoding
/// (GeoParquet 1.0/1.1-safe), bbox covering generation (§4.4), and the pinned
/// `LevelsWriterOptions::primary_column`.
pub(super) fn geoparquet_options(primary_column: Option<&str>) -> GeoParquetWriterOptions {
    let builder = GeoParquetWriterOptionsBuilder::default()
        .set_encoding(GeoParquetWriterEncoding::WKB)
        .set_generate_covering(true);
    match primary_column {
        Some(name) => builder.set_primary_column(name.to_string()),
        None => builder,
    }
    .build()
}

/// One WKB-encode task (#304): GeoParquet-encode one chunk with a task-local
/// encoder, returning the encoded rows plus the chunk's `geo` covering
/// contribution for the writer thread to fold in submission order. Runs on
/// the Rayon pool.
pub(super) fn wkb_encode_chunk(
    augmented_schema: &SchemaRef,
    primary_column: Option<&str>,
    chunk: &RecordBatch,
) -> WkbEncodeResult {
    // Identical options to the writer's shared encoder,
    // so every task-local encoder derives the identical target schema and
    // per-column encoding. The encode itself is a pure per-row transform (WKB
    // bytes + covering bbox per row), so chunk outputs match a serial encode.
    let gpq_options = geoparquet_options(primary_column);
    let mut encoder = GeoParquetRecordBatchEncoder::try_new(augmented_schema, &gpq_options)
        .map_err(|e| e.to_string())?;
    let encoded = encoder
        .encode_record_batch(chunk)
        .map_err(|e| e.to_string())?;
    Ok((encoded, encoder.into_geoparquet_metadata()))
}

/// Re-align an encoded chunk to the writer's target schema, if needed.
///
/// Task-local encoders rebuild the output schema from scratch; with a single
/// geometry column the result is identical to the writer's, but with several
/// geometry columns the generated covering columns can be appended in a
/// different order (`HashMap` iteration inside the geoparquet metadata
/// builder). Row-group encoding maps columns to parquet leaves positionally
/// against the writer's `target_schema`, so reorder by (unique) field name
/// when the layouts differ.
pub(super) fn align_to_target_schema(
    encoded: RecordBatch,
    target: &SchemaRef,
) -> Result<RecordBatch, WriterError> {
    if encoded.schema().as_ref() == target.as_ref() {
        return Ok(encoded);
    }
    let src = encoded.schema();
    let columns = target
        .fields()
        .iter()
        .map(|f| Ok(encoded.column(src.index_of(f.name())?).clone()))
        .collect::<Result<Vec<_>, arrow_schema::ArrowError>>()?;
    Ok(RecordBatch::try_new(target.clone(), columns)?)
}

/// Fold one chunk's `geo` covering contribution into the accumulator (#304):
/// per-column bbox union (element-wise min over the first half, max over the
/// second — the same update [`GeoParquetMetadata::try_update`] performs) and
/// geometry-type set union — exactly the two pieces of state the serial
/// encoder accumulates across batches. All other fields (encoding, CRS,
/// covering paths, edges) are constants of the schema + options, identical in
/// every chunk's metadata; the first fold seeds them.
pub(crate) fn fold_geo_metadata(
    acc: &mut Option<GeoParquetMetadata>,
    other: GeoParquetMetadata,
) -> Result<(), String> {
    let acc = match acc {
        None => {
            *acc = Some(other);
            return Ok(());
        }
        Some(acc) => acc,
    };
    for (name, other_col) in other.columns {
        let col = acc
            .columns
            .get_mut(&name)
            .ok_or_else(|| format!("geo metadata column {name} missing from accumulator"))?;
        col.geometry_types.extend(other_col.geometry_types);
        match (col.bbox.as_mut(), other_col.bbox) {
            (Some(a), Some(b)) => {
                if a.len() != b.len() {
                    return Err(format!(
                        "geo bbox dimension mismatch for column {name}: {} vs {}",
                        a.len(),
                        b.len()
                    ));
                }
                // `[mins..., maxs...]`: length 4 = `[xmin, ymin, xmax, ymax]`,
                // length 6 = `[xmin, ymin, zmin, xmax, ymax, zmax]`. Each
                // corner is added as a coordinate, as the serial encoder's
                // `BoundingRect::add_rect` does: for a chunk with no
                // coordinates (`[inf.., -inf..]`) that differs from a
                // min/max union, and the serial result is the contract.
                let half = a.len() / 2;
                for corner in [&b[..half], &b[half..]] {
                    for (i, &v) in corner.iter().enumerate() {
                        if v < a[i] {
                            a[i] = v;
                        }
                        if v > a[half + i] {
                            a[half + i] = v;
                        }
                    }
                }
            }
            (None, Some(b)) => col.bbox = Some(b),
            (_, None) => {}
        }
    }
    Ok(())
}

/// Serialize the footer `geo` metadata deterministically (#508).
///
/// [`GeoParquetColumnMetadata::geometry_types`] is a `HashSet` (external
/// `geoparquet` crate); its default `Serialize` impl emits a JSON array in
/// hash-iteration order, which varies **run to run** — two byte-identical
/// conversions of the same mixed-geometry input produced footers differing
/// by exactly the `geometry_types` array's element order. Round-tripping
/// through [`serde_json::Value`] first sorts every column's `geometry_types`
/// array alphabetically before the final string encode, so the same input
/// always produces the same footer bytes.
///
/// Used by [`crate::decode`] too: the decode writer emits its own GeoParquet
/// footer, and a decoded archive is the common MIXED-geometry case (points,
/// lines and polygons from one PMTiles archive all land in one file), so it
/// is if anything more exposed to the flip than the overview writer is.
///
/// (`columns` itself is a `HashMap`, but `serde_json::Value`'s map type is a
/// `BTreeMap` under this crate's default feature set — `to_value` already
/// sorts column names by key. The explicit `sort_all_objects` below makes that
/// independent of the feature set: enabling `serde_json/preserve_order`
/// anywhere in the dependency graph would silently switch `Value::Object` to
/// an insertion-ordered map and put the `HashMap`'s order straight back into
/// the footer. The `BTreeMap` default is the backup explanation, not the
/// guarantee.)
pub(crate) fn geo_metadata_json_deterministic(
    geo_meta: &GeoParquetMetadata,
) -> Result<String, WriterError> {
    let mut value = serde_json::to_value(geo_meta)?;
    value.sort_all_objects();
    if let Some(cols) = value.get_mut("columns").and_then(|c| c.as_object_mut()) {
        for col in cols.values_mut() {
            if let Some(types) = col.get_mut("geometry_types").and_then(|t| t.as_array_mut()) {
                types.sort_by(|a, b| a.as_str().cmp(&b.as_str()));
            }
        }
    }
    Ok(serde_json::to_string(&value)?)
}

/// Whether `field` is a bbox-covering struct: a `Struct` whose child field
/// names are exactly `{xmin, ymin, xmax, ymax}` (case-insensitive). Used to
/// recognise (and drop) a pre-existing covering column that would collide with
/// the encoder's generated one (§4.4), without touching unrelated struct
/// attributes that merely share the covering's *name*.
pub(crate) fn is_bbox_covering_struct(field: &Field) -> bool {
    match field.data_type() {
        DataType::Struct(children) => {
            if children.len() != 4 {
                return false;
            }
            let mut names: Vec<String> = children.iter().map(|c| c.name().to_lowercase()).collect();
            names.sort();
            names == ["xmax", "xmin", "ymax", "ymin"]
        }
        _ => false,
    }
}

/// Whether `field` is the geometry's bbox covering rather than a property.
///
/// A covering is a `{xmin, ymin, xmax, ymax}` struct
/// ([`is_bbox_covering_struct`]) that ALSO satisfies any of: its name is the
/// one the file's `geo` metadata declares (`declared`); its name is a default
/// spelling (`covering_name_for(geom)`, `<geom>_bbox`, `bbox`); or its four
/// children are floats. The last rule is what catches a file with no `geo`
/// metadata whose covering was named `geometry_bbox` (the madagascar
/// fixture): before it, that struct was JSON-encoded into every feature as a
/// ~60-byte unique string, which the tippecanoe parity gate flagged as +12%
/// bytes at every zoom. A four-float struct of exactly that shape is never a
/// real property.
///
/// Shared by the export's property set and the convert-time property
/// selection (#401), so neither offers the covering as a property.
pub(crate) fn is_covering_column(
    field: &Field,
    geom: Option<&str>,
    declared: Option<&str>,
) -> bool {
    if !is_bbox_covering_struct(field) {
        return false;
    }
    let name = field.name().as_str();
    if declared == Some(name) || name == "bbox" {
        return true;
    }
    if let Some(geom) = geom {
        if name == covering_name_for(geom) || name == format!("{geom}_bbox") {
            return true;
        }
    }
    match field.data_type() {
        DataType::Struct(children) => children
            .iter()
            .all(|c| matches!(c.data_type(), DataType::Float32 | DataType::Float64)),
        _ => false,
    }
}

/// Covering column name the encoder will produce for a geometry column, per its
/// default rule (`bbox` for `geometry`/`geography`, else `{name}_bbox`).
pub(crate) fn covering_name_for(column_name: &str) -> String {
    if column_name == crate::resolved_schema::DEFAULT_GEOMETRY_COLUMN || column_name == "geography"
    {
        "bbox".to_string()
    } else {
        format!("{column_name}_bbox")
    }
}

/// Effective row-group cap for one level under a [`RowGroupSizePolicy`]
/// (#202). `Constant` (and any level/file without zoom metadata) returns the
/// base cap; `ZoomScaled` doubles it per zoom step below the finest level's
/// zoom, saturating at `usize::MAX`.
pub(super) fn effective_rg_cap(
    base: usize,
    policy: RowGroupSizePolicy,
    level_zoom: Option<u8>,
    finest_zoom: Option<u8>,
) -> usize {
    match (policy, level_zoom, finest_zoom) {
        (RowGroupSizePolicy::ZoomScaled, Some(z), Some(zmax)) if z < zmax => {
            let steps = u32::from(zmax - z);
            if steps >= usize::BITS {
                usize::MAX
            } else {
                base.saturating_mul(1usize << steps)
            }
        }
        _ => base,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn geo_meta_from_json(json: &str) -> GeoParquetMetadata {
        serde_json::from_str(json).unwrap()
    }

    /// Sorted string forms of a column's geometry types (the set has no
    /// deterministic iteration order).
    fn sorted_geometry_types(meta: &GeoParquetMetadata, column: &str) -> Vec<String> {
        let mut types: Vec<String> = meta.columns[column]
            .geometry_types
            .iter()
            .map(|t| {
                serde_json::to_value(t)
                    .unwrap()
                    .as_str()
                    .unwrap()
                    .to_string()
            })
            .collect();
        types.sort();
        types
    }

    /// #304: folding per-chunk geo metadata must union bboxes (min/max) and
    /// geometry-type sets exactly as the serial encoder's cross-batch
    /// accumulation does.
    #[test]
    fn fold_geo_metadata_unions_bbox_and_geometry_types() {
        let a = geo_meta_from_json(
            r#"{"version":"1.1.0","primary_column":"geometry","columns":{"geometry":{"encoding":"WKB","geometry_types":["Point"],"bbox":[0.0,-1.0,2.0,3.0]}}}"#,
        );
        let b = geo_meta_from_json(
            r#"{"version":"1.1.0","primary_column":"geometry","columns":{"geometry":{"encoding":"WKB","geometry_types":["Polygon","Point"],"bbox":[-5.0,0.0,1.0,7.0]}}}"#,
        );

        let mut acc: Option<GeoParquetMetadata> = None;
        fold_geo_metadata(&mut acc, a).unwrap();
        fold_geo_metadata(&mut acc, b).unwrap();
        let acc = acc.unwrap();

        assert_eq!(
            acc.columns["geometry"].bbox.as_deref(),
            Some(&[-5.0, -1.0, 2.0, 7.0][..]),
            "2D bbox union is element-wise min/min/max/max"
        );
        assert_eq!(
            sorted_geometry_types(&acc, "geometry"),
            ["Point", "Polygon"]
        );
    }

    /// #304: fold edge cases — first fold seeds the accumulator; a missing
    /// bbox on either side never erases the other; 3D (length-6) bboxes union
    /// as mins-then-maxs; mismatched bbox lengths are an error.
    #[test]
    fn fold_geo_metadata_edge_cases() {
        let with_bbox = |bbox: &str| {
            geo_meta_from_json(&format!(
                r#"{{"version":"1.1.0","primary_column":"geometry","columns":{{"geometry":{{"encoding":"WKB","geometry_types":[],"bbox":{bbox}}}}}}}"#,
            ))
        };
        let without_bbox = geo_meta_from_json(
            r#"{"version":"1.1.0","primary_column":"geometry","columns":{"geometry":{"encoding":"WKB","geometry_types":[]}}}"#,
        );

        // (Some, None) keeps the accumulated bbox.
        let mut acc = None;
        fold_geo_metadata(&mut acc, with_bbox("[0.0,0.0,1.0,1.0]")).unwrap();
        fold_geo_metadata(&mut acc, without_bbox.clone()).unwrap();
        assert_eq!(
            acc.as_ref().unwrap().columns["geometry"].bbox.as_deref(),
            Some(&[0.0, 0.0, 1.0, 1.0][..])
        );

        // (None, Some) adopts the incoming bbox.
        let mut acc = None;
        fold_geo_metadata(&mut acc, without_bbox).unwrap();
        fold_geo_metadata(&mut acc, with_bbox("[0.0,0.0,1.0,1.0]")).unwrap();
        assert_eq!(
            acc.as_ref().unwrap().columns["geometry"].bbox.as_deref(),
            Some(&[0.0, 0.0, 1.0, 1.0][..])
        );

        // 3D bbox: [xmin, ymin, zmin, xmax, ymax, zmax] — first half mins,
        // second half maxs.
        let mut acc = None;
        fold_geo_metadata(&mut acc, with_bbox("[0.0,0.0,0.0,1.0,1.0,1.0]")).unwrap();
        fold_geo_metadata(&mut acc, with_bbox("[-1.0,2.0,-3.0,0.5,4.0,0.0]")).unwrap();
        assert_eq!(
            acc.as_ref().unwrap().columns["geometry"].bbox.as_deref(),
            Some(&[-1.0, 0.0, -3.0, 1.0, 4.0, 1.0][..])
        );

        // Mismatched bbox lengths cannot be unioned.
        let mut acc = None;
        fold_geo_metadata(&mut acc, with_bbox("[0.0,0.0,1.0,1.0]")).unwrap();
        assert!(fold_geo_metadata(&mut acc, with_bbox("[0.0,0.0,0.0,1.0,1.0,1.0]")).is_err());
    }

    /// Each rule of [`is_covering_column`] on its own (#401 mutation gaps):
    /// integer children defeat the float rule, so a name rule must carry
    /// the verdict, and a custom name defeats every name rule, so the float
    /// rule must.
    #[test]
    fn is_covering_column_rules_each_decide_alone() {
        let bbox = |name: &str, dt: DataType| {
            Field::new(
                name,
                DataType::Struct(
                    ["xmin", "ymin", "xmax", "ymax"]
                        .iter()
                        .map(|c| Field::new(*c, dt.clone(), true))
                        .collect(),
                ),
                true,
            )
        };
        let geom = Some("geometry");

        // `<geom>_bbox` alone: `covering_name_for("geometry")` is `bbox`.
        assert!(is_covering_column(
            &bbox("geometry_bbox", DataType::Int32),
            geom,
            None
        ));
        // `covering_name_for(geom)` alone, for a non-default geometry name.
        assert!(is_covering_column(
            &bbox("geom_bbox", DataType::Int32),
            Some("geom"),
            None
        ));
        // The declared name alone.
        assert!(is_covering_column(
            &bbox("extent", DataType::Int32),
            geom,
            Some("extent")
        ));
        // The float rule alone: no name rule matches `extent`.
        assert!(is_covering_column(
            &bbox("extent", DataType::Float64),
            geom,
            None
        ));
        assert!(is_covering_column(
            &bbox("extent", DataType::Float32),
            geom,
            None
        ));
        // No rule matches: an integer struct under a custom name.
        assert!(!is_covering_column(
            &bbox("extent", DataType::Int32),
            geom,
            None
        ));
        assert!(!is_covering_column(
            &bbox("extent", DataType::Int32),
            None,
            None
        ));
        // Not covering-shaped at all, whatever the name.
        assert!(!is_covering_column(
            &Field::new("bbox", DataType::Utf8, true),
            geom,
            Some("bbox")
        ));
    }

    #[test]
    fn effective_rg_cap_scales_with_zoom_distance() {
        use RowGroupSizePolicy::{Constant, ZoomScaled};
        // Constant: the base cap regardless of zooms.
        assert_eq!(effective_rg_cap(4, Constant, Some(2), Some(4)), 4);
        // ZoomScaled: doubles per zoom step below the finest level's zoom.
        assert_eq!(effective_rg_cap(4, ZoomScaled, Some(4), Some(4)), 4);
        assert_eq!(effective_rg_cap(4, ZoomScaled, Some(3), Some(4)), 8);
        assert_eq!(effective_rg_cap(4, ZoomScaled, Some(2), Some(4)), 16);
        // Missing zoom metadata falls back to the base cap.
        assert_eq!(effective_rg_cap(4, ZoomScaled, None, Some(4)), 4);
        assert_eq!(effective_rg_cap(4, ZoomScaled, Some(2), None), 4);
        // Saturates instead of overflowing on absurd zoom spans.
        assert_eq!(
            effective_rg_cap(usize::MAX / 2, ZoomScaled, Some(0), Some(30)),
            usize::MAX
        );
    }
}
