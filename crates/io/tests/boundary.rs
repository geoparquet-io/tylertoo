use std::sync::Arc;

use arrow_array::{BinaryArray, Int32Array, RecordBatch, StringArray, StructArray, UInt64Array};
use arrow_schema::{DataType, Field, Fields, Schema};
use parquet::basic::Encoding;
use tylertoo_io::{open_parquet, overview_writer, OverviewCompression, OverviewWriteOptions};

#[test]
fn overview_writer_preserves_pruning_statistics_and_manual_row_groups() {
    let schema = Arc::new(Schema::new(vec![
        Field::new("shape", DataType::Binary, false),
        Field::new("name", DataType::Utf8, false),
        Field::new("level", DataType::Int32, false),
    ]));
    let batch = RecordBatch::try_new(
        schema.clone(),
        vec![
            Arc::new(BinaryArray::from(vec![b"wkb".as_slice(); 3])),
            Arc::new(StringArray::from(vec!["a", "b", "c"])),
            Arc::new(Int32Array::from(vec![0, 0, 1])),
        ],
    )
    .unwrap();
    for full_column_stats in [false, true] {
        let options = OverviewWriteOptions {
            blob_leaves: Vec::new(),
            compression: OverviewCompression::Zstd(3),
            full_column_stats,
            geometry_columns: vec!["shape".into()],
            covering_columns: vec!["shape_bbox".into()],
            delta_leaves: vec![],
        };
        let mut file = tempfile::tempfile().unwrap();
        let mut writer = overview_writer(&mut file, schema.clone(), &schema, &options).unwrap();
        writer.write(&batch).unwrap();
        writer.close().unwrap();
        let source = open_parquet(file).unwrap();
        let metadata = source.metadata();
        assert_eq!(metadata.num_row_groups(), 1);
        let group = metadata.row_group(0);
        assert_eq!(group.column(0).statistics().is_some(), full_column_stats);
        assert_eq!(group.column(1).statistics().is_some(), full_column_stats);
        assert!(group.column(2).statistics().is_some());
        assert_eq!(group.num_rows(), 3);
        assert_eq!(source.build().unwrap().next().unwrap().unwrap(), batch);
    }
}

/// #840: an overview's per-level geometries are children of one struct, and
/// a setting on the top-level column does not reach them.
#[test]
fn overview_writer_leaves_blob_children_plain() {
    let child = || BinaryArray::from(vec![b"same".as_slice(); 100]);
    let fields: Fields = ["l0", "l1"]
        .map(|n| Field::new(n, DataType::Binary, true))
        .to_vec()
        .into();
    let schema = Arc::new(Schema::new(vec![Field::new(
        "levels",
        DataType::Struct(fields.clone()),
        false,
    )]));
    let column = StructArray::new(fields, vec![Arc::new(child()), Arc::new(child())], None);
    let batch = RecordBatch::try_new(schema.clone(), vec![Arc::new(column)]).unwrap();
    let options = OverviewWriteOptions {
        blob_leaves: vec![vec!["levels".into(), "l0".into()]],
        compression: OverviewCompression::Lz4,
        full_column_stats: true,
        geometry_columns: vec![],
        covering_columns: vec![],
        delta_leaves: vec![],
    };
    let mut file = tempfile::tempfile().unwrap();
    let mut writer = overview_writer(&mut file, schema.clone(), &schema, &options).unwrap();
    writer.write(&batch).unwrap();
    writer.close().unwrap();
    let source = open_parquet(file).unwrap();
    let group = source.metadata().row_group(0);
    let plain = |i: usize| {
        let c = group.column(i);
        (
            c.dictionary_page_offset().is_none(),
            c.statistics().is_none(),
        )
    };
    assert_eq!(plain(0), (true, true), "the blob child");
    assert_eq!(plain(1), (false, false), "its unlisted sibling");
}

