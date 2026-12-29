//! Parquet writer construction and physical overview encoding policy.

use std::io::Write;

use arrow_array::RecordBatch;
use arrow_schema::{DataType, Schema, SchemaRef};
use parquet::arrow::arrow_writer::ArrowRowGroupWriterFactory;
use parquet::arrow::ArrowWriter;
use parquet::basic::{Compression, Encoding, ZstdLevel};
use parquet::errors::ParquetError;
use parquet::file::metadata::KeyValue;
use parquet::file::properties::{EnabledStatistics, WriterProperties};
use parquet::file::writer::SerializedFileWriter;
use parquet::schema::types::ColumnPath;

/// The codec of an overview file's column chunks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OverviewCompression {
    /// ZSTD at this level, validated before the file header is written.
    Zstd(i32),
    /// `LZ4_RAW`, for a temporary intermediate read once and removed. LZ4
    /// costs less CPU to encode and to decode (`tiles`: user CPU -5% on
    /// Moldova and `BR_MT`, -7% on `lines`) for a file 1.4-1.6x larger.
    /// Uncompressed saved more CPU, but its up to 4x larger file made
    /// `BR_MT`'s pass 2 disk-bound.
    Lz4,
}

/// Physical encoding options for an overview file. Level and row-group
/// boundaries remain controlled by the overview pipeline.
#[derive(Debug, Clone)]
pub struct OverviewWriteOptions {
    /// The column chunks' codec.
    pub compression: OverviewCompression,
    /// Retain statistics on geometry and string/binary properties too.
    pub full_column_stats: bool,
    /// WKB geometry columns, whose dictionary encoding is disabled.
    pub geometry_columns: Vec<String>,
    /// Generated bbox structs, whose children are spatial pruning indexes.
    pub covering_columns: Vec<String>,
    /// Nested binary leaves, by path, that get neither a dictionary nor
    /// statistics whatever `full_column_stats` says: an overview's per-level
    /// geometries, unique values nobody compares.
    pub blob_leaves: Vec<Vec<String>>,
    /// Integer leaves, by path, whose neighbours are close and seldom equal:
    /// delta encoded, without a dictionary.
    pub delta_leaves: Vec<Vec<String>>,
}

/// A Parquet batch writer constructed from this crate's encoding policy.
pub struct BatchWriter<W: Write + Send>(ArrowWriter<W>);

/// Encoded bytes a [`batch_writer`] buffers before it flushes a row group.
/// The default 1M-row group held ~0.75 GB of pages on a Moldova z12 decode
/// (#829); 128 MiB is Parquet's usual block size.
const BATCH_ROW_GROUP_BYTES: usize = 128 * 1024 * 1024;

/// Construct a default Parquet writer (used by decoded-tile export), whose
/// row groups end at 128 MiB of encoded bytes or the default row count.
/// Uncompressed, or LZ4 for a file that is kept for a while.
///
/// # Errors
///
/// Returns an error if the schema or sink cannot be written.
pub fn batch_writer<W: Write + Send>(
    sink: W,
    schema: SchemaRef,
    lz4: bool,
) -> Result<BatchWriter<W>, ParquetError> {
    let props = WriterProperties::builder()
        .set_compression(if lz4 {
            Compression::LZ4_RAW
        } else {
            Compression::UNCOMPRESSED
        })
        .set_max_row_group_bytes(Some(BATCH_ROW_GROUP_BYTES))
        .build();
    ArrowWriter::try_new(sink, schema, Some(props)).map(BatchWriter)
}

/// Construct the overview writer: the chosen codec, manual row-group boundaries, no
/// geometry/bbox dictionaries, and statistics tuned for spatial pruning.
///
/// `source_schema` describes properties before the GeoParquet encoder adds
/// covering columns; those generated columns always retain page statistics.
///
/// # Errors
///
/// Returns an error for an invalid compression level, schema or sink.
pub fn overview_writer<W: Write + Send>(
    sink: W,
    target_schema: SchemaRef,
    source_schema: &Schema,
    options: &OverviewWriteOptions,
) -> Result<BatchWriter<W>, ParquetError> {
    let props = overview_properties(options, source_schema)?;
    ArrowWriter::try_new(sink, target_schema, Some(props)).map(BatchWriter)
}

