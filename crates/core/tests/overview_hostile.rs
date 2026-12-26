//! Hostile-input hardening tests for the overview pipeline (issue H4).
//!
//! Every input class from the H4 checklist gets a synthetic fixture and a
//! test asserting the pipeline either produces correct output or fails fast
//! with a typed, actionable error -- never a panic, never silent wrong output.
//! Fixtures are generated programmatically (no binary fixtures checked in).
//!
//! Moved here from `crates/core/src/overview/hostile.rs` (#457): the suite
//! only ever drove the pipeline through its public API (`convert_to_overviews`,
//! `export_pmtiles`, `check`, ...) with real parquet I/O -- exactly
//! the kind of full-pipeline test that used to make `cargo test --lib` a trap. As a
//! `tests/*.rs` integration binary it no longer runs under `--lib`. It is
//! fast (tiny synthetic fixtures), so it runs in nextest's `quick` profile
//! and therefore also `full` (see `.config/nextest.toml`), and under plain
//! `cargo test`.
//!
//! A handful of white-box tests that exercise `pub(super)` helpers in
//! `overview::convert` (bbox/CRS classification, the all-lost gate) could not
//! move -- those items are not part of the crate's public API -- and remain
//! in `crates/core/src/overview/hostile.rs` as a small, fast unit-test module.
//!
//! `write_input`/`write_input_with_f64` come from `overview::testutil`,
//! included by `#[path]` below (that module is `pub(crate)`, so it cannot be
//! imported through the crate's public API).
#![expect(
    clippy::disallowed_methods,
    reason = "#779: trusted fixture construction"
)] // #779: test code; reads and writes its own trusted fixtures

use std::path::Path;
use std::sync::Arc;

use arrow_array::{BinaryArray, Int64Array, RecordBatch};
use arrow_schema::{DataType, Field, Schema};
use geo::{Geometry, GeometryCollection, LineString, Point, Polygon};
use tylertoo_io::open_parquet;
use tylertoo_io::test_support::ArrowWriter;
use tylertoo_io::KeyValue;

use tylertoo_core::internal::overview::assign::MIN_DENSITY_LEVEL_FEATURES;
use tylertoo_core::internal::overview::check::validate_file;
use tylertoo_core::internal::overview::convert::{
    convert_to_overviews, ConvertError, ConvertOptions, InvalidOption, LevelPlan,
};
use tylertoo_core::internal::overview::export::{export_pmtiles, ExportError, ExportOptions};
use tylertoo_core::internal::overview::reader::ReaderError;
use tylertoo_core::internal::overview::simplify::{CollapseMode, SimplifyOptions};

// Shared fixture writers, compiled straight from the crate's in-tree test
// module rather than copied: `overview::testutil` is `pub(crate)` (invisible
// to this integration-test crate), but it depends only on std and external
// crates, so `#[path]` can include the same source here and the two can't
// drift. Not every helper in it is used by this binary.
mod levels_support;
#[expect(
    dead_code,
    reason = "#779: this test binary uses a subset of the shared fixture writers"
)]
#[path = "../src/overview/testutil.rs"]
mod testutil;

use levels_support::{near, published_names, Levels};
use testutil::{write_input, write_input_with_f64};

// ============================================================================
// Fixture builders
// ============================================================================

/// Spread-out points that survive as distinct cell winners.
fn spread_points(n: usize) -> Vec<Option<Geometry<f64>>> {
    (0..n)
        .map(|i| {
            Some(Geometry::Point(Point::new(
                -60.0 + i as f64 * 20.0,
                -30.0 + i as f64 * 12.0,
            )))
        })
        .collect()
}

/// Default conversion options over a modest zoom range.
fn opts() -> ConvertOptions {
    ConvertOptions::default().with_levels(LevelPlan::ZoomRange {
        min_zoom: 2,
        max_zoom: 6,
    })
}

/// Read `(id, geometry)` pairs for a level of an overview file, in row order.
fn read_level_ids_geoms(path: &Path, level: usize) -> Vec<(i64, Geometry<f64>)> {
    use arrow_array::cast::AsArray;
    use geoarrow::array::from_arrow_array;
    use tylertoo_core::internal::batch_processor::extract_geometries_from_array;

    let reader = Levels::open(path).unwrap();
    let batches: Vec<RecordBatch> = reader
        .read_level(level, None)
        .unwrap()
        .map(Result::unwrap)
        .collect();
    let mut out = Vec::new();
    for batch in batches {
        let schema = batch.schema();
        let ids = batch
            .column(schema.index_of("id").unwrap())
            .as_primitive::<arrow_array::types::Int64Type>()
            .clone();
        let gidx = schema.index_of("geometry").unwrap();
        let garr = from_arrow_array(batch.column(gidx).as_ref(), schema.field(gidx)).unwrap();
        let mut geoms = Vec::new();
        extract_geometries_from_array(
            garr.as_ref(),
            &mut geoms,
            &tylertoo_core::internal::diagnostics::Diagnostics::default(),
        )
        .unwrap();
        assert_eq!(
            geoms.len(),
            batch.num_rows(),
            "output level {level} contains null/undecodable geometry rows"
        );
        for (i, g) in geoms.into_iter().enumerate() {
            out.push((ids.value(i), g));
        }
    }
    out
}

/// Rewrite an overview file with a tampered `geo:overviews` footer value.
/// Batches and the `geo` key are copied verbatim; the file is written as a
/// single row group (which is itself a footer/data mismatch for multi-level
/// footers).
fn rewrite_with_tampered_footer(src: &Path, dst: &Path, edit: impl FnOnce(&mut serde_json::Value)) {
    let file = std::fs::File::open(src).unwrap();
    let builder = open_parquet(file).unwrap();
    let schema = builder.schema().clone();
    let kvs = builder
        .metadata()
        .file_metadata()
        .key_value_metadata()
        .unwrap()
        .clone();
    let batches: Vec<RecordBatch> = builder.build().unwrap().map(|b| b.unwrap()).collect();

    let out = std::fs::File::create(dst).unwrap();
    let mut writer = ArrowWriter::try_new(out, schema, None).unwrap();
    for b in &batches {
        writer.write(b).unwrap();
    }
    let mut edit = Some(edit);
    for kv in kvs {
        match kv.key.as_str() {
            "geo:overviews" => {
                let mut v: serde_json::Value = serde_json::from_str(&kv.value.unwrap()).unwrap();
                (edit.take().expect("single geo:overviews key"))(&mut v);
                writer.append_key_value_metadata(KeyValue::new(
                    "geo:overviews".to_string(),
                    serde_json::to_string(&v).unwrap(),
                ));
            }
            "geo" => writer.append_key_value_metadata(kv),
            _ => {}
        }
    }
    writer.close().unwrap();
}

/// Convert `spread_points` input to a valid overview file at `out`.
fn make_valid_overview(out: &Path) {
    let tin = tempfile::NamedTempFile::new().unwrap();
    write_input(tin.path(), &spread_points(6), true, None);
    convert_to_overviews(tin.path(), out, &opts()).unwrap();
}

// ============================================================================
// Class 1: empty file (0 rows) / all-null geometry column
// ============================================================================

#[test]
fn empty_input_zero_rows_errors_nodata() {
    let tin = tempfile::NamedTempFile::new().unwrap();
    let tout = tempfile::NamedTempFile::new().unwrap();
    write_input(tin.path(), &[], true, None);
    let err = convert_to_overviews(tin.path(), tout.path(), &opts()).unwrap_err();
    assert!(
        matches!(err, ConvertError::NoData),
        "expected NoData, got: {err}"
    );
}

#[test]
fn all_null_geometry_errors_nodata() {
    let tin = tempfile::NamedTempFile::new().unwrap();
    let tout = tempfile::NamedTempFile::new().unwrap();
    write_input(tin.path(), &[None, None, None], true, None);
    let err = convert_to_overviews(tin.path(), tout.path(), &opts()).unwrap_err();
    assert!(
        matches!(err, ConvertError::NoData),
        "expected NoData, got: {err}"
    );
}

#[test]
fn partial_null_geometry_rows_skipped_with_aligned_attributes() {
    // Null geometry rows interleaved with valid ones must be skipped WITHOUT
    // shifting the attribute<->geometry pairing of the surviving rows.
    let tin = tempfile::NamedTempFile::new().unwrap();
    let tout = tempfile::NamedTempFile::new().unwrap();
    let mut geoms = spread_points(5);
    geoms.insert(1, None); // id 1 null
    geoms.insert(4, None); // id 4 null
    write_input(tin.path(), &geoms, true, None);

    let report = convert_to_overviews(tin.path(), tout.path(), &opts())
        .unwrap_or_else(|e| panic!("conversion failed: {e}"));
    assert_eq!(report.input_features, 5);

    let vr = validate_file(tout.path()).unwrap();
    assert!(vr.is_valid());

    // Canonical level: exactly the 5 non-null rows, each id paired with
    // ITS OWN geometry (regression: misalignment pairs id with the next
    // non-null row's geometry).
    let reader = Levels::open(tout.path()).unwrap();
    let canonical = reader.num_levels() - 1;
    let rows = read_level_ids_geoms(tout.path(), canonical);
    let expected_ids: Vec<i64> = vec![0, 2, 3, 5, 6];
    assert_eq!(
        rows.iter().map(|(id, _)| *id).collect::<Vec<_>>(),
        expected_ids
    );
    for (id, g) in &rows {
        let Geometry::Point(p) = g else {
            panic!("expected point");
        };
        // Original spread_points index for this id (nulls at 1 and 4).
        let orig = match id {
            0 => 0,
            2 => 1,
            3 => 2,
            5 => 3,
            6 => 4,
            _ => unreachable!(),
        };
        let expected = Point::new(-60.0 + orig as f64 * 20.0, -30.0 + orig as f64 * 12.0);
        assert!(near(g, &mercator(&expected.into())), "id {id}: {p:?}");
    }
}

/// A lon/lat geometry as the overview stores it: Web Mercator meters (#870).
fn mercator(g: &Geometry<f64>) -> Geometry<f64> {
    use geo::MapCoords;
    const HALF: f64 = 20_037_508.342_789_244;
    g.map_coords(|c| {
        let y = c.y.to_radians().tan().asinh() / std::f64::consts::PI * HALF;
        (c.x / 180.0 * HALF, y).into()
    })
}

// ============================================================================
// Class 2: invalid / degenerate source geometries
// ============================================================================

#[test]
fn nonfinite_coordinate_rows_skipped() {
    // NaN / infinite coordinates cannot be placed on any grid: those rows are
    // skipped like nulls instead of silently landing in cell (0, 0).
    let tin = tempfile::NamedTempFile::new().unwrap();
    let tout = tempfile::NamedTempFile::new().unwrap();
    let mut geoms = spread_points(4);
    geoms.push(Some(Geometry::Point(Point::new(f64::NAN, 1.0))));
    geoms.push(Some(Geometry::Point(Point::new(2.0, f64::INFINITY))));
    // WITH bbox covering (#428): the non-finite rows poison the generated
    // bbox columns — the `+inf` y reaches the ymax statistic verbatim.
    // Paired with a `--bbox` below so the row-group selector actually
    // runs over those statistics: an infinite bound must be compared, not
    // treated as a reason to prune, or the four good rows vanish with it.
    write_input(tin.path(), &geoms, true, None);

    // Comfortably around the four good points at (-60,-30)..(0,6).
    let o = opts().with_bbox(Some([-70.0, -40.0, 10.0, 20.0]));
    let report = convert_to_overviews(tin.path(), tout.path(), &o)
        .unwrap_or_else(|e| panic!("conversion failed: {e}"));
    assert_eq!(report.input_features, 4);

    let reader = Levels::open(tout.path()).unwrap();
    let canonical = reader.num_levels() - 1;
    let rows = read_level_ids_geoms(tout.path(), canonical);
    assert_eq!(
        rows.iter().map(|(id, _)| *id).collect::<Vec<_>>(),
        vec![0, 1, 2, 3]
    );
    for (_, g) in &rows {
        let Geometry::Point(p) = g else {
            panic!("expected point")
        };
        assert!(
            p.x().is_finite() && p.y().is_finite(),
            "non-finite geometry leaked into output"
        );
    }
}

#[test]
fn empty_coordinate_geometries_skipped() {
    // A LineString with zero coordinates has no spatial content; it is
    // skipped like a null rather than parked at a fabricated [0,0,0,0] bbox.
    let tin = tempfile::NamedTempFile::new().unwrap();
    let tout = tempfile::NamedTempFile::new().unwrap();
    let mut geoms = spread_points(3);
    geoms.push(Some(Geometry::LineString(LineString::new(vec![]))));
    write_input(tin.path(), &geoms, false, None);

    let report = convert_to_overviews(tin.path(), tout.path(), &opts())
        .unwrap_or_else(|e| panic!("conversion failed: {e}"));
    assert_eq!(report.input_features, 3);
    let reader = Levels::open(tout.path()).unwrap();
    let canonical = reader.num_levels() - 1;
    let rows = read_level_ids_geoms(tout.path(), canonical);
    assert_eq!(
        rows.iter().map(|(id, _)| *id).collect::<Vec<_>>(),
        vec![0, 1, 2]
    );
}

/// Hand-built GeoParquet whose WKB geometry column holds `values` verbatim,
/// one row each. The geoarrow builder `write_input` uses cannot emit an
/// invalid value, so hostile-WKB fixtures are written this way.
fn write_wkb_input(path: &Path, values: &[&[u8]]) {
    write_wkb_columns(path, values, None);
}

