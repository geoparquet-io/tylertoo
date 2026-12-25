//! #955: a polygon past the reader's 64 MiB batch bound tiles. The overview
//! file is read again by the export, so this covers both stages' reads.

use std::sync::Arc;

use arrow_array::{BinaryArray, Int64Array, RecordBatch};
use arrow_schema::{DataType, Field, Schema};
use tylertoo_core::internal::overview::convert::{convert_to_overviews, ConvertOptions, LevelPlan};
use tylertoo_core::internal::overview::export::{export_pmtiles, ExportOptions};
use tylertoo_io::test_support::{ArrowWriter, KeyValue, WriterProperties};

/// WKB of a circle of `n` distinct vertices plus the closing one.
#[expect(clippy::disallowed_methods, reason = "#870: shapes a test input")]
fn circle_wkb(n: u32) -> Vec<u8> {
    let mut wkb = Vec::with_capacity(13 + 16 * (n as usize + 1));
    wkb.push(1);
    for header in [3, 1, n + 1] {
        wkb.extend_from_slice(&u32::to_le_bytes(header));
    }
    for i in (0..n).chain([0]) {
        let angle = f64::from(i) / f64::from(n) * std::f64::consts::TAU;
        wkb.extend_from_slice(&(10.0 + 5.0 * angle.cos()).to_le_bytes());
        wkb.extend_from_slice(&(10.0 + 5.0 * angle.sin()).to_le_bytes());
    }
    wkb
}

#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "#779: writes a trusted temporary fixture"
)]
fn a_polygon_past_the_read_batch_bound_tiles() {
    let large = circle_wkb(4_300_000);
    assert!(large.len() as u64 > tylertoo_io::decoded_batch_limit());
    let small = circle_wkb(20);
    let schema = Arc::new(Schema::new(vec![
        Field::new("id", DataType::Int64, false),
        Field::new("geometry", DataType::Binary, false),
    ]));
    let batch = RecordBatch::try_new(
        schema.clone(),
        vec![
            Arc::new(Int64Array::from(vec![1, 2, 3])),
            Arc::new(BinaryArray::from(vec![small.as_slice(), &large, &small])),
        ],
    )
    .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let path = |name: &str| dir.path().join(name);
    let geo = r#"{"version":"1.1.0","primary_column":"geometry","columns":{"geometry":{"encoding":"WKB","geometry_types":["Polygon"]}}}"#;
    let props = WriterProperties::builder()
        .set_key_value_metadata(Some(vec![KeyValue::new("geo".into(), geo.to_string())]))
        .build();
    let file = std::fs::File::create(path("in.parquet")).unwrap();
    let mut writer = ArrowWriter::try_new(file, schema, Some(props)).unwrap();
    writer.write(&batch).unwrap();
    writer.close().unwrap();

    let options = ConvertOptions::default().with_levels(LevelPlan::ZoomRange {
        min_zoom: 0,
        max_zoom: 2,
    });
    convert_to_overviews(path("in.parquet"), path("overview.parquet"), &options).expect("convert");
    let report = export_pmtiles(
        path("overview.parquet"),
        path("out.pmtiles"),
        &ExportOptions::default(),
    )
    .expect("export");
    assert!(report.total_tiles >= 3, "{report:?}");
}