impl<W: Write + Send> BatchWriter<W> {
    /// Encode a batch, retaining row groups until explicitly flushed.
    ///
    /// # Errors
    ///
    /// Returns the underlying schema, encoding or I/O error.
    pub fn write(&mut self, batch: &RecordBatch) -> Result<(), ParquetError> {
        self.0.write(batch)
    }

    /// Bytes buffered for the row group in progress, not yet flushed.
    pub fn in_progress_size(&self) -> usize {
        self.0.in_progress_size()
    }

    /// End the row group in progress, writing its buffered rows out.
    ///
    /// # Errors
    ///
    /// Returns the underlying encoding or I/O error.
    pub fn flush(&mut self) -> Result<(), ParquetError> {
        self.0.flush()
    }

    /// Add file metadata before closing the writer.
    pub fn append_key_value_metadata(&mut self, metadata: KeyValue) {
        self.0.append_key_value_metadata(metadata);
    }

    /// Finish the file and its footer.
    ///
    /// # Errors
    ///
    /// Returns an encoding or I/O error while completing the file.
    pub fn close(self) -> Result<(), ParquetError> {
        self.0.close().map(|_| ())
    }

    /// Split the writer into its ordered sink and parallel column factory.
    /// This preserves exactly the schema, properties and embedded Arrow schema
    /// that the serial writer would use.
    ///
    /// # Errors
    ///
    /// Returns an error if the writer cannot be converted.
    pub fn into_serialized_writer(
        self,
    ) -> Result<(SerializedFileWriter<W>, ArrowRowGroupWriterFactory), ParquetError> {
        self.0.into_serialized_writer()
    }
}

fn overview_properties(
    options: &OverviewWriteOptions,
    source_schema: &Schema,
) -> Result<WriterProperties, ParquetError> {
    let compression = match options.compression {
        OverviewCompression::Zstd(level) => Compression::ZSTD(ZstdLevel::try_new(level)?),
        OverviewCompression::Lz4 => Compression::LZ4_RAW,
    };
    let mut builder = WriterProperties::builder()
        .set_compression(compression)
        .set_max_row_group_row_count(Some(usize::MAX))
        .set_statistics_enabled(EnabledStatistics::Page);

    for geom in &options.geometry_columns {
        builder = builder.set_column_dictionary_enabled(ColumnPath::from(geom.clone()), false);
    }
    for covering in &options.covering_columns {
        for child in ["xmin", "ymin", "xmax", "ymax"] {
            builder = builder.set_column_dictionary_enabled(
                ColumnPath::from(vec![covering.clone(), child.to_string()]),
                false,
            );
        }
    }
    for leaf in &options.blob_leaves {
        let path = ColumnPath::from(leaf.clone());
        builder = builder
            .set_column_dictionary_enabled(path.clone(), false)
            .set_column_statistics_enabled(path, EnabledStatistics::None);
    }
    for leaf in &options.delta_leaves {
        let path = ColumnPath::from(leaf.clone());
        builder = builder
            .set_column_dictionary_enabled(path.clone(), false)
            .set_column_encoding(path, Encoding::DELTA_BINARY_PACKED);
    }
    if !options.full_column_stats {
        for field in source_schema.fields() {
            let is_geometry = options.geometry_columns.contains(field.name());
            let is_string_or_binary = matches!(
                field.data_type(),
                DataType::Utf8
                    | DataType::LargeUtf8
                    | DataType::Utf8View
                    | DataType::Binary
                    | DataType::LargeBinary
                    | DataType::BinaryView
            );
            if is_geometry || is_string_or_binary {
                builder = builder.set_column_statistics_enabled(
                    ColumnPath::from(field.name().clone()),
                    EnabledStatistics::None,
                );
            }
        }
    }
    Ok(builder.build())
}