/// [`write_wkb_input`] plus, when `centroid` is given, a second WKB geometry
/// column of that name, which the pipeline passes through untouched.
fn write_wkb_columns(path: &Path, values: &[&[u8]], centroid: Option<&[&[u8]]>) {
    let wkb_field = |name: &str| {
        let mut md = std::collections::HashMap::new();
        md.insert(
            "ARROW:extension:name".to_string(),
            "geoarrow.wkb".to_string(),
        );
        Arc::new(Field::new(name, DataType::Binary, true).with_metadata(md))
    };
    let mut fields = vec![
        Arc::new(Field::new("id", DataType::Int64, false)),
        wkb_field("geometry"),
    ];
    let mut columns: Vec<Arc<dyn arrow_array::Array>> = vec![
        Arc::new(Int64Array::from(
            (0..values.len() as i64).collect::<Vec<_>>(),
        )),
        Arc::new(BinaryArray::from_vec(values.to_vec())),
    ];
    let mut geo = r#"{"version":"1.1.0","primary_column":"geometry","columns":{"geometry":{"encoding":"WKB","geometry_types":[]}"#.to_string();
    if let Some(centroid) = centroid {
        fields.push(wkb_field("centroid"));
        columns.push(Arc::new(BinaryArray::from_vec(centroid.to_vec())));
        geo.push_str(r#","centroid":{"encoding":"WKB","geometry_types":[]}"#);
    }
    geo.push_str("}}");
    let schema = Arc::new(Schema::new(fields));
    let batch = RecordBatch::try_new(schema.clone(), columns).unwrap();
    let file = std::fs::File::create(path).unwrap();
    let mut writer = ArrowWriter::try_new(file, schema, None).unwrap();
    writer.write(&batch).unwrap();
    writer.append_key_value_metadata(KeyValue::new("geo".to_string(), geo));
    writer.close().unwrap();
}

#[test]
fn empty_wkb_value_errors_typed() {
    // A zero-length WKB value is undecodable: the conversion must surface a
    // typed error (never a panic).
    let tin = tempfile::NamedTempFile::new().unwrap();
    let tout = tempfile::NamedTempFile::new().unwrap();
    write_wkb_input(tin.path(), &[b""]);

    let result = convert_to_overviews(tin.path(), tout.path(), &opts());
    assert!(result.is_err(), "empty WKB must error");
}

/// Little-endian WKB point.
fn wkb_point(x: f64, y: f64) -> Vec<u8> {
    let mut v = vec![1u8, 1, 0, 0, 0];
    v.extend_from_slice(&x.to_le_bytes());
    v.extend_from_slice(&y.to_le_bytes());
    v
}

/// #632's WKB values that aborted the process in the `wkb` crate's reader,
/// each with a name and the text its error must contain.
fn hostile_wkb_values() -> Vec<(&'static str, Vec<u8>, &'static str)> {
    // A MultiPolygon claiming 4,294,967,295 polygons in 9 bytes: the reader
    // reserved about 206 GB for them.
    let huge_count: Vec<u8> = vec![1, 6, 0, 0, 0, 0xff, 0xff, 0xff, 0xff];
    // A point inside 1,000 nested one-member collections: the reader
    // recursed once per level and overflowed the stack.
    let mut deep_nesting = Vec::new();
    for _ in 0..1000 {
        deep_nesting.extend_from_slice(&[1, 7, 0, 0, 0, 1, 0, 0, 0]);
    }
    deep_nesting.extend_from_slice(&wkb_point(1.0, 2.0));
    // A MultiPoint whose last member sets the EWKB SRID flag: converting it
    // read past the MultiPoint and panicked.
    let mut srid_member = vec![1u8, 4, 0, 0, 0, 2, 0, 0, 0];
    srid_member.extend_from_slice(&wkb_point(1.0, 2.0));
    let mut last = wkb_point(3.0, 4.0);
    last[4] = 0x20;
    srid_member.extend_from_slice(&last);

    vec![
        ("huge count", huge_count, "WKB declares 4294967295 polygons"),
        ("deep nesting", deep_nesting, "deeper than 100 levels"),
        ("MultiPoint SRID member", srid_member, "sets the SRID flag"),
    ]
}

/// #632: WKB values that aborted the process in the `wkb` crate's reader.
/// Each must fail the conversion with an error naming the row, in both
/// engines, and the test process must survive to check it.
#[test]
fn hostile_wkb_values_error_instead_of_aborting() {
    let good = wkb_point(10.0, 10.0);
    for (name, bad, expect) in hostile_wkb_values() {
        let tin = tempfile::NamedTempFile::new().unwrap();
        let tout = tempfile::NamedTempFile::new().unwrap();
        write_wkb_input(tin.path(), &[&good, &bad, &good]);
        let err = match convert_to_overviews(tin.path(), tout.path(), &opts()) {
            Err(e) => e.to_string(),
            Ok(_) => panic!("{name}: must fail"),
        };
        assert!(
            err.contains(expect) && err.contains("Invalid geometry at index 1"),
            "{name}: {err}"
        );
    }
}

/// #632: a second WKB geometry column is copied, never read (#840), so a
/// hostile value there neither ends the run nor changes, on the parallel and
/// the single-threaded paths.
#[test]
fn hostile_wkb_in_a_second_geometry_column_is_copied() {
    use arrow_array::cast::AsArray;

    let good = wkb_point(10.0, 10.0);
    for (name, bad, _) in hostile_wkb_values() {
        let tin = tempfile::NamedTempFile::new().unwrap();
        let second = [&good[..], &bad, &good];
        write_wkb_columns(
            tin.path(),
            &[&good, &good, &good],
            Some(&[&good, &bad, &good]),
        );
        for threads in [1, 4] {
            let pool = rayon::ThreadPoolBuilder::new()
                .num_threads(threads)
                .build()
                .unwrap();
            // The second run reads the first one's file (#840).
            let outs = [(); 2].map(|()| tempfile::NamedTempFile::new().unwrap());
            for (input, tout) in [(&tin, &outs[0]), (&outs[0], &outs[1])] {
                pool.install(|| convert_to_overviews(input.path(), tout.path(), &opts()))
                    .unwrap_or_else(|e| panic!("{name}, threads={threads}: {e}"));
                let report = validate_file(tout.path()).unwrap();
                assert!(report.is_valid(), "{name}, threads={threads}: {report:?}");
                let out = open_parquet(std::fs::File::open(tout.path()).unwrap()).unwrap();
                let mut copied = Vec::new();
                for batch in out.build().unwrap() {
                    let batch = batch.unwrap();
                    let column = batch.column_by_name("centroid").expect("kept");
                    copied.extend(
                        column
                            .as_binary::<i32>()
                            .iter()
                            .map(|v| v.unwrap().to_vec()),
                    );
                }
                assert_eq!(copied.len(), 3, "{name}, threads={threads}");
                assert!(
                    second.iter().all(|v| copied.iter().any(|c| c == v)),
                    "{name}, threads={threads}"
                );
            }
        }
    }
}

/// A collection nested inside a collection with more than one member cannot
/// be stored in a GeoArrow mixed-geometry array as is; it is flattened into
/// its parent, so it converts and exports rather than
/// panicking the array builder.
#[test]
fn nested_multi_member_collection_converts() {
    fn wkb_polygon(x0: f64, y0: f64, x1: f64, y1: f64) -> Vec<u8> {
        let mut v = vec![1u8, 3, 0, 0, 0, 1, 0, 0, 0, 5, 0, 0, 0];
        for (x, y) in [(x0, y0), (x1, y0), (x1, y1), (x0, y1), (x0, y0)] {
            v.extend_from_slice(&x.to_le_bytes());
            v.extend_from_slice(&y.to_le_bytes());
        }
        v
    }
    let mut line = vec![1u8, 2, 0, 0, 0, 3, 0, 0, 0];
    for (x, y) in [(-170.0f64, -80.0f64), (170.0, 80.0), (-170.0, 80.0)] {
        line.extend_from_slice(&x.to_le_bytes());
        line.extend_from_slice(&y.to_le_bytes());
    }
    // GC[GC[polygon, line], polygon]
    let mut inner = vec![1u8, 7, 0, 0, 0, 2, 0, 0, 0];
    inner.extend_from_slice(&wkb_polygon(-170.0, -80.0, 170.0, 80.0));
    inner.extend_from_slice(&line);
    let mut nested = vec![1u8, 7, 0, 0, 0, 2, 0, 0, 0];
    nested.extend_from_slice(&inner);
    nested.extend_from_slice(&wkb_polygon(0.0, 0.0, 20.0, 20.0));

    let good = wkb_point(10.0, 10.0);
    let tin = tempfile::NamedTempFile::new().unwrap();
    write_wkb_input(tin.path(), &[&good, &nested, &good]);
    let tov = tempfile::NamedTempFile::new().unwrap();
    let tout = tempfile::NamedTempFile::new().unwrap();
    convert_to_overviews(tin.path(), tov.path(), &opts()).unwrap_or_else(|e| panic!("{e}"));
    let report = export_pmtiles(tov.path(), tout.path(), &ExportOptions::default())
        .unwrap_or_else(|e| panic!("{e}"));
    assert!(report.total_tiles > 0);
}

/// #632's nesting cap is 100 levels: a point inside exactly 100 nested
/// collections is accepted, and convert and export both handle it.
#[test]
fn wkb_at_the_nesting_cap_converts() {
    let mut nested = Vec::new();
    for _ in 0..100 {
        nested.extend_from_slice(&[1, 7, 0, 0, 0, 1, 0, 0, 0]);
    }
    nested.extend_from_slice(&wkb_point(1.0, 2.0));
    let good = wkb_point(10.0, 10.0);
    let tin = tempfile::NamedTempFile::new().unwrap();
    write_wkb_input(tin.path(), &[&good, &nested, &good]);
    let tov = tempfile::NamedTempFile::new().unwrap();
    let tout = tempfile::NamedTempFile::new().unwrap();
    convert_to_overviews(tin.path(), tov.path(), &opts()).unwrap_or_else(|e| panic!("{e}"));
    let report = export_pmtiles(tov.path(), tout.path(), &ExportOptions::default())
        .unwrap_or_else(|e| panic!("{e}"));
    assert!(report.total_tiles > 0);
}

#[test]
fn self_intersecting_polygon_converts() {
    // A bowtie (self-intersecting ring) is structurally valid WKB; the
    // pipeline carries it through rather than crashing on it.
    let tin = tempfile::NamedTempFile::new().unwrap();
    let tout = tempfile::NamedTempFile::new().unwrap();
    let bowtie = Polygon::new(
        LineString::from(vec![
            (0.0, 0.0),
            (20.0, 20.0),
            (20.0, 0.0),
            (0.0, 20.0),
            (0.0, 0.0),
        ]),
        vec![],
    );
    let mut geoms = spread_points(3);
    geoms.push(Some(Geometry::Polygon(bowtie)));
    write_input(tin.path(), &geoms, true, None);

    let report = convert_to_overviews(tin.path(), tout.path(), &opts()).unwrap();
    assert_eq!(report.input_features, 4);
    let vr = validate_file(tout.path()).unwrap();
    assert!(vr.is_valid());
}

// ============================================================================
// Class 3: mixed geometry types / GeometryCollections
// ============================================================================

#[test]
fn geometry_collection_passes_through() {
    let tin = tempfile::NamedTempFile::new().unwrap();
    let tout = tempfile::NamedTempFile::new().unwrap();
    let gc = GeometryCollection::from(vec![
        Geometry::Point(Point::new(10.0, 10.0)),
        Geometry::LineString(LineString::from(vec![(11.0, 10.0), (12.0, 11.0)])),
    ]);
    let mut geoms = spread_points(3);
    geoms.push(Some(Geometry::GeometryCollection(gc)));
    write_input(tin.path(), &geoms, true, None);

    let report = convert_to_overviews(tin.path(), tout.path(), &opts())
        .unwrap_or_else(|e| panic!("conversion failed: {e}"));
    assert_eq!(report.input_features, 4);
    let reader = Levels::open(tout.path()).unwrap();
    let canonical = reader.num_levels() - 1;
    let rows = read_level_ids_geoms(tout.path(), canonical);
    assert!(
        rows.iter()
            .any(|(_, g)| matches!(g, Geometry::GeometryCollection(_))),
        "GeometryCollection lost from canonical level"
    );
}

/// #431: a GeometryCollection must not vanish at MVT encode. It survives
/// convert (above) and clip; export splits it into one single-type MVT feature
/// per geometry kind, each carrying the collection's properties, and the
/// report counts nothing as dropped at encode.
#[test]
fn geometry_collection_parts_reach_the_tiles() {
    use tylertoo_core::internal::decode::{decode_pmtiles, DecodeOptions};

    let gc = GeometryCollection::from(vec![
        Geometry::Point(Point::new(10.0, 10.0)),
        Geometry::LineString(LineString::from(vec![(11.0, 10.0), (12.0, 11.0)])),
        Geometry::Polygon(Polygon::new(
            LineString::from(vec![
                (14.0, 14.0),
                (16.0, 14.0),
                (16.0, 16.0),
                (14.0, 16.0),
                (14.0, 14.0),
            ]),
            vec![],
        )),
    ]);
    let mut geoms = spread_points(3);
    geoms.push(Some(Geometry::GeometryCollection(gc)));
    let gc_id = 3i64;

    let tin = tempfile::NamedTempFile::new().unwrap();
    let tov = tempfile::NamedTempFile::new().unwrap();
    let tout = tempfile::NamedTempFile::new().unwrap();
    write_input(tin.path(), &geoms, true, None);
    convert_to_overviews(tin.path(), tov.path(), &opts()).unwrap();

    let report = export_pmtiles(tov.path(), tout.path(), &ExportOptions::default())
        .unwrap_or_else(|e| panic!("export failed: {e}"));
    assert_eq!(
        report.encode_dropped_features, 0,
        "nothing may be dropped at encode: {report:?}"
    );
    assert!(report.zooms.iter().all(|z| z.encode_dropped_features == 0));

    // Decode the archive and look for every part of the collection at
    // the canonical zoom under the collection's own id.
    let dec = tempfile::NamedTempFile::new().unwrap();
    decode_pmtiles(tout.path(), dec.path(), &DecodeOptions::default()).unwrap();
    let rows = read_decoded_rows(dec.path());
    let canonical = report.max_zoom;
    let parts: Vec<&Geometry<f64>> = rows
        .iter()
        .filter(|(z, id, _)| *z == canonical && *id == Some(gc_id))
        .map(|(_, _, g)| g)
        .collect();
    let kinds = [
        (
            "point",
            parts
                .iter()
                .any(|g| matches!(g, Geometry::Point(_) | Geometry::MultiPoint(_))),
        ),
        (
            "line",
            parts
                .iter()
                .any(|g| matches!(g, Geometry::LineString(_) | Geometry::MultiLineString(_))),
        ),
        (
            "polygon",
            parts
                .iter()
                .any(|g| matches!(g, Geometry::Polygon(_) | Geometry::MultiPolygon(_))),
        ),
    ];
    for (kind, present) in kinds {
        assert!(
            present,
            "the collection's {kind} part is missing from z{canonical} \
             tiles; decoded parts for id {gc_id}: {parts:?}"
        );
    }
    // The plain points are untouched by the split.
    assert!(
        rows.iter()
            .any(|(z, id, g)| *z == canonical && *id == Some(0) && matches!(g, Geometry::Point(_))),
        "plain point feature 0 must still be tiled"
    );
}

/// #431 review: a routine polygon export must not warn. Buildings clipped to
/// sub-pixel slivers at a buffered tile edge legitimately quantize to zero
/// area; those land in `encode_quantized_features`, never in
/// `encode_dropped_features` (the gate for the warning and for the qualified
/// CLI summary).
#[test]
fn ordinary_polygon_export_reports_no_unencodable_drops() {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures/realdata/open-buildings.parquet");
    assert!(fixture.exists(), "fixture missing: {}", fixture.display());
    let tov = tempfile::NamedTempFile::new().unwrap();
    let tout = tempfile::NamedTempFile::new().unwrap();
    let copts = ConvertOptions::default().with_levels(LevelPlan::ZoomRange {
        min_zoom: 8,
        max_zoom: 14,
    });
    convert_to_overviews(&fixture, tov.path(), &copts).unwrap();
    let report = export_pmtiles(tov.path(), tout.path(), &ExportOptions::default()).unwrap();
    assert!(report.total_tile_features > 0);
    assert_eq!(
        report.encode_dropped_features, 0,
        "no building is empty or unsupported, so nothing is unencodable: {report:?}"
    );
    assert!(report.zooms.iter().all(|z| z.encode_dropped_features == 0));
    // The quantized tally is where any edge slivers go; it is informational.
    let quantized: usize = report
        .zooms
        .iter()
        .map(|z| z.encode_quantized_features)
        .sum();
    assert_eq!(quantized, report.encode_quantized_features);
}

/// `(zoom, id, geometry)` for every row of a `decode_pmtiles` output.
fn read_decoded_rows(path: &Path) -> Vec<(u8, Option<i64>, Geometry<f64>)> {
    use arrow_array::cast::AsArray;
    use arrow_array::Array;
    use geoarrow::array::from_arrow_array;
    use tylertoo_core::internal::batch_processor::extract_geometries_from_array;

    let file = std::fs::File::open(path).unwrap();
    let builder = open_parquet(file).unwrap();
    let mut out = Vec::new();
    for batch in builder.build().unwrap() {
        let batch = batch.unwrap();
        let schema = batch.schema();
        let zoom = batch
            .column(schema.index_of("zoom").unwrap())
            .as_primitive::<arrow_array::types::UInt8Type>()
            .clone();
        let ids = batch
            .column(schema.index_of("id").unwrap())
            .as_primitive::<arrow_array::types::Int64Type>()
            .clone();
        let gidx = schema.index_of("geometry").unwrap();
        let garr = from_arrow_array(batch.column(gidx).as_ref(), schema.field(gidx)).unwrap();
        let mut geoms = Vec::new();
        extract_geometries_from_array(
            garr.as_ref(),
            &mut geoms,
            &tylertoo_core::internal::diagnostics::Diagnostics::default(),
        )
        .unwrap();
        assert_eq!(geoms.len(), batch.num_rows(), "decoded rows have geometry");
        for (i, g) in geoms.into_iter().enumerate() {
            let id = (!ids.is_null(i)).then(|| ids.value(i));
            out.push((zoom.value(i), id, g));
        }
    }
    out
}

// ============================================================================
// Class 4: antimeridian-crossing / pole-adjacent geometries
// ============================================================================

#[test]
fn antimeridian_and_pole_features_convert() {
    let tin = tempfile::NamedTempFile::new().unwrap();
    let tout = tempfile::NamedTempFile::new().unwrap();
    let geoms: Vec<Option<Geometry<f64>>> = vec![
        Some(Geometry::Point(Point::new(179.95, 0.0))),
        Some(Geometry::Point(Point::new(-179.95, 5.0))),
        Some(Geometry::Point(Point::new(0.0, 89.9))),
        Some(Geometry::Point(Point::new(0.0, -89.9))),
        // Raw antimeridian-crossing linestring (as stored: a long east-west line).
        Some(Geometry::LineString(LineString::from(vec![
            (179.5, 10.0),
            (-179.5, 10.5),
        ]))),
    ];
    write_input(tin.path(), &geoms, true, None);

    let report = convert_to_overviews(tin.path(), tout.path(), &opts()).unwrap();
    assert_eq!(report.input_features, 5);
    let vr = validate_file(tout.path()).unwrap();
    assert!(
        vr.is_valid(),
        "failures: {:?}",
        vr.failures().collect::<Vec<_>>()
    );
    let reader = Levels::open(tout.path()).unwrap();
    let canonical = reader.num_levels() - 1;
    assert_eq!(read_level_ids_geoms(tout.path(), canonical).len(), 5);
}

// ============================================================================
// Class 5: degenerate extents
// ============================================================================

#[test]
fn single_point_dataset_converts() {
    let tin = tempfile::NamedTempFile::new().unwrap();
    let tout = tempfile::NamedTempFile::new().unwrap();
    write_input(tin.path(), &spread_points(1), true, None);

    let report = convert_to_overviews(tin.path(), tout.path(), &opts())
        .unwrap_or_else(|e| panic!("conversion failed: {e}"));
    assert_eq!(report.input_features, 1);
    let vr = validate_file(tout.path()).unwrap();
    assert!(vr.is_valid());
    // The single point survives at every emitted level.
    let reader = Levels::open(tout.path()).unwrap();
    for l in 0..reader.num_levels() {
        assert_eq!(read_level_ids_geoms(tout.path(), l).len(), 1, "level={l}");
    }
}

#[test]
fn all_identical_geometries_convert() {
    let tin = tempfile::NamedTempFile::new().unwrap();
    let tout = tempfile::NamedTempFile::new().unwrap();
    let geoms: Vec<Option<Geometry<f64>>> = (0..10)
        .map(|_| Some(Geometry::Point(Point::new(7.5, 45.0))))
        .collect();
    write_input(tin.path(), &geoms, true, None);

    let report = convert_to_overviews(tin.path(), tout.path(), &opts()).unwrap();
    assert_eq!(report.input_features, 10);
    let vr = validate_file(tout.path()).unwrap();
    assert!(vr.is_valid());
    // Coarse levels keep exactly one cell winner; canonical keeps all 10.
    let reader = Levels::open(tout.path()).unwrap();
    let canonical = reader.num_levels() - 1;
    assert_eq!(read_level_ids_geoms(tout.path(), 0).len(), 1);
    assert_eq!(read_level_ids_geoms(tout.path(), canonical).len(), 10);
}

#[test]
fn extent_smaller_than_finest_gsd_converts() {
    // All features within ~100 m of each other, converted over a coarse zoom
    // range whose finest GSD is ~2.4 km: everything lands in one cell per
    // level, so each coarse level has one winner and canonical has all rows.
    let tin = tempfile::NamedTempFile::new().unwrap();
    let tout = tempfile::NamedTempFile::new().unwrap();
    let geoms: Vec<Option<Geometry<f64>>> = (0..5)
        .map(|i| {
            Some(Geometry::Point(Point::new(
                10.0 + i as f64 * 0.0002,
                50.0 + i as f64 * 0.0002,
            )))
        })
        .collect();
    write_input(tin.path(), &geoms, true, None);

    let o = ConvertOptions::default().with_levels(LevelPlan::ZoomRange {
        min_zoom: 0,
        max_zoom: 4,
    });
    let report = convert_to_overviews(tin.path(), tout.path(), &o).unwrap();
    assert_eq!(report.input_features, 5);
    let vr = validate_file(tout.path()).unwrap();
    assert!(vr.is_valid());
    let reader = Levels::open(tout.path()).unwrap();
    let canonical = reader.num_levels() - 1;
    assert_eq!(read_level_ids_geoms(tout.path(), 0).len(), 1);
    assert_eq!(read_level_ids_geoms(tout.path(), canonical).len(), 5);
}

// ============================================================================
// Class 6: absurd knob combos
// ============================================================================

#[test]
fn min_zoom_greater_than_max_zoom_rejected() {
    let tin = tempfile::NamedTempFile::new().unwrap();
    let tout = tempfile::NamedTempFile::new().unwrap();
    write_input(tin.path(), &spread_points(3), true, None);
    let o = ConvertOptions::default().with_levels(LevelPlan::ZoomRange {
        min_zoom: 8,
        max_zoom: 2,
    });
    let err = convert_to_overviews(tin.path(), tout.path(), &o).unwrap_err();
    assert!(matches!(err, ConvertError::InvalidLevels(_)), "got: {err}");
}

/// BEHAVIOUR CHANGE (#371): a z0..z45 plan used to convert happily. It cannot
/// produce a usable archive — past z31 the PMTiles Hilbert tile id has no u64
/// address, and `1u32 << z` masks in release so every tile id is wrong — and a
/// realistic input spins for hours getting there. The plan is now rejected at
/// options validation, before the input is opened.
#[test]
fn forty_plus_zoom_levels_rejected() {
    let tin = tempfile::NamedTempFile::new().unwrap();
    let tout = tempfile::NamedTempFile::new().unwrap();
    write_input(tin.path(), &spread_points(4), true, None);
    let o = ConvertOptions::default().with_levels(LevelPlan::ZoomRange {
        min_zoom: 0,
        max_zoom: 45,
    });
    let err = convert_to_overviews(tin.path(), tout.path(), &o).unwrap_err();
    assert!(
        matches!(err, ConvertError::ZoomAboveCeiling { zoom: 45, .. }),
        "got: {err}"
    );
}

/// The ceiling is not off by one: a plan ending exactly at z30 is accepted and
/// converts four **points** without overflowing anything (#371).
///
/// That is all this proves. z30 being addressable is not a claim that it is
/// practical: cost grows ~4x per zoom, and a single 1-degree linestring at z30
/// spans on the order of 3e6 tiles — the CPU/RSS blowup of #371 is still
/// reachable at the ceiling with line or polygon data. Deliberately not tested
/// here: the point of this file is fast adversarial coverage, and a z30 line
/// would take longer than every other test combined. See the max-zoom section
/// of `docs/reference/tuning.md`.
#[test]
fn points_at_the_max_zoom_ceiling_convert() {
    let tin = tempfile::NamedTempFile::new().unwrap();
    let tout = tempfile::NamedTempFile::new().unwrap();
    write_input(tin.path(), &spread_points(4), true, None);
    let o = ConvertOptions::default().with_levels(LevelPlan::ZoomRange {
        min_zoom: 28,
        max_zoom: tylertoo_core::internal::tile::MAX_ZOOM,
    });
    let report = convert_to_overviews(tin.path(), tout.path(), &o).unwrap();
    assert_eq!(report.input_features, 4);
    let vr = validate_file(tout.path()).unwrap();
    assert!(vr.is_valid());
}

#[test]
fn more_than_255_levels_rejected() {
    // The per-feature level table is u8-indexed; plans beyond 255 levels are
    // rejected up front instead of silently wrapping.
    let tin = tempfile::NamedTempFile::new().unwrap();
    let tout = tempfile::NamedTempFile::new().unwrap();
    write_input(tin.path(), &spread_points(3), true, None);
    let gsds: Vec<f64> = (0..300).map(|i| 1.0e6 * 0.99f64.powi(i)).collect();
    let o = ConvertOptions::default().with_levels(LevelPlan::Gsds(gsds));
    let err = convert_to_overviews(tin.path(), tout.path(), &o).unwrap_err();
    assert!(matches!(err, ConvertError::InvalidLevels(_)), "got: {err}");
}

#[test]
fn gsd_base_extremes_rejected() {
    let tin = tempfile::NamedTempFile::new().unwrap();
    let tout = tempfile::NamedTempFile::new().unwrap();
    write_input(tin.path(), &spread_points(3), true, None);
    for bad in [0.0, -1024.0, f64::NAN, f64::INFINITY] {
        let o = opts().with_gsd_base(bad);
        let err = convert_to_overviews(tin.path(), tout.path(), &o).unwrap_err();
        assert!(
            matches!(err, ConvertError::InvalidConfig(_)),
            "gsd_base={bad}: got: {err}"
        );
    }
}

/// Negative, NaN and infinite thinning factors are meaningless and rejected.
///
/// `0` is NOT in this list any more: it is the documented off switch
/// (#345/#360, see [`zero_thinning_is_the_off_switch_not_an_error`]). It used
/// to be rejected because a zero cell size made the grid pass *skip* every
/// feature — the opposite of what a caller means by "no thinning" — which
/// forced a `1e-9` workaround. The grid pass now treats a zero factor as "every
/// feature is its own cell", so the value means what it reads like.
#[test]
fn thinning_negative_nan_rejected() {
    let tin = tempfile::NamedTempFile::new().unwrap();
    let tout = tempfile::NamedTempFile::new().unwrap();
    write_input(tin.path(), &spread_points(3), true, None);
    for bad in [-4.0, f64::NAN, f64::INFINITY] {
        for knob in 0..3 {
            let mut o = opts();
            match knob {
                0 => o.assign.point_thinning = bad,
                1 => o.assign.line_thinning = bad,
                _ => o.assign.polygon_thinning = bad,
            }
            let err = convert_to_overviews(tin.path(), tout.path(), &o).unwrap_err();
            assert!(
                matches!(err, ConvertError::InvalidConfig(_)),
                "thinning knob {knob}={bad}: got: {err}"
            );
        }
    }

    // Every kind's factor accepts 0 individually, not just via --verbatim.
    for knob in 0..3 {
        let mut o = opts();
        match knob {
            0 => o.assign.point_thinning = 0.0,
            1 => o.assign.line_thinning = 0.0,
            _ => o.assign.polygon_thinning = 0.0,
        }
        convert_to_overviews(tin.path(), tout.path(), &o)
            .unwrap_or_else(|e| panic!("thinning knob {knob}=0 must be accepted: {e}"));
    }
}

#[test]
fn visibility_negative_nan_rejected() {
    let tin = tempfile::NamedTempFile::new().unwrap();
    let tout = tempfile::NamedTempFile::new().unwrap();
    write_input(tin.path(), &spread_points(3), true, None);
    for bad in [-2.0, f64::NAN, f64::INFINITY] {
        for knob in 0..2 {
            let mut o = opts();
            match knob {
                0 => o.assign.line_visibility = bad,
                _ => o.assign.polygon_visibility = bad,
            }
            let err = convert_to_overviews(tin.path(), tout.path(), &o).unwrap_err();
            assert!(
                matches!(err, ConvertError::InvalidConfig(_)),
                "visibility knob {knob}={bad}: got: {err}"
            );
        }
    }
}

#[test]
fn coalesce_nan_knobs_rejected() {
    let tin = tempfile::NamedTempFile::new().unwrap();
    let tout = tempfile::NamedTempFile::new().unwrap();
    write_input(tin.path(), &spread_points(3), true, None);
    let o = opts().with_coalesce_snap(f64::NAN);
    let err = convert_to_overviews(tin.path(), tout.path(), &o).unwrap_err();
    assert!(matches!(err, ConvertError::InvalidConfig(_)), "got: {err}");

    let o = opts().with_coalesce_junction_angle(f64::NAN);
    let err = convert_to_overviews(tin.path(), tout.path(), &o).unwrap_err();
    assert!(matches!(err, ConvertError::InvalidConfig(_)), "got: {err}");
}

// ============================================================================
// Class 7: pre-existing reserved columns (verify-only; case-insensitive)
// ============================================================================

#[test]
fn reserved_columns_auto_renamed_case_insensitive() {
    // #288: a source property colliding (case-insensitively) with a reserved
    // overview column is auto-renamed (suffix `_`), not rejected, so real-world
    // data — Overture buildings' `level`, admin `LEVEL` — converts out of the
    // box. The reserved output column stays authoritative. Verified for all
    // three reserved columns, across both pipelines.

    // `LEVEL` (any casing) is always reserved.
    let tin = tempfile::NamedTempFile::new().unwrap();
    let tout = tempfile::NamedTempFile::new().unwrap();
    write_input(tin.path(), &spread_points(3), true, Some("LEVEL"));
    convert_to_overviews(tin.path(), tout.path(), &opts())
        .unwrap_or_else(|e| panic!("expected auto-rename, got {e}"));
    let names = published_names(tout.path());
    assert_eq!(
        names
            .iter()
            .filter(|n| n.eq_ignore_ascii_case("level"))
            .count(),
        1,
        "one authoritative `level`, names={names:?}"
    );
    assert!(
        names.iter().any(|n| n == "LEVEL_"),
        "renamed source column present, names={names:?}"
    );

    // `Point_Count` is renamed when clustering is enabled.
    let tin = tempfile::NamedTempFile::new().unwrap();
    let tout = tempfile::NamedTempFile::new().unwrap();
    write_input(tin.path(), &spread_points(3), true, Some("Point_Count"));
    let o = opts().with_cluster(true);
    convert_to_overviews(tin.path(), tout.path(), &o).expect("Point_Count auto-renamed");
    let names = published_names(tout.path());
    assert!(
        names.iter().any(|n| n == "Point_Count_"),
        "renamed source column present, names={names:?}"
    );
    assert_eq!(
        names
            .iter()
            .filter(|n| n.eq_ignore_ascii_case("point_count"))
            .count(),
        1,
        "one authoritative `point_count`, names={names:?}"
    );

    // `COALESCED_COUNT` is renamed when coalescing is enabled (the default).
    let tin = tempfile::NamedTempFile::new().unwrap();
    let tout = tempfile::NamedTempFile::new().unwrap();
    write_input(tin.path(), &spread_points(3), true, Some("COALESCED_COUNT"));
    convert_to_overviews(tin.path(), tout.path(), &opts()).expect("COALESCED_COUNT auto-renamed");
    let names = published_names(tout.path());
    assert!(
        names.iter().any(|n| n == "COALESCED_COUNT_"),
        "renamed source column present, names={names:?}"
    );
}

/// #359: the rename that #288 applies is a property of the intermediate
/// overview file, not of the data. The overview GeoParquet must keep it (both
/// `level` columns coexist there, and the reserved one is authoritative), but
/// the PMTiles export drops tylertoo's `level` from MVT entirely — so by
/// tile-writing time the source name is free and must be given back.
///
/// Publishing `level_` instead is silent: a style keyed on `level` finds no
/// such property, paints every feature at the ramp's base, and reads as a
/// rendering bug rather than a tiler one.
#[test]
fn renamed_source_column_is_restored_in_the_exported_archive() {
    let tin = tempfile::NamedTempFile::new().unwrap();
    let tov = tempfile::NamedTempFile::new().unwrap();
    write_input(tin.path(), &spread_points(6), true, Some("level"));
    convert_to_overviews(tin.path(), tov.path(), &opts()).unwrap();

    // The intermediate file keeps the rename — the collision is real here.
    let names = published_names(tov.path());
    assert!(
        names.iter().any(|n| n == "level_") && names.iter().any(|n| n == "level"),
        "both columns must coexist in the overview \
         file, names={names:?}"
    );

    // ...and records why, so a later standalone `export-pmtiles` on this
    // file can restore the name without the converting process's state.
    let renames = Levels::open(tov.path())
        .unwrap()
        .meta()
        .generalization
        .as_ref()
        .and_then(|g| g.renamed_columns.clone())
        .unwrap_or_else(|| panic!("no rename provenance"));
    assert_eq!(
        renames.get("level_").map(String::as_str),
        Some("level"),
        "provenance must map output -> source"
    );

    // The archive advertises the source name, not the internal one.
    let tout = tempfile::NamedTempFile::new().unwrap();
    export_pmtiles(tov.path(), tout.path(), &ExportOptions::default()).unwrap();
    let fields = archive_layer_fields(tout.path());
    assert!(
        fields.contains(&"level".to_string()),
        "the source name must be published, got {fields:?}"
    );
    assert!(
        !fields.contains(&"level_".to_string()),
        "the internal name must not leak, got {fields:?}"
    );
}

/// #768: the convert marks its own `input_row` column, so a source column
/// of that name is renamed in the overview and published under its own
/// name, while the convert's column ranks points and is never published.
#[test]
fn a_source_input_row_column_is_published_and_the_converts_is_marked() {
    let tin = tempfile::NamedTempFile::new().unwrap();
    let tov = tempfile::NamedTempFile::new().unwrap();
    write_input(tin.path(), &spread_points(6), true, Some("input_row"));
    convert_to_overviews(tin.path(), tov.path(), &opts()).unwrap();
    let overview = open_parquet(std::fs::File::open(tov.path()).unwrap()).unwrap();
    let schema = overview.schema();
    let ours = schema.field_with_name("input_row").unwrap();
    assert!(
        ours.metadata().contains_key("tylertoo:input_row"),
        "the convert's column must keep its marker through the file: {ours:?}"
    );
    assert!(schema.field_with_name("input_row_").is_ok());
    let tout = tempfile::NamedTempFile::new().unwrap();
    export_pmtiles(tov.path(), tout.path(), &ExportOptions::default()).unwrap();
    let fields = archive_layer_fields(tout.path());
    assert!(
        fields.contains(&"input_row".to_string()) && !fields.contains(&"input_row_".to_string()),
        "the source column publishes under its own name: {fields:?}"
    );
}

/// The names the feature-once format takes (#840) are renamed and published
/// like `level`, though a per-level file has no such column of its own.
#[test]
fn a_source_column_named_like_a_feature_once_one_is_published() {
    for name in ["extent", "Levels", "levels_coalesced_count"] {
        let tin = tempfile::NamedTempFile::new().unwrap();
        let tov = tempfile::NamedTempFile::new().unwrap();
        write_input(tin.path(), &spread_points(6), true, Some(name));
        convert_to_overviews(tin.path(), tov.path(), &opts()).unwrap();
        let report = validate_file(tov.path()).unwrap();
        assert!(report.is_valid(), "{name}: {report:?}");
        let tout = tempfile::NamedTempFile::new().unwrap();
        export_pmtiles(tov.path(), tout.path(), &ExportOptions::default()).unwrap();
        let fields = archive_layer_fields(tout.path());
        assert!(
            fields.contains(&name.to_string()),
            "{name} publishes under its own name: {fields:?}"
        );
        assert!(
            fields.iter().filter(|f| f.contains(name)).count() == 1,
            "{name}: {fields:?}"
        );
    }
}

/// The `vector_layers[].fields` keys of a PMTiles archive's JSON metadata.
fn archive_layer_fields(path: &Path) -> Vec<String> {
    use std::io::Read;

    let mut buf = Vec::new();
    std::fs::File::open(path)
        .unwrap()
        .read_to_end(&mut buf)
        .unwrap();
    // PMTiles v3 header: the JSON metadata offset/length live at bytes 24..40.
    let off = u64::from_le_bytes(buf[24..32].try_into().unwrap()) as usize;
    let len = u64::from_le_bytes(buf[32..40].try_into().unwrap()) as usize;
    let json = tylertoo_core::internal::compression::decompress_capped(
        &buf[off..off + len],
        tylertoo_core::internal::compression::Compression::Gzip,
        tylertoo_core::internal::compression::MAX_INTERNAL_BYTES,
    )
    .expect("archive metadata is gzip");
    let v: serde_json::Value = serde_json::from_slice(&json).unwrap();
    let mut out: Vec<String> = v["vector_layers"]
        .as_array()
        .expect("vector_layers")
        .iter()
        .flat_map(|l| {
            l["fields"]
                .as_object()
                .map(|o| o.keys().cloned().collect::<Vec<_>>())
                .unwrap_or_default()
        })
        .collect();
    out.sort();
    out
}

// ============================================================================
// Verbatim disposition: tile the input exactly as given (#345 / #360)
// ============================================================================

/// A grid of small, uniform, evenly spaced cells — the shape of a DGGS
/// aggregate (H3/A5 rollup, gpio `process aggregate`). Every cell carries its
/// own count and every one must be drawn; none is a "simplified" version of
/// another.
fn cell_aggregate(n: usize) -> Vec<Option<Geometry<f64>>> {
    let side = (n as f64).sqrt().ceil() as usize;
    (0..n)
        .map(|i| {
            let (x, y) = (
                -10.0 + (i % side) as f64 * 0.05,
                20.0 + (i / side) as f64 * 0.05,
            );
            Some(Geometry::Polygon(Polygon::new(
                LineString::from(vec![
                    (x, y),
                    (x + 0.02, y),
                    (x + 0.02, y + 0.02),
                    (x, y + 0.02),
                    (x, y),
                ]),
                vec![],
            )))
        })
        .collect()
}

/// The reported failure (#360): running a cell aggregate through the
/// generalizing ladder answers the wrong question. The gates ask "is this
/// feature big enough to see"; for an aggregate the question is "what do these
/// cells sum to", so a coarse level shows some children and silently omits the
/// rest. The reporter measured z0 falling from 3,399 cells to 278 — 92% of a
/// choropleth in which every cell must be drawn.
///
/// Verbatim must keep every feature at every level.
#[test]
fn verbatim_keeps_every_feature_at_every_level() {
    const N: usize = 400;
    let cells = cell_aggregate(N);

    // Baseline: the default ladder thins the aggregate away at coarse
    // levels. This is correct for roads and wrong here — it is the
    // behaviour the flag exists to switch off.
    let tin = tempfile::NamedTempFile::new().unwrap();
    let tout = tempfile::NamedTempFile::new().unwrap();
    write_input(tin.path(), &cells, true, None);
    let report = convert_to_overviews(tin.path(), tout.path(), &opts()).unwrap();
    let laddered: Vec<usize> = report.levels.iter().map(|l| l.feature_count).collect();
    assert!(
        laddered.iter().any(|&c| c < N),
        "the default ladder should thin this \
         aggregate (that is the bug being fixed), got {laddered:?}"
    );

    // Verbatim: every level is the whole input.
    let tin = tempfile::NamedTempFile::new().unwrap();
    let tout = tempfile::NamedTempFile::new().unwrap();
    write_input(tin.path(), &cells, true, None);
    let report = convert_to_overviews(tin.path(), tout.path(), &opts().verbatim()).unwrap();
    let counts: Vec<usize> = report.levels.iter().map(|l| l.feature_count).collect();
    assert_eq!(
        counts,
        vec![N; counts.len()],
        "every level must carry every cell"
    );
    assert!(
        counts.len() >= 2,
        "no level may be omitted as empty, got {counts:?}"
    );
    validate_file(tout.path()).unwrap();
}

/// Verbatim must also leave geometry alone: a level that kept every feature
/// but simplified their rings is still not the input.
#[test]
fn verbatim_preserves_vertex_counts_at_every_level() {
    let cells = cell_aggregate(200);
    let tin = tempfile::NamedTempFile::new().unwrap();
    let tout = tempfile::NamedTempFile::new().unwrap();
    write_input(tin.path(), &cells, true, None);
    let report = convert_to_overviews(tin.path(), tout.path(), &opts().verbatim()).unwrap();

    let vertices: Vec<usize> = report.levels.iter().map(|l| l.vertex_count).collect();
    assert!(
        vertices.windows(2).all(|w| w[0] == w[1]),
        "every level must carry identical geometry, got {vertices:?}"
    );
}

/// The issue's parenthetical: `--polygon-thinning 0` was rejected ("must be a
/// finite value > 0"), forcing a `1e-9` workaround. Zero is now the documented
/// off switch and means what a caller expects — keep everything — rather than
/// the old degenerate reading, which dropped everything.
#[test]
fn zero_thinning_is_the_off_switch_not_an_error() {
    let cells = cell_aggregate(120);
    let tin = tempfile::NamedTempFile::new().unwrap();
    let tout = tempfile::NamedTempFile::new().unwrap();
    write_input(tin.path(), &cells, true, None);

    let mut o = opts();
    o.assign.polygon_thinning = 0.0;
    o.assign.polygon_visibility = 0.0;
    o.density.enabled = false;
    // Count features, not placeholders: no square disposition (#745 default).
    o.simplify.collapse = CollapseMode::Drop;
    let report = convert_to_overviews(tin.path(), tout.path(), &o)
        .expect("0 must be accepted as the off switch");
    assert!(
        report.levels.iter().all(|l| l.feature_count == 120),
        "0 must keep every feature, got {:?}",
        report
            .levels
            .iter()
            .map(|l| l.feature_count)
            .collect::<Vec<_>>()
    );

    // Still nonsense, still rejected.
    let mut bad = opts();
    bad.assign.polygon_thinning = -1.0;
    assert!(convert_to_overviews(tin.path(), tout.path(), &bad).is_err());
    let mut nan = opts();
    nan.assign.polygon_thinning = f64::NAN;
    assert!(convert_to_overviews(tin.path(), tout.path(), &nan).is_err());
}

/// `verbatim()` and `is_verbatim()` must agree, and the flag must not reach
/// beyond the ladder into unrelated configuration.
#[test]
fn verbatim_is_recognizable_and_leaves_other_options_alone() {
    let base = opts().with_max_row_group_size(1234).with_cluster(true);
    assert!(!base.clone().is_verbatim());

    let v = base.clone().verbatim();
    assert!(v.is_verbatim());
    assert_eq!(v.max_row_group_size, 1234, "layout knobs are untouched");
    assert!(v.cluster, "an explicit --cluster is the caller's call");
    assert_eq!(v.levels, base.levels);
}

// ============================================================================
// Entry-zoom ladder: attribute-driven entry, overriding the gate (#364)
// ============================================================================

/// Nested polygons: the highest value sits on the physically *smallest*
/// ring, which is exactly the case geometry-ranked thinning gets backwards.
/// Returns `(geometries, values)` in row order.
fn nested_bands(sites: usize) -> (Vec<Option<Geometry<f64>>>, Vec<f64>) {
    let mags = [100.0f64, 250.0, 600.0, 1500.0, 5000.0];
    let mut geoms = Vec::new();
    let mut values = Vec::new();
    for s in 0..sites {
        let (cx, cy) = (-40.0 + (s % 8) as f64 * 9.0, 10.0 + (s / 8) as f64 * 9.0);
        for (k, m) in mags.iter().enumerate() {
            // Outermost ring (weakest) is ~4 degrees; innermost (strongest) is
            // tiny enough that every visibility gate removes it.
            let r = 4.0 * (0.06f64).powi(k as i32);
            geoms.push(Some(Geometry::Polygon(Polygon::new(
                LineString::from(vec![
                    (cx - r, cy - r),
                    (cx + r, cy - r),
                    (cx + r, cy + r),
                    (cx - r, cy + r),
                    (cx - r, cy - r),
                ]),
                vec![],
            ))));
            values.push(*m);
        }
    }
    (geoms, values)
}

/// Write nested-polygon input with the values in a `magnitude` column.
fn write_banded_input(path: &Path, sites: usize) -> Vec<f64> {
    let (geoms, values) = nested_bands(sites);
    write_input_with_f64(path, &geoms, "magnitude", &values);
    values
}

/// Count how many rows at each level carry a value at or above `min_mag`.
fn level_strong_counts(path: &Path, min_mag: f64) -> Vec<usize> {
    use arrow_array::cast::AsArray;
    use arrow_array::types::Float64Type;
    use arrow_array::Array;

    let reader = Levels::open(path).unwrap();
    let n = reader.meta().levels.len();
    (0..n)
        .map(|level| {
            let mut strong = 0usize;
            for batch in reader.read_level(level, None).unwrap() {
                let batch = batch.unwrap();
                let idx = batch.schema().index_of("magnitude").unwrap();
                let col = batch.column(idx).as_primitive::<Float64Type>();
                for i in 0..col.len() {
                    if !col.is_null(i) && col.value(i) >= min_mag {
                        strong += 1;
                    }
                }
            }
            strong
        })
        .collect()
}

/// The reported failure (#364): `--sort-key` chooses between features
/// *competing for a cell*, but the visibility gate has already dropped the
/// small strong cores on size, so coarse levels show the big weak rings.
///
/// An entry-zoom ladder must admit them regardless of size.
#[test]
fn entry_zoom_ladder_admits_strong_features_the_gate_drops() {
    use tylertoo_core::internal::overview::ladder::{EntryZoomKind, EntryZoomSpec};

    // Control: ranking only. The gate still removes the tiny cores.
    let tin = tempfile::NamedTempFile::new().unwrap();
    let tout = tempfile::NamedTempFile::new().unwrap();
    write_banded_input(tin.path(), 8);
    let control = opts().with_sort_key(Some("magnitude".to_string()));
    convert_to_overviews(tin.path(), tout.path(), &control).unwrap();
    let before = level_strong_counts(tout.path(), 5000.0);

    // Ladder: the highest value enters at the coarsest level.
    let tin2 = tempfile::NamedTempFile::new().unwrap();
    let tout2 = tempfile::NamedTempFile::new().unwrap();
    write_banded_input(tin2.path(), 8);
    let laddered = opts()
        .with_entry_zoom(Some(EntryZoomSpec::new(
            "magnitude".to_string(),
            EntryZoomKind::DenseRank { step: 1 },
        )))
        // A ladder admits the feature; the collapse disposition decides
        // what its geometry becomes there. Without one, a 6-metre core
        // admitted to a ~10 km-tolerance level is simplified away again —
        // which is why the CLI turns this on alongside a ladder.
        .with_simplify(SimplifyOptions::default().with_collapse(CollapseMode::Point));
    convert_to_overviews(tin2.path(), tout2.path(), &laddered).unwrap();
    let after = level_strong_counts(tout2.path(), 5000.0);

    assert_eq!(
        before[0], 0,
        "precondition — the gate drops every top-value \
         core at the coarsest level without a ladder (got {before:?})"
    );
    // Deterministic: 8 sites, so all 8 cores. `> 0` would pass with seven
    // of them lost, which is most of what the ladder exists to prevent.
    assert_eq!(
        after,
        vec![8; after.len()],
        "the ladder must admit EVERY top-value shape at \
         every level (before={before:?})"
    );
    validate_file(tout2.path()).unwrap();
}

/// A laddered feature enters at the rung its value earns. (The streamed vs
/// eager reader differential lives in `overview::convert`'s unit tests, #440.)
#[test]
fn entry_zoom_ladder_places_bands() {
    use tylertoo_core::internal::overview::ladder::{EntryZoomKind, EntryZoomSpec};

    let tin = tempfile::NamedTempFile::new().unwrap();
    let tout = tempfile::NamedTempFile::new().unwrap();
    write_banded_input(tin.path(), 6);
    let o = opts().with_entry_zoom(Some(EntryZoomSpec::new(
        "magnitude".to_string(),
        EntryZoomKind::DenseRank { step: 1 },
    )));
    convert_to_overviews(tin.path(), tout.path(), &o).unwrap();
    // 6 sites, strongest band present at every level from the coarsest; the
    // weakest joins only at the finest.
    // `level_strong_counts` is cumulative (`>= min_mag`), so `all` is every
    // feature and `strong` is just the top band.
    let (strong, all) = &(
        level_strong_counts(tout.path(), 5000.0),
        level_strong_counts(tout.path(), 100.0),
    );
    assert_eq!(
        *strong,
        vec![6; strong.len()],
        "the highest value enters at the coarsest level and stays"
    );
    assert_eq!(
        all[0], 6,
        "level 0 carries ONLY the strongest band — the ladder holds the other \
         four out (got {all:?})"
    );
    assert!(
        all.last().is_some_and(|&c| c > all[0]),
        "...and the weaker bands have joined by the finest level (got {all:?})"
    );
}

/// Convert `input` with `options` and return the footer's `entry_zoom` block.
fn footer_entry_zoom(
    options: &ConvertOptions,
    input: &Path,
    output: &Path,
) -> Option<tylertoo_core::internal::overview::level::EntryZoomProvenance> {
    convert_to_overviews(input, output, options).unwrap();
    let reader = Levels::open(output).unwrap();
    reader
        .meta()
        .generalization
        .as_ref()
        .unwrap()
        .entry_zoom
        .clone()
}

/// #446: the footer is the format's record of how a file was built, so a
/// laddered conversion must say it was laddered. Before the fix the footer
/// carried only `ranking: size-fallback`, which describes the unladdered
/// features and hides the mechanism that placed the rest.
///
/// The block records the ladder as RESOLVED, not as requested: the dense rank
/// stops at the finest planned zoom (250 and 100 rank past z6 at step 2 and
/// get no rung), and an explicit rung naming no value in the column (999) is
/// dropped from the ladder and so from the footer.
#[test]
fn entry_zoom_ladder_is_recorded_in_the_footer() {
    use std::collections::BTreeMap;
    use tylertoo_core::internal::overview::ladder::{EntryZoomKind, EntryZoomSpec};
    use tylertoo_core::internal::overview::level::EntryZoomProvenance;

    let dense = EntryZoomSpec::new(
        "magnitude".to_string(),
        EntryZoomKind::DenseRank { step: 2 },
    );
    let explicit = EntryZoomSpec::new(
        "magnitude".to_string(),
        EntryZoomKind::Explicit(vec![(5000.0, 2), (250.0, 5), (999.0, 4)]),
    );
    let cases = [
        (
            dense,
            EntryZoomProvenance {
                mode: "dense-rank".to_string(),
                column: "magnitude".to_string(),
                step: Some(2),
                base_zoom: Some(2),
                max_zoom: Some(6),
                rung_count: 3,
                rungs: Some(BTreeMap::from([
                    ("1500".to_string(), 4),
                    ("5000".to_string(), 2),
                    ("600".to_string(), 6),
                ])),
            },
        ),
        (
            explicit,
            EntryZoomProvenance {
                mode: "explicit".to_string(),
                column: "magnitude".to_string(),
                step: None,
                base_zoom: None,
                max_zoom: None,
                rung_count: 2,
                rungs: Some(BTreeMap::from([
                    ("250".to_string(), 5),
                    ("5000".to_string(), 2),
                ])),
            },
        ),
    ];
    for (spec, want) in &cases {
        let tin = tempfile::NamedTempFile::new().unwrap();
        let tout = tempfile::NamedTempFile::new().unwrap();
        write_banded_input(tin.path(), 4);
        let o = opts().with_entry_zoom(Some(spec.clone()));
        let got = footer_entry_zoom(&o, tin.path(), tout.path());
        assert_eq!(
            got.as_ref(),
            Some(want),
            "the footer must record the resolved ladder"
        );

        let reader = Levels::open(tout.path()).unwrap();
        let g = reader.meta().generalization.as_ref().unwrap();
        // The ranking block keeps its meaning: the cell-winner tier for
        // the features the ladder leaves to ordinary thinning.
        assert_eq!(
            g.ranking.as_ref().map(|r| r.mode.as_str()),
            Some("size-fallback")
        );
        let vr = validate_file(tout.path()).unwrap();
        assert!(vr.is_valid(), "{:?}", vr.failures().collect::<Vec<_>>());
    }
}

/// Provenance names only a ladder that placed something. No block when no
/// ladder was requested, when a `--gsd` plan leaves it nothing to anchor to,
/// or when the column holds no finite value to match (all NaN), whether the
/// rungs are derived or written by hand.
#[test]
fn entry_zoom_provenance_is_absent_when_no_ladder_applies() {
    use tylertoo_core::internal::overview::ladder::{EntryZoomKind, EntryZoomSpec};

    let ladder = |kind| Some(EntryZoomSpec::new("magnitude".to_string(), kind));
    let laddered_gsd_plan = opts()
        .with_entry_zoom(ladder(EntryZoomKind::DenseRank { step: 1 }))
        .with_levels(LevelPlan::Gsds(vec![20_000.0, 5_000.0, 1_000.0]));
    // On the banded input.
    for o in [opts(), laddered_gsd_plan.clone()] {
        let tin = tempfile::NamedTempFile::new().unwrap();
        let tout = tempfile::NamedTempFile::new().unwrap();
        write_banded_input(tin.path(), 4);
        assert_eq!(
            footer_entry_zoom(&o, tin.path(), tout.path()),
            None,
            "levels={:?}",
            o.levels
        );
    }
    // On a ladder column with no finite value.
    for kind in [
        EntryZoomKind::DenseRank { step: 1 },
        EntryZoomKind::Explicit(vec![(5000.0, 2)]),
    ] {
        let tin = tempfile::NamedTempFile::new().unwrap();
        let tout = tempfile::NamedTempFile::new().unwrap();
        let (geoms, values) = nested_bands(4);
        let nan = vec![f64::NAN; values.len()];
        write_input_with_f64(tin.path(), &geoms, "magnitude", &nan);
        let o = opts().with_entry_zoom(ladder(kind.clone()));
        assert_eq!(
            footer_entry_zoom(&o, tin.path(), tout.path()),
            None,
            "kind={kind:?}: an inert ladder records nothing"
        );
    }
}

/// The motivating ladder column is literally named `level`, which collides
/// with a reserved column and is renamed `level_` in the output (#288). The
/// block names the column as it appears in the file.
#[test]
fn entry_zoom_provenance_names_the_renamed_column() {
    use tylertoo_core::internal::overview::ladder::{EntryZoomKind, EntryZoomSpec};

    let tin = tempfile::NamedTempFile::new().unwrap();
    let tout = tempfile::NamedTempFile::new().unwrap();
    let (geoms, values) = nested_bands(4);
    write_input_with_f64(tin.path(), &geoms, "level", &values);
    let o = opts().with_entry_zoom(Some(EntryZoomSpec::new(
        "level".to_string(),
        EntryZoomKind::DenseRank { step: 1 },
    )));
    let got = footer_entry_zoom(&o, tin.path(), tout.path()).expect("ladder recorded");
    assert_eq!(got.column, "level_");

    let reader = Levels::open(tout.path()).unwrap();
    let g = reader.meta().generalization.as_ref().unwrap();
    let renamed = g.renamed_columns.as_ref().expect("rename recorded");
    assert_eq!(
        renamed.get("level_").map(String::as_str),
        Some("level"),
        "renamed_columns maps the block's column back"
    );
}

/// A `--plan` run never sees the ladder column, so the saved plan carries the
/// resolved block; and a zoom-ceilinged run records the PLANNED zoom span,
/// not the footer's truncated one, so the dense rank stays reproducible.
#[test]
fn entry_zoom_provenance_survives_a_saved_plan_and_a_zoom_ceiling() {
    use tylertoo_core::internal::overview::ladder::{EntryZoomKind, EntryZoomSpec};

    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("in.parquet");
    write_banded_input(&input, 4);
    let plan = dir.path().join("convert.plan");
    let ladder = Some(EntryZoomSpec::new(
        "magnitude".to_string(),
        EntryZoomKind::DenseRank { step: 2 },
    ));

    let capped = opts()
        .with_entry_zoom(ladder.clone())
        .with_save_plan(Some(plan.clone()))
        .with_zoom_ceiling(Some(4));
    let capped_out = dir.path().join("capped.parquet");
    let from_scan = footer_entry_zoom(&capped, &input, &capped_out).expect("ladder recorded");
    assert_eq!(from_scan.base_zoom, Some(2));
    assert_eq!(
        from_scan.max_zoom,
        Some(6),
        "the planned finest zoom, not the ceiling"
    );
    assert_eq!(from_scan.rung_count, 3);
    let reader = Levels::open(&capped_out).unwrap();
    let g = reader.meta().generalization.as_ref().unwrap();
    assert_eq!(g.zoom_ceiling, Some(4));
    assert!(reader.meta().levels.iter().all(|l| l.zoom <= Some(4)));

    let replay = opts().with_entry_zoom(ladder).with_plan(Some(plan));
    let from_plan = footer_entry_zoom(&replay, &input, &dir.path().join("replay.parquet"));
    assert_eq!(
        from_plan,
        Some(from_scan),
        "the --plan run stamps the block the scan resolved"
    );
}

/// #364: the ladder ranks the DISTINCT values of the rows that become
/// features, so one extra value seen from a rejected row (a false `--filter`
/// predicate, a null or unusable geometry, a `--bbox` miss) shifts every
/// weaker feature by a whole `step`. This puts a row in exactly that gap.
#[test]
fn entry_zoom_ladder_ignores_rejected_rows() {
    use tylertoo_core::internal::overview::ladder::{EntryZoomKind, EntryZoomSpec};

    let tin = tempfile::NamedTempFile::new().unwrap();
    let tout = tempfile::NamedTempFile::new().unwrap();
    write_banded_input(tin.path(), 6);
    let o = opts()
        .with_entry_zoom(Some(EntryZoomSpec::new(
            "magnitude".to_string(),
            EntryZoomKind::DenseRank { step: 1 },
        )))
        // Excludes the strongest band, so the rows carrying the top
        // distinct value never become features. If the ladder still sees
        // that value, it spends rung 0 on a value that is not in the
        // output and every surviving band enters one zoom too late.
        .with_filter(Some("magnitude < 2000".to_string()));
    convert_to_overviews(tin.path(), tout.path(), &o).unwrap();
    let strong = level_strong_counts(tout.path(), 1500.0);
    assert!(
        strong[0] > 0,
        "a filtered-out row must not take rung 0: the surviving strongest band \
         enters at the coarsest level ({strong:?})"
    );
}

/// #428: NaN is how plenty of sources spell nodata in a float column, and one
/// in the `--sort-key` column used to reach `Priority::beats`, which answers
/// false in BOTH directions for it — not a strict weak order. The row that
/// holds a cell then keeps it whatever its key says (so the documented
/// "larger key wins" rule inverts wherever a NaN row comes first), and the
/// `sort_by`s built on the same comparator are free to permute, which breaks
/// byte-identity between runs.
///
/// A NaN-keyed feature must be treated as KEYLESS — ranked with the rows that
/// have no key at all — and never dropped: it is a feature with an unrankable
/// attribute, not a bad feature.
#[test]
fn nan_sort_key_rows_are_keyless_not_dropped() {
    // Three pairs, far enough apart to own a coarse cell each, close enough
    // within a pair to contest one. The NaN row of each pair comes FIRST, so
    // it is the incumbent every challenger has to beat.
    let mut geoms = Vec::new();
    let mut values = Vec::new();
    for k in 0..3 {
        let (x, y) = (-60.0 + k as f64 * 60.0, 10.0);
        geoms.push(Some(Geometry::Point(Point::new(x, y))));
        values.push(f64::NAN);
        geoms.push(Some(Geometry::Point(Point::new(x + 0.0001, y + 0.0001))));
        values.push(100.0 + k as f64);
    }

    // Twice: same input, same options, same answer — a
    // comparator that is not a total order is free to differ here.
    let mut per_run = Vec::new();
    for _ in 0..2 {
        let tin = tempfile::NamedTempFile::new().unwrap();
        let tout = tempfile::NamedTempFile::new().unwrap();
        write_input_with_f64(tin.path(), &geoms, "rank", &values);
        let o = opts().with_sort_key(Some("rank".to_string()));
        let report = convert_to_overviews(tin.path(), tout.path(), &o)
            .unwrap_or_else(|e| panic!("conversion failed: {e}"));
        assert_eq!(
            report.input_features, 6,
            "a NaN sort key must not drop the feature"
        );
        validate_file(tout.path()).unwrap();

        let reader = Levels::open(tout.path()).unwrap();
        let levels = reader.num_levels();
        let ids: Vec<Vec<i64>> = (0..levels)
            .map(|l| {
                read_level_ids_geoms(tout.path(), l)
                    .into_iter()
                    .map(|(id, _)| id)
                    .collect()
            })
            .collect();
        per_run.push(ids);
    }
    assert_eq!(
        per_run[0], per_run[1],
        "two runs over the same input must agree"
    );
    let ids = &per_run[0];
    assert_eq!(
        ids.last().unwrap(),
        &vec![0, 1, 2, 3, 4, 5],
        "the canonical level keeps every row, NaN key or not (got {ids:?})"
    );
    assert_eq!(
        ids[0],
        vec![1, 3, 5],
        "each coarse cell goes to the row with a real key — a NaN ranks as a \
         missing key, which loses to any key at all (got {ids:?})"
    );
}

/// A ladder column that does not exist is a configuration error, reported
/// before any conversion work rather than silently ignored.
#[test]
fn entry_zoom_missing_column_is_rejected() {
    use tylertoo_core::internal::overview::ladder::{EntryZoomKind, EntryZoomSpec};

    let tin = tempfile::NamedTempFile::new().unwrap();
    let tout = tempfile::NamedTempFile::new().unwrap();
    write_banded_input(tin.path(), 2);
    let o = opts().with_entry_zoom(Some(EntryZoomSpec::new(
        "nope".to_string(),
        EntryZoomKind::DenseRank { step: 1 },
    )));
    let err = convert_to_overviews(tin.path(), tout.path(), &o).unwrap_err();
    assert!(
        matches!(
            err,
            ConvertError::InvalidConfig(InvalidOption::EntryZoomColumnMissing { ref column, .. })
                if column == "nope"
        ),
        "got {err}"
    );
}

/// An explicit spec whose rungs all miss the column's values is reported as
/// that: the column and the requested values, not "named no values", which
/// sends the reader looking at a spec that did name values.
#[test]
fn entry_zoom_rungs_matching_no_value_are_rejected_by_name() {
    use tylertoo_core::internal::overview::ladder::{EntryZoomKind, EntryZoomSpec};

    let tin = tempfile::NamedTempFile::new().unwrap();
    let tout = tempfile::NamedTempFile::new().unwrap();
    write_banded_input(tin.path(), 2);
    let o = opts().with_entry_zoom(Some(EntryZoomSpec::new(
        "magnitude".to_string(),
        EntryZoomKind::Explicit(vec![(999.0, 2), (42.5, 4)]),
    )));
    let err = convert_to_overviews(tin.path(), tout.path(), &o).unwrap_err();
    let ConvertError::InvalidConfig(reason @ InvalidOption::EntryZoomLadder { .. }) = &err else {
        panic!("got {err}");
    };
    let m = reason.to_string();
    assert!(!m.contains("named no values"), "{m}");
    for want in ["magnitude", "999", "42.5"] {
        assert!(m.contains(want), "{want} missing from {m}");
    }
}

// ============================================================================
// Class 8: zero-row levels after thinning (empty-level omission, all routes)
// ============================================================================

#[test]
fn empty_coarse_levels_omitted_across_pipelines() {
    // Tiny lines fail the visibility gate at every coarse level: with
    // coalescing off those levels are empty and must be omitted (not written,
    // not crashed on — #211 auto-clamp), leaving a valid file with fewer
    // levels.
    let tiny_lines: Vec<Option<Geometry<f64>>> = (0..4)
        .map(|i| {
            let x = 10.0 + i as f64 * 5.0;
            Some(Geometry::LineString(LineString::from(vec![
                (x, 20.0),
                (x + 0.00005, 20.00005),
            ])))
        })
        .collect();

    for coalesce in [false, true] {
        let tin = tempfile::NamedTempFile::new().unwrap();
        let tout = tempfile::NamedTempFile::new().unwrap();
        write_input(tin.path(), &tiny_lines, true, None);
        let o = ConvertOptions::default()
            .with_levels(LevelPlan::ZoomRange {
                min_zoom: 0,
                max_zoom: 10,
            })
            .with_coalesce_lines(coalesce);
        let report = convert_to_overviews(tin.path(), tout.path(), &o)
            .unwrap_or_else(|e| panic!("coalesce={coalesce}: failed: {e}"));
        assert!(
            !report.levels.is_empty() && report.levels.len() <= 11,
            "coalesce={coalesce}"
        );
        let vr = validate_file(tout.path()).unwrap();
        assert!(
            vr.is_valid(),
            "coalesce={coalesce}: {:?}",
            vr.failures().collect::<Vec<_>>()
        );
    }
}

#[test]
fn empty_coarse_levels_omitted_with_clustering() {
    // Same omission contract on the clustering route: a single point dataset
    // over a wide zoom range keeps every level nonempty, while a clustered
    // conversion of points that all defer still validates.
    let tin = tempfile::NamedTempFile::new().unwrap();
    let tout = tempfile::NamedTempFile::new().unwrap();
    write_input(tin.path(), &spread_points(5), true, None);
    let o = ConvertOptions::default()
        .with_cluster(true)
        .with_levels(LevelPlan::ZoomRange {
            min_zoom: 0,
            max_zoom: 10,
        });
    let report = convert_to_overviews(tin.path(), tout.path(), &o).unwrap();
    assert_eq!(report.input_features, 5);
    let vr = validate_file(tout.path()).unwrap();
    assert!(
        vr.is_valid(),
        "failures: {:?}",
        vr.failures().collect::<Vec<_>>()
    );
}

// ============================================================================
// Class 9: export-pmtiles hostile inputs
// ============================================================================

/// #452: an overview file whose geometry column is gone names the file.
#[test]
fn export_names_an_overview_file_without_geometry() {
    let tovr = tempfile::NamedTempFile::new().unwrap();
    make_valid_overview(tovr.path());
    let open = || open_parquet(std::fs::File::open(tovr.path()).unwrap()).unwrap();
    let source = open();
    let kvs = source
        .metadata()
        .file_metadata()
        .key_value_metadata()
        .unwrap()
        .clone();
    let row_groups = source.metadata().num_row_groups();
    let keep: Vec<usize> = (0..source.schema().fields().len())
        .filter(|&i| source.schema().field(i).name() != "levels")
        .collect();
    let schema = Arc::new(source.schema().project(&keep).unwrap());

    let tbad = tempfile::NamedTempFile::new().unwrap();
    let mut writer =
        ArrowWriter::try_new(std::fs::File::create(tbad.path()).unwrap(), schema, None).unwrap();
    for rg in 0..row_groups {
        for batch in open().with_row_groups(vec![rg]).build().unwrap() {
            writer
                .write(&batch.unwrap().project(&keep).unwrap())
                .unwrap();
        }
        writer.flush().unwrap();
    }
    for kv in kvs.into_iter().filter(|kv| kv.key == "geo:overviews") {
        writer.append_key_value_metadata(kv);
    }
    writer.close().unwrap();

    let tout = tempfile::NamedTempFile::new().unwrap();
    let err = export_pmtiles(tbad.path(), tout.path(), &ExportOptions::default()).unwrap_err();
    assert!(matches!(err, ExportError::Reader(_)), "got: {err:?}");
    let msg = err.to_string();
    assert!(msg.contains(&tbad.path().display().to_string()), "{msg}");
}

#[test]
fn export_non_overview_parquet_errors() {
    // A plain GeoParquet file (no `geo:overviews` key) is rejected with the
    // typed reader error, not a panic.
    let tin = tempfile::NamedTempFile::new().unwrap();
    let tout = tempfile::NamedTempFile::new().unwrap();
    write_input(tin.path(), &spread_points(3), true, None);
    let err = export_pmtiles(tin.path(), tout.path(), &ExportOptions::default()).unwrap_err();
    assert!(
        matches!(
            err,
            ExportError::Reader(ReaderError::MissingOverviewsKey { .. })
        ),
        "got: {err}"
    );
}

#[test]
fn export_truncated_file_errors() {
    let tovr = tempfile::NamedTempFile::new().unwrap();
    make_valid_overview(tovr.path());
    let len = std::fs::metadata(tovr.path()).unwrap().len();

    let ttrunc = tempfile::NamedTempFile::new().unwrap();
    let bytes = std::fs::read(tovr.path()).unwrap();
    std::fs::write(ttrunc.path(), &bytes[..(len as usize) / 2]).unwrap();

    let tout = tempfile::NamedTempFile::new().unwrap();
    let err = export_pmtiles(ttrunc.path(), tout.path(), &ExportOptions::default()).unwrap_err();
    assert!(matches!(err, ExportError::Reader(_)), "got: {err}");
}

#[test]
fn export_footer_data_mismatch_errors() {
    // Footer declares levels that the rows do not have: the reader must
    // reject the file on open instead of reading others.
    let tovr = tempfile::NamedTempFile::new().unwrap();
    make_valid_overview(tovr.path());

    let tbad = tempfile::NamedTempFile::new().unwrap();
    rewrite_with_tampered_footer(tovr.path(), tbad.path(), |v| {
        let levels = v["levels"].as_array_mut().unwrap();
        let last = levels.len() - 1;
        levels[last]["index"] = serde_json::json!(200);
    });
    let tout = tempfile::NamedTempFile::new().unwrap();
    let err = export_pmtiles(tbad.path(), tout.path(), &ExportOptions::default()).unwrap_err();
    assert!(matches!(err, ExportError::Reader(_)), "got: {err}");
}

/// A file of the format before this one is refused by export and by
/// `validate`, each saying what to do.
#[test]
fn a_file_of_the_older_format_is_refused_with_what_to_do() {
    let tovr = tempfile::NamedTempFile::new().unwrap();
    make_valid_overview(tovr.path());
    let told = tempfile::NamedTempFile::new().unwrap();
    rewrite_with_tampered_footer(tovr.path(), told.path(), |v| {
        *v = serde_json::json!({
            "version": "0.2.0", "mode": "duplicating", "canonical_level": 0,
            "levels": [{"row_group_end": 0, "gsd": 1000.0, "zoom": 4}],
        });
    });
    let want = "overview format 0.2.0 is older than this build reads (0.3): \
                convert the source again to get a current file";
    let tout = tempfile::NamedTempFile::new().unwrap();
    let err = export_pmtiles(told.path(), tout.path(), &ExportOptions::default()).unwrap_err();
    assert!(matches!(err, ExportError::Reader(_)), "got: {err}");
    assert!(err.to_string().contains(want), "{err}");
    let report = validate_file(told.path()).unwrap();
    let failed: Vec<_> = report.failures().map(|c| c.message.as_str()).collect();
    assert_eq!(failed, [want]);
    // As a source it would give every feature once per level.
    let err = convert_to_overviews(told.path(), tout.path(), &opts()).unwrap_err();
    assert!(err.to_string().contains(want), "{err}");
}

/// Category columns that are null throughout one row group, or the file: their
/// dictionary is empty there, and no option that reads one looks into it.
#[test]
fn an_empty_dictionary_reads_as_nulls() {
    use arrow_array::types::Int8Type;
    use arrow_array::{ArrayRef, DictionaryArray, Float64Array, Int8Array, StringArray};
    use tylertoo_io::test_support::WriterProperties;

    let nulls = || (0..50).map(|_| None);
    let keys = || {
        nulls()
            .chain((0..50).map(|i| Some(i % 2)))
            .collect::<Int8Array>()
    };
    let dictionary = |keys: Int8Array, values: ArrayRef| -> ArrayRef {
        Arc::new(DictionaryArray::<Int8Type>::try_new(keys, values).unwrap())
    };
    let text = || -> ArrayRef { Arc::new(StringArray::from(vec!["a", "b"])) };
    let never = nulls().chain(nulls()).collect::<Int8Array>();
    let columns: Vec<(Field, ArrayRef)> = [
        ("kind", dictionary(keys(), text())),
        ("never", dictionary(never, text())),
        (
            "rank",
            dictionary(keys(), Arc::new(Float64Array::from(vec![1.5, 2.5]))),
        ),
        (
            "code",
            dictionary(keys(), Arc::new(Int64Array::from(vec![7, 8]))),
        ),
    ]
    .into_iter()
    .map(|(name, column)| (Field::new(name, column.data_type().clone(), true), column))
    .collect();
    let dir = tempfile::tempdir().unwrap();
    let path = |name: &str| dir.path().join(name);
    let groups = WriterProperties::builder()
        .set_max_row_group_row_count(Some(50))
        .build();
    let points: Vec<_> = (0..100)
        .map(|i| Some(Geometry::Point(Point::new(f64::from(i), 1.0))))
        .collect();
    testutil::write_input_as(&path("in"), &points, true, columns, Some(groups));
    for (name, options) in [
        ("plain", opts()),
        ("filter", opts().with_filter(Some("kind = 'a'".into()))),
        (
            "null",
            opts().with_filter(Some("never IS NULL AND kind IS NULL".into())),
        ),
        ("sort", opts().with_sort_key(Some("rank".into()))),
    ] {
        let report = convert_to_overviews(path("in"), path("out"), &options);
        let kept = report
            .unwrap_or_else(|e| panic!("{name}: {e}"))
            .input_features;
        let want = match name {
            "filter" => 25,
            "null" => 50,
            _ => 100,
        };
        assert_eq!(kept, want, "{name}");
        let checked = validate_file(path("out")).unwrap();
        assert_eq!(checked.failures().count(), 0, "{name}");
        // Read again as a source, and tiled.
        convert_to_overviews(path("out"), path("again"), &opts()).unwrap();
        export_pmtiles(path("again"), path("tiles"), &ExportOptions::default()).unwrap();
    }
}

/// A conversion that fails while it writes leaves the file that was there, and
/// nothing beside it.
#[test]
fn a_failed_conversion_leaves_the_overview_that_was_there() {
    let dir = tempfile::tempdir().unwrap();
    let (input, out) = (dir.path().join("in"), dir.path().join("out"));
    write_input(&input, &spread_points(6), true, None);
    convert_to_overviews(&input, &out, &opts()).unwrap();
    let before = std::fs::read(&out).unwrap();
    // Only the pass that writes reads the attributes.
    let metadata = open_parquet(std::fs::File::open(&input).unwrap()).unwrap();
    let group = metadata.metadata().row_group(0);
    let name = group.columns().iter();
    let name = name.filter(|c| c.column_path().string() == "name");
    let (start, len) = name.last().unwrap().byte_range();
    let mut bytes = std::fs::read(&input).unwrap();
    bytes[start as usize..(start + len) as usize].fill(0xff);
    std::fs::write(&input, bytes).unwrap();
    let err = convert_to_overviews(&input, &out, &opts()).unwrap_err();
    assert!(!matches!(err, ConvertError::NoData), "{err}");
    assert_eq!(std::fs::read(&out).unwrap(), before);
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 2, "{err}");
}