/// #870: a dictionary of numbers that hardly repeat overflows and is written
/// for nothing.
#[test]
fn overview_writer_delta_encodes_the_leaves_it_is_told_to() {
    let schema = Arc::new(Schema::new(vec![
        Field::new("row", DataType::UInt64, false),
        Field::new("other", DataType::UInt64, false),
    ]));
    let column = || Arc::new(UInt64Array::from_iter_values(0..100));
    let batch = RecordBatch::try_new(schema.clone(), vec![column(), column()]).unwrap();
    let options = OverviewWriteOptions {
        blob_leaves: vec![],
        compression: OverviewCompression::Lz4,
        full_column_stats: false,
        geometry_columns: vec![],
        covering_columns: vec![],
        delta_leaves: vec![vec!["row".into()]],
    };
    let mut file = tempfile::tempfile().unwrap();
    let mut writer = overview_writer(&mut file, schema.clone(), &schema, &options).unwrap();
    writer.write(&batch).unwrap();
    writer.close().unwrap();
    let source = open_parquet(file).unwrap();
    let group = source.metadata().row_group(0);
    let how = |i: usize| {
        let c = group.column(i);
        let delta = c.encodings().any(|e| e == Encoding::DELTA_BINARY_PACKED);
        (delta, c.dictionary_page_offset().is_some())
    };
    assert_eq!((how(0), how(1)), ((true, false), (false, true)));
    assert!(group.column(0).statistics().is_some(), "reads prune by it");
    assert_eq!(source.build().unwrap().next().unwrap().unwrap(), batch);
}

#[test]
fn overview_writer_rejects_invalid_compression_before_writing() {
    let schema = Arc::new(Schema::empty());
    let mut bytes = Vec::new();
    let options = OverviewWriteOptions {
        blob_leaves: Vec::new(),
        compression: OverviewCompression::Zstd(i32::MAX),
        full_column_stats: false,
        geometry_columns: vec![],
        covering_columns: vec![],
        delta_leaves: vec![],
    };
    assert!(overview_writer(&mut bytes, schema.clone(), &schema, &options).is_err());
    assert!(bytes.is_empty());
}

#[test]
fn row_limit_is_applied_before_batch_decoding() {
    let schema = Arc::new(Schema::new(vec![Field::new("id", DataType::Int32, false)]));
    let batch = RecordBatch::try_new(
        schema.clone(),
        vec![Arc::new(Int32Array::from(vec![1, 2, 3]))],
    )
    .unwrap();
    let mut file = tempfile::tempfile().unwrap();
    let mut writer = tylertoo_io::batch_writer(&mut file, schema, false).unwrap();
    writer.write(&batch).unwrap();
    writer.close().unwrap();
    let mut reader = open_parquet(file).unwrap().with_limit(2).build().unwrap();
    assert_eq!(reader.next().unwrap().unwrap(), batch.slice(0, 2));
    assert!(reader.next().is_none());
}

/// #829: the decode writer flushes a row group once it holds
/// 128 MiB (`writer.rs` `BATCH_ROW_GROUP_BYTES`), not after the default 1M rows, so it never buffers
/// ~0.75 GB of pages.
#[test]
fn batch_writer_bounds_row_groups_by_bytes() {
    const ROW_BYTES: usize = 256;
    const BATCH_ROWS: usize = 8192;
    let schema = Arc::new(Schema::new(vec![Field::new("v", DataType::Binary, false)]));
    let mut file = tempfile::tempfile().unwrap();
    let mut writer = tylertoo_io::batch_writer(&mut file, schema.clone(), false).unwrap();
    // 640k distinct 256-byte rows: ~160 MB, past the cap but under 1M rows.
    for b in 0..80usize {
        let values: Vec<Vec<u8>> = (0..BATCH_ROWS)
            .map(|i| {
                let mut v = vec![0u8; ROW_BYTES];
                v[..8].copy_from_slice(&((b * BATCH_ROWS + i) as u64).to_le_bytes());
                v
            })
            .collect();
        let array = BinaryArray::from_iter_values(values.iter());
        writer
            .write(&RecordBatch::try_new(schema.clone(), vec![Arc::new(array)]).unwrap())
            .unwrap();
    }
    writer.close().unwrap();
    let source = open_parquet(file).unwrap();
    let metadata = source.metadata();
    assert!(
        metadata.num_row_groups() >= 2,
        "one row group held every row"
    );
    for group in metadata.row_groups() {
        assert!(group.total_byte_size() as usize <= (128 << 20) + (4 << 20));
    }
    let rows: i64 = metadata.row_groups().iter().map(|g| g.num_rows()).sum();
    assert_eq!(rows, 80 * BATCH_ROWS as i64);
}