/// An overview that holds only a part of the features is no source: the output
/// would pass for the whole dataset.
#[test]
fn an_overview_of_a_part_of_the_data_is_refused_as_a_source() {
    let whole = tempfile::NamedTempFile::new().unwrap();
    make_valid_overview(whole.path());
    let out = tempfile::NamedTempFile::new().unwrap();
    convert_to_overviews(whole.path(), out.path(), &opts()).unwrap();
    let part = tempfile::NamedTempFile::new().unwrap();
    for (key, value, want) in [
        (
            "zoom_ceiling",
            serde_json::json!(4),
            "the overview file is partial: it was built with a zoom ceiling of z4",
        ),
        (
            "source_subset",
            serde_json::json!(true),
            "the overview file is one data shard of a sharded build",
        ),
    ] {
        rewrite_with_tampered_footer(whole.path(), part.path(), |v| {
            v["generalization"][key] = value.clone();
        });
        let err = convert_to_overviews(part.path(), out.path(), &opts()).unwrap_err();
        assert!(err.to_string().contains(want), "{key}: {err}");
        assert!(err.to_string().contains("source data"), "{key}: {err}");
    }
}

// ============================================================================
// Issue #188: antimeridian downstream behavior pins
// ============================================================================
//
// PR #186 (class 4 above) pinned that antimeridian/polar inputs never crash.
// These tests pin what the verbatim contract does DOWNSTREAM: the bbox math
// never produces a wrapped bbox, and export smears an antimeridian-crossing
// polygon across the whole world row. They document current behavior, not
// desired behavior. See `context/ANTIMERIDIAN.md`.

#[test]
fn antimeridian_suspect_features_warned_normal_inputs_clean() {
    // Convert-time detection (#188 follow-up): a feature whose bbox spans
    // more than 180° of longitude is counted as antimeridian-suspect and
    // surfaced via `ConvertReport::antimeridian_suspect_features` plus ONE
    // aggregate `log::warn!` at the end of convert. Detection only — the
    // geometry itself is stored verbatim, never mutated.
    let suspect = Geometry::Polygon(Polygon::new(
        LineString::from(vec![
            (-179.9, -0.1),
            (179.9, -0.1),
            (179.9, 0.1),
            (-179.9, 0.1),
            (-179.9, -0.1),
        ]),
        vec![],
    ));
    let geoms: Vec<Option<Geometry<f64>>> = vec![
        Some(suspect),
        Some(Geometry::Point(Point::new(10.0, 10.0))),
        Some(Geometry::Point(Point::new(-170.0, 5.0))),
    ];
    let tin = tempfile::NamedTempFile::new().unwrap();
    let tout = tempfile::NamedTempFile::new().unwrap();
    write_input(tin.path(), &geoms, true, None);
    let report = convert_to_overviews(tin.path(), tout.path(), &opts()).unwrap();
    assert_eq!(
        report.antimeridian_suspect_features, 1,
        "exactly the wide polygon is flagged"
    );

    // A normal (wide but < 180°) dataset triggers nothing.
    let normal: Vec<Option<Geometry<f64>>> = vec![
        Some(Geometry::LineString(LineString::from(vec![
            (-80.0, 0.0),
            (80.0, 10.0),
        ]))),
        Some(Geometry::Point(Point::new(0.0, 0.0))),
    ];
    let tin = tempfile::NamedTempFile::new().unwrap();
    let tout = tempfile::NamedTempFile::new().unwrap();
    write_input(tin.path(), &normal, true, None);
    let report = convert_to_overviews(tin.path(), tout.path(), &opts()).unwrap();
    assert_eq!(
        report.antimeridian_suspect_features, 0,
        "sub-180° extents are not flagged"
    );
    assert_eq!(report.wrapped_features, 0, "nothing reaches past ±180°");
}

#[test]
fn antimeridian_polygon_export_smears_world_row() {
    // End-to-end: one 0.2°-wide polygon straddling ±180° at the equator.
    // A wrap-aware exporter would emit ~2 tile columns per zoom (one on each
    // side of ±180°); the verbatim rectangle instead intersects EVERY column,
    // so the finest zoom (z6, 64 columns × 2 equator rows) writes ~128 tiles.
    let tin = tempfile::NamedTempFile::new().unwrap();
    let tovr = tempfile::NamedTempFile::new().unwrap();
    let tout = tempfile::NamedTempFile::new().unwrap();
    let geoms: Vec<Option<Geometry<f64>>> = vec![Some(Geometry::Polygon(Polygon::new(
        LineString::from(vec![
            (-179.9, -0.1),
            (179.9, -0.1),
            (179.9, 0.1),
            (-179.9, 0.1),
            (-179.9, -0.1),
        ]),
        vec![],
    )))];
    write_input(tin.path(), &geoms, true, None);
    convert_to_overviews(tin.path(), tovr.path(), &opts()).unwrap();
    let report = export_pmtiles(tovr.path(), tout.path(), &ExportOptions::default()).unwrap();

    for z in &report.zooms {
        eprintln!("z{}: {} tiles", z.zoom, z.tile_count);
    }
    let finest = report.zooms.last().unwrap();
    assert_eq!(finest.zoom, 6);
    assert!(
        finest.tile_count >= 64,
        "PIN: export smears the polygon across the full world row at z6 \
         (>= 64 tile columns), got {} tiles",
        finest.tile_count
    );
}

// ============================================================================
// Issue #342: coordinates past ±180° wrap, as in tippecanoe
// ============================================================================

/// A lon/lat rectangle as a polygon.
fn lnglat_rect(lng_min: f64, lat_min: f64, lng_max: f64, lat_max: f64) -> Geometry<f64> {
    Geometry::Polygon(Polygon::new(
        LineString::from(vec![
            (lng_min, lat_min),
            (lng_max, lat_min),
            (lng_max, lat_max),
            (lng_min, lat_max),
            (lng_min, lat_min),
        ]),
        vec![],
    ))
}

/// The #342 reproducer end to end: a cell overhanging +180° plus a control.
/// tippecanoe draws the overhang's 180°–181° part at the west edge of the
/// map; tylertoo used to clip it away and write no west-edge tile at all.
/// The convert must not count the cell as lost either, since nothing is.
#[test]
fn overhanging_cell_is_drawn_on_both_sides_of_the_antimeridian() {
    use tylertoo_core::internal::decode::{decode_pmtiles, DecodeOptions};

    let geoms: Vec<Option<Geometry<f64>>> = vec![
        Some(lnglat_rect(178.0, -1.0, 181.0, 1.0)), // id 0: overhangs
        Some(lnglat_rect(10.0, -1.0, 12.0, 1.0)),   // id 1: control
    ];
    let tin = tempfile::NamedTempFile::new().unwrap();
    let tovr = tempfile::NamedTempFile::new().unwrap();
    let tout = tempfile::NamedTempFile::new().unwrap();
    write_input(tin.path(), &geoms, true, None);
    let convert = convert_to_overviews(tin.path(), tovr.path(), &opts()).unwrap();
    assert_eq!(
        convert.out_of_range_features, 0,
        "a wrapped overhang is not lost"
    );
    assert_eq!(
        convert.wrapped_features, 1,
        "the overhang is reported as wrapped (#644)"
    );
    export_pmtiles(tovr.path(), tout.path(), &ExportOptions::default()).unwrap();

    let dec = tempfile::NamedTempFile::new().unwrap();
    decode_pmtiles(tout.path(), dec.path(), &DecodeOptions::default()).unwrap();
    let rows = read_decoded_rows(dec.path());
    let lng_range = |g: &Geometry<f64>| {
        use geo::BoundingRect;
        let r = g.bounding_rect().unwrap();
        (r.min().x, r.max().x)
    };
    let zooms: std::collections::BTreeSet<u8> = rows
        .iter()
        .filter(|(_, id, _)| *id == Some(0))
        .map(|(z, _, _)| *z)
        .collect();
    assert!(!zooms.is_empty(), "the cell is tiled");
    for z in zooms {
        let cell: Vec<(f64, f64)> = rows
            .iter()
            .filter(|(rz, id, _)| *rz == z && *id == Some(0))
            .map(|(_, _, g)| lng_range(g))
            .collect();
        assert!(
            cell.iter().any(|&(lo, _)| lo < -179.5),
            "z{z}: the 180°–181° part must be drawn at the west \
             edge; decoded extents {cell:?}"
        );
        assert!(
            cell.iter().any(|&(_, hi)| hi > 178.5),
            "z{z}: the in-range part stays east; {cell:?}"
        );
    }
    // The archive advertises a valid bbox, not lng 181.
    let archive = tylertoo_core::internal::archive_index::ArchiveIndex::open(tout.path()).unwrap();
    let header = archive.header();
    assert!(
        header.max_lon <= 180.0 && header.min_lon >= -180.0,
        "header bounds {header:?}"
    );
}

/// #643: export draws the overhang's 180°–181° part at the west edge, so a
/// `--bbox` around lng -179.5 must select the cell .
#[test]
fn bbox_on_the_far_side_of_the_antimeridian_selects_the_overhang() {
    let geoms: Vec<Option<Geometry<f64>>> = vec![
        Some(lnglat_rect(178.0, -1.0, 181.0, 1.0)), // id 0: overhangs
        Some(lnglat_rect(10.0, -1.0, 12.0, 1.0)),   // id 1: control
    ];
    let tin = tempfile::NamedTempFile::new().unwrap();
    let tout = tempfile::NamedTempFile::new().unwrap();
    write_input(tin.path(), &geoms, true, None);
    let options = opts().with_bbox(Some([-180.0, -1.0, -179.0, 1.0]));
    convert_to_overviews(tin.path(), tout.path(), &options).unwrap_or_else(|e| panic!("{e}"));
    let canonical = Levels::open(tout.path()).unwrap().num_levels() - 1;
    let ids: Vec<i64> = read_level_ids_geoms(tout.path(), canonical)
        .into_iter()
        .map(|(id, _)| id)
        .collect();
    assert_eq!(ids, vec![0]);
}

/// A dataset on the 0..360 longitude convention tiles at its wrapped
/// position, as tippecanoe tiles it. Before #342 every feature counted as
/// out of range and the convert failed with nothing left to tile.
#[test]
fn zero_to_360_dataset_converts_and_tiles_at_wrapped_longitudes() {
    use tylertoo_core::internal::decode::{decode_pmtiles, DecodeOptions};

    let geoms: Vec<Option<Geometry<f64>>> = [200.0, 250.0, 300.0, 350.0]
        .iter()
        .map(|&lng| Some(Geometry::Point(Point::new(lng, 10.0))))
        .collect();
    let tin = tempfile::NamedTempFile::new().unwrap();
    let tovr = tempfile::NamedTempFile::new().unwrap();
    let tout = tempfile::NamedTempFile::new().unwrap();
    write_input(tin.path(), &geoms, true, None);
    let convert = convert_to_overviews(tin.path(), tovr.path(), &opts())
        .unwrap_or_else(|e| panic!("0..360 input must convert: {e}"));
    assert_eq!(convert.out_of_range_features, 0);
    assert_eq!(
        convert.wrapped_features, 4,
        "every 0..360 feature is reported as wrapped (#644)"
    );
    export_pmtiles(tovr.path(), tout.path(), &ExportOptions::default()).unwrap();

    let dec = tempfile::NamedTempFile::new().unwrap();
    decode_pmtiles(tout.path(), dec.path(), &DecodeOptions::default()).unwrap();
    let rows = read_decoded_rows(dec.path());
    for (id, lng) in [(0, -160.0), (1, -110.0), (2, -60.0), (3, -10.0)] {
        let drawn: Vec<&Geometry<f64>> = rows
            .iter()
            .filter(|(_, rid, _)| *rid == Some(id))
            .map(|(_, _, g)| g)
            .collect();
        assert!(!drawn.is_empty(), "feature {id} must be tiled");
        assert!(
            drawn
                .iter()
                .all(|g| matches!(g, Geometry::Point(p) if (p.x() - lng).abs() < 0.01)),
            "feature {id} must be drawn at lng {lng}: {drawn:?}"
        );
    }
}

// ---------------------------------------------------------------------------
// Property selection (#386)
// ---------------------------------------------------------------------------

/// `include` keeps only the named properties (plus geometry and the
/// reserved columns the writer appends); `exclude` drops the named ones;
/// both pipelines agree.
#[test]
fn property_selection_narrows_the_overview_columns() {
    use tylertoo_core::internal::overview::properties::PropertySelection;

    let tin = tempfile::NamedTempFile::new().unwrap();
    write_input(tin.path(), &spread_points(4), true, Some("extra"));

    // include: only `name`.
    let tout = tempfile::NamedTempFile::new().unwrap();
    let o = opts()
        .with_properties(PropertySelection::default().with_include(Some(vec!["name".to_string()])));
    convert_to_overviews(tin.path(), tout.path(), &o).expect("include converts");
    let names = published_names(tout.path());
    assert!(names.contains(&"name".to_string()), "{names:?}");
    assert!(names.contains(&"geometry".to_string()), "{names:?}");
    // #401: the selection does not read the input covering, and the
    // writer still emits its own.
    assert!(names.contains(&"bbox".to_string()), "{names:?}");
    assert!(!names.contains(&"id".to_string()), "{names:?}");
    assert!(!names.contains(&"extra".to_string()), "{names:?}");

    // exclude: drop `extra` only.
    let tout = tempfile::NamedTempFile::new().unwrap();
    let o = opts()
        .with_properties(PropertySelection::default().with_exclude(vec!["extra".to_string()]));
    convert_to_overviews(tin.path(), tout.path(), &o).expect("exclude converts");
    let names = published_names(tout.path());
    assert!(names.contains(&"id".to_string()), "{names:?}");
    assert!(names.contains(&"name".to_string()), "{names:?}");
    assert!(!names.contains(&"extra".to_string()), "{names:?}");

    // exclude_all: geometry only — the rows still convert.
    let tout = tempfile::NamedTempFile::new().unwrap();
    let o = opts().with_properties(PropertySelection::default().with_exclude_all(true));
    let report = convert_to_overviews(tin.path(), tout.path(), &o).expect("exclude_all converts");
    assert_eq!(report.input_features, 4);
    let names = published_names(tout.path());
    for dropped in ["id", "name", "extra"] {
        assert!(!names.contains(&dropped.to_string()), "{names:?}");
    }
    assert!(names.contains(&"geometry".to_string()));
}

/// A knob that reads an excluded column is an error naming the knob, and a
/// misspelled include is an error too — silently converting without the
/// column the caller asked for would be worse than stopping.
#[test]
fn property_selection_rejects_knob_columns_and_typos() {
    use tylertoo_core::internal::overview::properties::PropertySelection;

    let tin = tempfile::NamedTempFile::new().unwrap();
    write_input(tin.path(), &spread_points(4), true, Some("extra"));
    let tout = tempfile::NamedTempFile::new().unwrap();

    let o = opts()
        .with_filter(Some("extra > 0".to_string()))
        .with_properties(PropertySelection::default().with_exclude(vec!["extra".to_string()]));
    let err = convert_to_overviews(tin.path(), tout.path(), &o).unwrap_err();
    let msg = err.to_string();
    assert!(
        msg.contains("\"extra\"") && msg.contains("--filter"),
        "{msg}"
    );

    // #401: the filter binds `EXTRA` to `extra` case-insensitively, so the
    // knob check must too: the same friendly error, not a bind failure.
    let o = opts()
        .with_filter(Some("EXTRA > 0".to_string()))
        .with_properties(PropertySelection::default().with_exclude(vec!["extra".to_string()]));
    let msg = convert_to_overviews(tin.path(), tout.path(), &o)
        .unwrap_err()
        .to_string();
    assert!(
        msg.contains("property \"extra\" is excluded but --filter reads it"),
        "{msg}"
    );

    // #401: the `bbox` covering is regenerated by the writer, so naming it
    // in an include list is an error rather than a silent no-op.
    let o = opts().with_properties(
        PropertySelection::default()
            .with_include(Some(vec!["name".to_string(), "bbox".to_string()])),
    );
    let msg = convert_to_overviews(tin.path(), tout.path(), &o)
        .unwrap_err()
        .to_string();
    assert!(
        msg.contains("\"bbox\"") && msg.contains("regenerates"),
        "{msg}"
    );

    let o = opts()
        .with_sort_key(Some("extra".to_string()))
        .with_properties(PropertySelection::default().with_include(Some(vec!["name".to_string()])));
    let msg = convert_to_overviews(tin.path(), tout.path(), &o)
        .unwrap_err()
        .to_string();
    assert!(msg.contains("--sort-key"), "{msg}");

    let o = opts()
        .with_properties(PropertySelection::default().with_include(Some(vec!["nmae".to_string()])));
    let msg = convert_to_overviews(tin.path(), tout.path(), &o)
        .unwrap_err()
        .to_string();
    assert!(
        msg.contains("\"nmae\"") && msg.contains("\"name\""),
        "{msg}"
    );
}

/// #401 review: the covering the input's `geo` metadata declares is the
/// covering whatever its name and child type. An integer-typed `extent`
/// matches neither the default names nor the four-float rule, so this
/// passes only if the declaration reaches the convert-side selection.
#[test]
fn property_selection_honours_the_declared_covering() {
    use arrow_array::{Array, ArrayRef, Int32Array, StructArray};
    use tylertoo_core::internal::overview::properties::PropertySelection;

    let wkb_point = |x: f64, y: f64| {
        let mut b = vec![1u8];
        b.extend_from_slice(&1u32.to_le_bytes());
        b.extend_from_slice(&x.to_le_bytes());
        b.extend_from_slice(&y.to_le_bytes());
        b
    };
    let points: Vec<Vec<u8>> = (0..4)
        .map(|i| wkb_point(-60.0 + f64::from(i) * 20.0, -30.0 + f64::from(i) * 12.0))
        .collect();
    let mut md = std::collections::HashMap::new();
    md.insert(
        "ARROW:extension:name".to_string(),
        "geoarrow.wkb".to_string(),
    );
    let child = |n: &str| Arc::new(Field::new(n, DataType::Int32, true));
    let int = |v: i32| Arc::new(Int32Array::from(vec![v; 4])) as ArrayRef;
    let extent = StructArray::from(vec![
        (child("xmin"), int(-60)),
        (child("ymin"), int(-30)),
        (child("xmax"), int(0)),
        (child("ymax"), int(6)),
    ]);
    let schema = Arc::new(Schema::new(vec![
        Field::new("id", DataType::Int64, false),
        Field::new("geometry", DataType::Binary, true).with_metadata(md),
        Field::new("extent", extent.data_type().clone(), true),
    ]));
    let batch = RecordBatch::try_new(
        schema.clone(),
        vec![
            Arc::new(Int64Array::from(vec![0, 1, 2, 3])),
            Arc::new(BinaryArray::from_iter_values(points.iter())),
            Arc::new(extent),
        ],
    )
    .unwrap();
    let geo = r#"{"version":"1.1.0","primary_column":"geometry","columns":{"geometry":
        {"encoding":"WKB","geometry_types":[],"covering":{"bbox":{
        "xmin":["extent","xmin"],"ymin":["extent","ymin"],
        "xmax":["extent","xmax"],"ymax":["extent","ymax"]}}}}}"#;
    let tin = tempfile::NamedTempFile::new().unwrap();
    let mut writer =
        ArrowWriter::try_new(std::fs::File::create(tin.path()).unwrap(), schema, None).unwrap();
    writer.write(&batch).unwrap();
    writer.append_key_value_metadata(KeyValue::new("geo".to_string(), geo.to_string()));
    writer.close().unwrap();

    let tout = tempfile::NamedTempFile::new().unwrap();
    let o = opts().with_properties(
        PropertySelection::default()
            .with_include(Some(vec!["id".to_string(), "extent".to_string()])),
    );
    let msg = convert_to_overviews(tin.path(), tout.path(), &o)
        .unwrap_err()
        .to_string();
    assert!(
        msg.contains("\"extent\"") && msg.contains("regenerates"),
        "{msg}"
    );
}

/// A covering or a geometry column under a name the format takes is renamed,
/// then not stored: no file may record a rename of a column it lacks.
#[test]
fn a_renamed_covering_or_geometry_column_converts() {
    use arrow_array::{Array, ArrayRef, Float64Array, StructArray};
    use tylertoo_core::internal::overview::tiles::{convert_to_pmtiles, TilesInput, TilesOptions};

    for (geometry, covering) in [("geometry", "extent"), ("extent", "bbox")] {
        let at = |i: usize| (-60.0 + i as f64 * 20.0, -30.0 + i as f64 * 12.0);
        let wkb = (0..4).map(|i| {
            let (x, y) = at(i);
            let head = [&[1u8][..], &1u32.to_le_bytes()].concat();
            [&head[..], &x.to_le_bytes(), &y.to_le_bytes()].concat()
        });
        let bound = |name: &str, axis: fn((f64, f64)) -> f64| {
            let values = Float64Array::from_iter_values((0..4).map(|i| axis(at(i))));
            let field = Arc::new(Field::new(name, DataType::Float64, true));
            (field, Arc::new(values) as ArrayRef)
        };
        let boxes = StructArray::from(vec![
            bound("xmin", |p| p.0),
            bound("ymin", |p| p.1),
            bound("xmax", |p| p.0),
            bound("ymax", |p| p.1),
        ]);
        let schema = Arc::new(Schema::new(vec![
            Field::new("id", DataType::Int64, false),
            Field::new(geometry, DataType::Binary, true),
            Field::new(covering, boxes.data_type().clone(), true),
        ]));
        let columns: Vec<ArrayRef> = vec![
            Arc::new(Int64Array::from(vec![0, 1, 2, 3])),
            Arc::new(BinaryArray::from_iter_values(wkb)),
            Arc::new(boxes),
        ];
        let path = |side: &str| serde_json::json!([covering, side]);
        let geo = serde_json::json!({
            "version": "1.1.0", "primary_column": geometry,
            "columns": {geometry: {"encoding": "WKB", "geometry_types": ["Point"],
                "covering": {"bbox": {"xmin": path("xmin"), "ymin": path("ymin"),
                    "xmax": path("xmax"), "ymax": path("ymax")}}}}
        });
        let tin = tempfile::NamedTempFile::new().unwrap();
        let mut writer = ArrowWriter::try_new(tin.reopen().unwrap(), schema.clone(), None).unwrap();
        writer
            .write(&RecordBatch::try_new(schema, columns).unwrap())
            .unwrap();
        writer.append_key_value_metadata(KeyValue::new("geo".to_string(), geo.to_string()));
        writer.close().unwrap();

        let dir = tempfile::tempdir().unwrap();
        let overview = dir.path().join("o.parquet");
        convert_to_overviews(tin.path(), &overview, &opts()).unwrap();
        let report = validate_file(&overview).unwrap();
        assert!(report.is_valid(), "{geometry}, {covering}: {report:?}");
        let exported = dir.path().join("e.pmtiles");
        export_pmtiles(&overview, &exported, &ExportOptions::default()).unwrap();
        assert_eq!(archive_layer_fields(&exported), ["id"]);

        let tiles = dir.path().join("t.pmtiles");
        let input = TilesInput::Path(tin.path().to_path_buf());
        let mut options = TilesOptions::default();
        options.convert.levels = opts().levels;
        convert_to_pmtiles(&input, &tiles, &options).unwrap();
        assert_eq!(archive_layer_fields(&tiles), ["id"]);
    }
}

/// A `ConvertSource` is single-use once a selection has been applied: the
/// projection lives on the source, so a second conversion through it — with
/// any selection, the default included — must be refused rather than
/// silently narrowed to the first call's columns.
#[test]
fn property_selection_makes_the_source_single_use() {
    use tylertoo_core::internal::input_set::ConvertSource;
    use tylertoo_core::internal::overview::convert::convert_to_overviews_sources;
    use tylertoo_core::internal::overview::properties::PropertySelection;

    let tin = tempfile::NamedTempFile::new().unwrap();
    write_input(tin.path(), &spread_points(4), true, Some("extra"));
    let source = ConvertSource::resolve_path(tin.path()).unwrap();

    let tout = tempfile::NamedTempFile::new().unwrap();
    let o = opts()
        .with_properties(PropertySelection::default().with_include(Some(vec!["name".to_string()])));
    convert_to_overviews_sources(&source, tout.path(), &o).expect("first convert");

    // Default selection on the same source: an error, not a narrowed file.
    let tout2 = tempfile::NamedTempFile::new().unwrap();
    let err = convert_to_overviews_sources(&source, tout2.path(), &opts())
        .expect_err("a projected source must not be reused");
    assert!(
        err.to_string().contains("already applied"),
        "unexpected error: {err}"
    );

    // ... and so is a second explicit selection.
    let err = convert_to_overviews_sources(&source, tout2.path(), &o)
        .expect_err("a projected source must not be reused");
    assert!(
        err.to_string().contains("already applied"),
        "unexpected error: {err}"
    );
}

// ---------------------------------------------------------------------------
// Tiny-polygon accumulator (#384)
// ---------------------------------------------------------------------------

/// A 63×63 block of 40 m fields (1,600 m² each, ~6.3 km² in all) near
/// 10°E 45°N — a country of fields in miniature: at the coarse zooms every
/// one of them is sub-visible on its own.
fn field_block() -> Vec<Option<Geometry<f64>>> {
    let side = 40.0 / 111_320.0; // ~40 m in degrees
    let pitch = side * 1.5;
    let mut out = Vec::new();
    for r in 0..63 {
        for c in 0..63 {
            let x = 10.0 + c as f64 * pitch;
            let y = 45.0 + r as f64 * pitch;
            out.push(Some(Geometry::Polygon(Polygon::new(
                LineString::from(vec![
                    (x, y),
                    (x + side, y),
                    (x + side, y + side),
                    (x, y + side),
                    (x, y),
                ]),
                vec![],
            ))));
        }
    }
    out
}

/// With the square disposition, coarse levels carry placeholder squares
/// whose total area matches the fields they stand for; without it, those
/// levels are empty and omitted. Both pipelines agree exactly.
#[test]
fn tiny_polygon_accumulator_preserves_dropped_area_at_coarse_levels() {
    use geo::Area;

    let tin = tempfile::NamedTempFile::new().unwrap();
    let fields = field_block();
    write_input(tin.path(), &fields, true, None);
    let input_area: f64 = fields
        .iter()
        .flatten()
        .map(|g| mercator(g).unsigned_area())
        .sum();

    // Drop (the default before #745): nothing survives at z2..z5.
    let tout = tempfile::NamedTempFile::new().unwrap();
    let mut drop = opts();
    drop.simplify.collapse = CollapseMode::Drop;
    let report = convert_to_overviews(tin.path(), tout.path(), &drop).unwrap();
    assert!(
        report.skipped_empty_levels.len() >= 3,
        "coarse levels must be empty without the accumulator: {:?}",
        report.levels.iter().map(|l| l.zoom).collect::<Vec<_>>()
    );

    // Square: the accumulator stands in for the dropped fields.
    let tout = tempfile::NamedTempFile::new().unwrap();
    let o = opts().with_simplify(SimplifyOptions::default().with_collapse(CollapseMode::Square));
    let report = convert_to_overviews(tin.path(), tout.path(), &o).unwrap();
    // A level whose placeholder is bigger than the whole block cannot
    // hold one; every other level must.
    for sk in &report.skipped_empty_levels {
        assert!(
            sk.gsd * sk.gsd > input_area,
            "z{:?} skipped although {:.1} placeholders of area exist",
            sk.zoom,
            input_area / (sk.gsd * sk.gsd)
        );
    }
    // At every coarse level the placeholder area is within one
    // threshold per cell of the input area (each cell keeps < 1
    // threshold unemitted); here the block spans a handful of cells.
    for (li, l) in report.levels.iter().enumerate() {
        if li + 1 == report.levels.len() {
            continue; // canonical: the fields themselves
        }
        let rows = read_level_ids_geoms(tout.path(), li);
        let area: f64 = rows
            .iter()
            .map(|(_, g)| match g {
                Geometry::Polygon(p) => p.unsigned_area(),
                Geometry::MultiPolygon(mp) => mp.unsigned_area(),
                _ => 0.0,
            })
            .sum();
        let threshold = l.gsd * l.gsd; // factor 1.0
        let cells = 4.0; // patches are 32×gsd; the block is ~3.8 km wide, 5.4 tall
        assert!(
            area <= input_area * (1.0 + 1e-9) && area >= input_area - cells * threshold,
            "z{}: placeholder area {area:e} vs input {input_area:e} \
             (threshold {threshold:e}, {} rows)",
            l.zoom.unwrap(),
            rows.len()
        );
        assert!(
            rows.len() >= ((input_area / threshold) as usize).saturating_sub(cells as usize),
            "z{}: {} squares for {:.1} thresholds of area",
            l.zoom.unwrap(),
            rows.len(),
            input_area / threshold
        );
    }
}

/// Small scattered fields (60-200 m, EPSG:4326) over a 1°×1° block near
/// (10.5°E, 5.5°N) — the #407 review's probe shape, scaled down. A fixed LCG
/// keeps it deterministic without a dependency.
fn scattered_fields(n: usize) -> Vec<Option<Geometry<f64>>> {
    let mut state: u64 = 0x2545_f491_4f6c_dd1d;
    let mut next = move || {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (state >> 11) as f64 / (1u64 << 53) as f64
    };
    (0..n)
        .map(|_| {
            let (x, y) = (10.0 + next(), 5.0 + next());
            let s = (60.0 + next() * 140.0) / 111_320.0;
            Some(Geometry::Polygon(Polygon::new(
                LineString::from(vec![(x, y), (x + s, y), (x + s, y + s), (x, y + s), (x, y)]),
                vec![],
            )))
        })
        .collect()
}

/// #407, #745 end to end: convert → export → decode with
/// `--collapse-square` at a small and a zero `--simplify-factor`. The
/// placeholder is one GSD wide (four tile units) whatever the factor, so
/// every coarse level must hold placeholder squares of that width and every
/// one must reach the tiles. (Before #745 the square shrank with the factor
/// and factor 0 had none, which emptied dense areas at middle zooms.)
#[test]
fn small_factor_placeholders_reach_the_tiles() {
    use std::collections::HashSet;
    use tylertoo_core::internal::decode::{decode_pmtiles, DecodeOptions};

    let tin = tempfile::NamedTempFile::new().unwrap();
    write_input(tin.path(), &scattered_fields(6_000), true, None);
    for factor in [0.1, 0.0] {
        let o = ConvertOptions::default()
            .with_levels(LevelPlan::ZoomRange {
                min_zoom: 3,
                max_zoom: 8,
            })
            .with_simplify(
                SimplifyOptions::default()
                    .with_factor(Some(factor))
                    .with_collapse(CollapseMode::Square),
            );
        let tov = tempfile::NamedTempFile::new().unwrap();
        let report = convert_to_overviews(tin.path(), tov.path(), &o).unwrap();
        let zooms: Vec<u8> = report.levels.iter().map(|l| l.zoom.unwrap()).collect();
        assert_eq!(zooms, (3..=8).collect::<Vec<_>>(), "every level is present");

        let tpm = tempfile::NamedTempFile::new().unwrap();
        export_pmtiles(tov.path(), tpm.path(), &ExportOptions::default()).unwrap();
        let dec = tempfile::NamedTempFile::new().unwrap();
        decode_pmtiles(tpm.path(), dec.path(), &DecodeOptions::default()).unwrap();
        let decoded = read_decoded_rows(dec.path());

        for (li, &z) in zooms.iter().enumerate().take(zooms.len() - 1) {
            // One GSD at z: four tile units at the default extent 4096.
            let gsd = 4.0 * 40_075_016.69 / f64::from(1u32 << z) / 4096.0;
            let squares: Vec<i64> = read_level_ids_geoms(tov.path(), li)
                .into_iter()
                .filter(|(_, g)| {
                    let Geometry::Polygon(p) = g else {
                        return false;
                    };
                    let r = geo::BoundingRect::bounding_rect(p).unwrap();
                    p.exterior().0.len() == 5
                        && (r.width() - gsd).abs() < gsd * 1e-6
                        && (r.height() - gsd).abs() < gsd * 1e-6
                })
                .map(|(id, _)| id)
                .collect();
            assert!(
                !squares.is_empty(),
                "factor {factor} z{z}: no one-GSD placeholder squares in the overview"
            );
            let drawn: HashSet<i64> = decoded
                .iter()
                .filter(|(dz, _, g)| *dz == z && matches!(g, Geometry::Polygon(_)))
                .filter_map(|(_, id, _)| *id)
                .collect();
            let missing = squares.iter().filter(|id| !drawn.contains(id)).count();
            assert_eq!(
                missing,
                0,
                "factor {factor} z{z}: {missing} of {} placeholder squares did not reach the tiles",
                squares.len()
            );
        }
    }
}

/// A global `--collapse-square` must not leak polygon carrier squares into
/// a `point` representation band: at a point-band level the contract is
/// points only, so the accumulator stays off there.
#[test]
fn tiny_polygon_accumulator_stays_out_of_point_bands() {
    use tylertoo_core::internal::overview::convert::RepresentationBand;
    use tylertoo_core::internal::overview::simplify::Representation;

    let tin = tempfile::NamedTempFile::new().unwrap();
    write_input(tin.path(), &field_block(), true, None);

    let tout = tempfile::NamedTempFile::new().unwrap();
    let o = opts()
        .with_simplify(SimplifyOptions::default().with_collapse(CollapseMode::Square))
        .with_representation(vec![RepresentationBand::new(2, 5, Representation::Point)]);
    let report = convert_to_overviews(tin.path(), tout.path(), &o).unwrap();
    for (li, l) in report.levels.iter().enumerate() {
        let zoom = l.zoom.unwrap();
        if zoom > 5 {
            continue; // canonical: the fields themselves
        }
        let rows = read_level_ids_geoms(tout.path(), li);
        let polygons = rows
            .iter()
            .filter(|(_, g)| matches!(g, Geometry::Polygon(_) | Geometry::MultiPolygon(_)))
            .count();
        assert_eq!(
            polygons,
            0,
            "z{zoom}: {polygons} polygon(s) in a point band ({} rows)",
            rows.len()
        );
        assert!(
            rows.iter().any(|(_, g)| matches!(g, Geometry::Point(_))),
            "z{zoom}: point band carries no points"
        );
    }
}

// ---------------------------------------------------------------------------
// #875: `--drop-polygons` in the default square (fill) mode
// ---------------------------------------------------------------------------

/// `big` ~600 m squares on a 900 m grid near 10°E 45°N, each visible at
/// z8..z12, followed by a 63×63 block of 10 m fields that stay sub-visible
/// at every coarse level. Ids `0..big` are the big squares.
fn visible_squares_and_tiny_fields(big: usize) -> Vec<Option<Geometry<f64>>> {
    let deg = |m: f64| m / 111_320.0;
    let square = |x: f64, y: f64, s: f64| {
        Some(Geometry::Polygon(Polygon::new(
            LineString::from(vec![(x, y), (x + s, y), (x + s, y + s), (x, y + s), (x, y)]),
            vec![],
        )))
    };
    let mut out: Vec<_> = (0..big)
        .map(|i| {
            let (r, c) = ((i / 50) as f64, (i % 50) as f64);
            square(10.0 + c * deg(900.0), 45.0 + r * deg(900.0), deg(600.0))
        })
        .collect();
    for r in 0..63 {
        for c in 0..63 {
            let (x, y) = (10.6 + c as f64 * deg(15.0), 45.0 + r as f64 * deg(15.0));
            out.push(square(x, y, deg(10.0)));
        }
    }
    out
}

/// The level's density budget for `n` budgeted features, `steps` levels
/// above the canonical one (`apply_density_budget`'s `effective_budget`).
fn level_budget(n: usize, drop_rate: f64, steps: i32) -> usize {
    ((n as f64 / drop_rate.powi(steps)).round() as usize).max(MIN_DENSITY_LEVEL_FEATURES)
}

/// Convert [`visible_squares_and_tiny_fields`] at z8..z12 with
/// `--drop-polygons`; per coarse level, (zoom, rows of visible squares,
/// rows of tiny fields, budget).
fn drop_polygons_rows(big: usize) -> Vec<(Option<u8>, usize, usize, usize)> {
    let geoms = visible_squares_and_tiny_fields(big);
    let tin = tempfile::NamedTempFile::new().unwrap();
    write_input(tin.path(), &geoms, true, None);
    let mut o = ConvertOptions::default().with_levels(LevelPlan::ZoomRange {
        min_zoom: 8,
        max_zoom: 12,
    });
    o.density.kinds.polygons = true;
    let tout = tempfile::NamedTempFile::new().unwrap();
    let report = convert_to_overviews(tin.path(), tout.path(), &o).unwrap();
    let finest = report.levels.len() - 1;
    (0..finest)
        .map(|li| {
            let rows = read_level_ids_geoms(tout.path(), li);
            let big_rows = rows.iter().filter(|(id, _)| (*id as usize) < big).count();
            let budget = level_budget(geoms.len(), o.density.drop_rate, (finest - li) as i32);
            (
                report.levels[li].zoom,
                big_rows,
                rows.len() - big_rows,
                budget,
            )
        })
        .collect()
}

/// #875: with `--drop-polygons`, a polygon the budget drops from a level
/// must not come back there as a placeholder square. tippecanoe drops such
/// a feature before `reduce_tiny_poly` (tile.cpp, `dropped_by_rate`), so
/// only polygons too small to see accumulate. On main every rate-dropped
/// visible square is re-added as a carrier, so each coarse level holds all
/// of them whatever the budget.
#[test]
fn drop_polygons_does_not_square_rate_dropped_polygons() {
    for (zoom, big_rows, _, budget) in drop_polygons_rows(2_000) {
        assert!(
            big_rows <= budget,
            "z{zoom:?}: {big_rows} rows of visible squares against a budget of {budget}"
        );
    }
}

/// #875 guard: `--drop-polygons` still squares the polygons too small for a
/// level (tippecanoe's tiny-polygon reduction runs whatever the drop rate),
/// so a fix must not switch the accumulator off.
#[test]
fn drop_polygons_still_squares_sub_visible_polygons() {
    for (zoom, _, tiny_rows, _) in drop_polygons_rows(2_000) {
        assert!(
            tiny_rows > 0,
            "z{zoom:?}: no placeholder squares for the sub-visible fields"
        );
    }
}

// ============================================================================
// Class 13: input that cannot be tiled (#429)
//
// Two ways a file converts with exit 0 into an empty tile archive:
//   * coordinates outside the declared CRS's range (Web Mercator METERS under
//     CRS84 metadata — the ticket's fixture), and
//   * valid lon/lat outside the Web Mercator TILING domain (an Arctic or
//     Antarctic extract at |lat| > 85.05°, which the tiler clamps and then
//     clips away).
// Pass 1 counts both, warns once per kind, and fails when the two together
// account for ≥99% of the input.
// ============================================================================

/// Polygons whose coordinates are Web Mercator meters (roughly Berlin) — the
/// ticket's fixture, written under the default CRS84 `geo` metadata.
fn webmerc_meter_polygons(n: usize) -> Vec<Option<Geometry<f64>>> {
    (0..n)
        .map(|i| {
            let x = 1_489_000.0 + i as f64 * 20_000.0;
            let y = 6_883_000.0 + i as f64 * 20_000.0;
            Some(Geometry::Polygon(Polygon::new(
                LineString::from(vec![
                    (x, y),
                    (x + 10_000.0, y),
                    (x + 10_000.0, y + 10_000.0),
                    (x, y + 10_000.0),
                    (x, y),
                ]),
                vec![],
            )))
        })
        .collect()
}

/// Polygons in perfectly valid lon/lat that sit entirely north of the Web
/// Mercator limit (lat 86–88): an Arctic extract that tiles to nothing.
fn polar_polygons(n: usize) -> Vec<Option<Geometry<f64>>> {
    (0..n)
        .map(|i| {
            let x = -60.0 + i as f64 * 15.0;
            Some(Geometry::Polygon(Polygon::new(
                LineString::from(vec![
                    (x, 86.0),
                    (x + 5.0, 86.0),
                    (x + 5.0, 88.0),
                    (x, 88.0),
                    (x, 86.0),
                ]),
                vec![],
            )))
        })
        .collect()
}

#[test]
fn all_features_out_of_crs_range_errors_rather_than_producing_nothing() {
    let tin = tempfile::NamedTempFile::new().unwrap();
    let tout = tempfile::NamedTempFile::new().unwrap();
    write_input(tin.path(), &webmerc_meter_polygons(3), true, None);
    let err = convert_to_overviews(tin.path(), tout.path(), &opts()).unwrap_err();
    let ConvertError::AllFeaturesOutOfRange {
        out_of_range,
        unprojectable,
        total,
        ..
    } = &err
    else {
        panic!("expected AllFeaturesOutOfRange, got: {err}");
    };
    assert_eq!((*out_of_range, *unprojectable, *total), (3, 0, 3));
    let msg = err.to_string();
    assert!(
        msg.contains("3 of 3 feature(s) (100.0%) cannot be tiled")
            && msg.contains("gpio convert reproject"),
        "message must name the loss and the gpio fix: {msg}"
    );
}

/// The #429 symptom with legal CRS84 coordinates: everything sits north of
/// the Mercator limit, so the tiler clamps and clips it all away. A bare
/// "0 tiles, exit 0" here was the review's S1-3 finding.
#[test]
fn all_features_beyond_the_mercator_limit_error_rather_than_producing_nothing() {
    let tin = tempfile::NamedTempFile::new().unwrap();
    let tout = tempfile::NamedTempFile::new().unwrap();
    write_input(tin.path(), &polar_polygons(3), true, None);
    let err = convert_to_overviews(tin.path(), tout.path(), &opts()).unwrap_err();
    let ConvertError::AllFeaturesOutOfRange {
        out_of_range,
        unprojectable,
        total,
        ..
    } = &err
    else {
        panic!("expected AllFeaturesOutOfRange, got: {err}");
    };
    assert_eq!(
        (*out_of_range, *unprojectable, *total),
        (0, 3, 3),
        "lat 86–88 is valid lon/lat, just untileable"
    );
    let msg = err.to_string();
    assert!(
        msg.contains("outside the Web Mercator tiling domain (|lat| > 85.05°)"),
        "the message must name the real cause: {msg}"
    );
    assert!(
        !msg.contains("gpio convert reproject"),
        "reprojecting to 4326 fixes nothing here: {msg}"
    );
}

#[test]
fn partial_out_of_range_features_are_counted_and_conversion_succeeds() {
    // 1 of 3 features carries meter-scale coordinates: the conversion still
    // succeeds (the two lon/lat features tile fine) but the report counts the
    // stray one so the CLI can say so.
    let tin = tempfile::NamedTempFile::new().unwrap();
    let tout = tempfile::NamedTempFile::new().unwrap();
    let mut geoms = spread_points(2);
    geoms.extend(webmerc_meter_polygons(1));
    write_input(tin.path(), &geoms, true, None);

    let report = convert_to_overviews(tin.path(), tout.path(), &opts())
        .unwrap_or_else(|e| panic!("conversion failed: {e}"));
    assert_eq!(
        (report.out_of_range_features, report.unprojectable_features),
        (1, 0),
        "exactly the meter-scale feature is out of range"
    );
    assert_eq!(report.input_features, 3);
}

/// The partial polar case: a mostly-temperate file with one Arctic feature
/// converts fine, and the untileable one is counted rather than swallowed.
#[test]
fn partial_beyond_mercator_features_are_counted_and_conversion_succeeds() {
    let tin = tempfile::NamedTempFile::new().unwrap();
    let tout = tempfile::NamedTempFile::new().unwrap();
    let mut geoms = spread_points(2);
    geoms.extend(polar_polygons(1));
    write_input(tin.path(), &geoms, true, None);

    let report = convert_to_overviews(tin.path(), tout.path(), &opts())
        .unwrap_or_else(|e| panic!("conversion failed: {e}"));
    assert_eq!(
        (report.out_of_range_features, report.unprojectable_features),
        (0, 1),
        "the Arctic polygon is untileable, not out of range"
    );
    assert_eq!(report.input_features, 3);
}

#[test]
fn in_range_input_reports_zero_untileable_features() {
    let tin = tempfile::NamedTempFile::new().unwrap();
    let tout = tempfile::NamedTempFile::new().unwrap();
    write_input(tin.path(), &spread_points(4), true, None);
    let report = convert_to_overviews(tin.path(), tout.path(), &opts()).unwrap();
    assert_eq!(
        (report.out_of_range_features, report.unprojectable_features),
        (0, 0)
    );
}
