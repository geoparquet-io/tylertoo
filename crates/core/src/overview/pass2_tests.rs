//! The feature-once pass 2 against the per-level one it replaces (#840):
//! every level of the new file holds the rows, values, geometries and order
//! of the old file's level.

use std::path::Path;
use std::sync::Arc;

use arrow_array::cast::AsArray;
use arrow_array::types::UInt64Type;
use arrow_array::{Array, ArrayRef, BinaryArray, Float64Array, RecordBatch, StringArray};
use arrow_schema::{DataType, Field, Schema, SchemaRef};
use geo::{
    Geometry, GeometryCollection, LineString, MapCoords, MultiPolygon, Point, Polygon, Validation,
};
use geoarrow::array::from_arrow_array;
use proptest::prelude::*;

use super::cluster::{AccumulateOp, AccumulateSpec};
use super::convert::{
    convert_to_overviews_strategy, ConvertError, ConvertOptions, LevelPlan, RepresentationBand,
};
use super::levels::reader::LevelsReader;
use super::levels::writer::Layout;
use super::memory::MemoryBudget;
use super::read::{ReadFlow, ReadTuning};
use super::reader::OverviewReader;
use super::simplify::{CollapseMode, Representation};
use super::stream::Pass2Strategy;
use crate::world::from_metres;
use crate::MemoryProfile;

const EXTENT: u32 = 4096;

fn once(layout: Layout) -> Pass2Strategy {
    Pass2Strategy::RowsOnce {
        layout,
        extent: EXTENT,
    }
}

fn joined(schema: &SchemaRef, batches: &[RecordBatch]) -> RecordBatch {
    tylertoo_io::concat_delivered(schema, batches).unwrap()
}

/// `path`'s bytes of its own geometry column, by input row.
fn primary(path: &Path) -> Vec<(u64, Vec<u8>)> {
    let file = tylertoo_io::open_parquet(std::fs::File::open(path).unwrap()).unwrap();
    let mut out = Vec::new();
    for b in file.build().unwrap() {
        let b = b.unwrap();
        let g = b.column_by_name("geometry").unwrap();
        let rows = b
            .column_by_name("input_row")
            .map(|r| r.as_primitive::<UInt64Type>().clone());
        for i in 0..b.num_rows() {
            let row = rows.as_ref().map_or(out.len() as u64, |rows| rows.value(i));
            out.push((row, g.as_binary::<i32>().value(i).to_vec()));
        }
    }
    out.sort();
    out
}

/// The kinds of row the cases below must each have shown.
#[derive(Default, Debug)]
struct Seen {
    levels: usize,
    skipped: usize,
    rows: usize,
}

fn check(input: &Path, options: &ConvertOptions, seen: &mut Seen) {
    let dir = tempfile::tempdir().unwrap();
    let (old_path, new_path) = (dir.path().join("old"), dir.path().join("new"));
    let old = convert_to_overviews_strategy(input, &old_path, options, Pass2Strategy::Pipelined);
    for layout in [Layout::Working, Layout::Product] {
        let new = convert_to_overviews_strategy(input, &new_path, options, once(layout));
        let (old, new) = match (&old, new) {
            (Ok(old), Ok(new)) => (old, new),
            (Err(ConvertError::NoData), Err(ConvertError::NoData)) => continue,
            (Err(old), Err(new)) => {
                assert_eq!(old.to_string(), new.to_string());
                continue;
            }
            (old, new) => panic!("old {:?}, new {:?}", old.as_ref().err(), new.as_ref().err()),
        };
        let facts = |r: &super::convert::ConvertReport| {
            let levels: Vec<_> = r
                .levels
                .iter()
                .map(|l| (l.level, l.zoom, l.gsd, l.feature_count, l.vertex_count))
                .collect();
            let skipped: Vec<_> = r
                .skipped_empty_levels
                .iter()
                .map(|s| s.planned_level)
                .collect();
            (levels, skipped, r.input_features, r.total_rows)
        };
        // A shard's old file also holds levels it does not own.
        let pivot = options.shard.map(|s| s.pivot_zoom());
        if pivot.is_none() {
            assert_eq!(facts(old), facts(&new));
        }
        assert!(new.levels.iter().all(|l| l.compressed_bytes > 0));

        if layout == Layout::Product {
            // Among its rules: every row's extent is the cells it draws in.
            let report = super::check::validate_file(&new_path).unwrap();
            let failures: Vec<_> = report.read_failures().collect();
            assert!(failures.is_empty(), "{failures:?}");
        }

        let old_reader = OverviewReader::open(&old_path).unwrap();
        let reader = LevelsReader::open(&new_path).unwrap();
        let grid = reader.meta().grid();
        let mut old_level = old_reader
            .meta()
            .levels
            .partition_point(|l| l.zoom.zip(pivot).is_some_and(|(z, pivot)| z < pivot));
        for (level, facts) in reader.meta().levels.iter().enumerate() {
            let last = reader.schema().fields().len() - 1;
            let properties: Vec<usize> = (0..last - 1).collect();
            let mut batches = Vec::new();
            let tuning = ReadTuning {
                budget: MemoryBudget::with_available(None),
                batch_size: 64,
                workers: 1,
                avg_geom_bytes: None,
                footer: None,
                profile: MemoryProfile::Speed,
            };
            let groups = reader.row_groups(level, None);
            reader
                .read_level(level, &groups, &properties, (tuning, None), |b, _| {
                    batches.push(b);
                    Ok(ReadFlow::Continue)
                })
                .unwrap();
            let rows: usize = batches.iter().map(RecordBatch::num_rows).sum();
            seen.rows += rows;
            // The old file leaves an empty level out.
            if rows == 0 {
                seen.skipped += 1;
                continue;
            }
            assert_eq!(old_reader.meta().levels[old_level].gsd, facts.gsd);
            seen.levels += 1;
            let new = joined(&batches[0].schema(), &batches);
            let old: Vec<RecordBatch> = old_reader
                .read_level(old_level, None)
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap();
            let old = joined(&old[0].schema(), &old);
            old_level += 1;
            assert_eq!(old.num_rows(), new.num_rows());
            for (i, field) in reader.schema().fields()[..last].iter().enumerate() {
                let was = old.column_by_name(field.name()).unwrap();
                assert_eq!(
                    was,
                    new.column(i),
                    "{layout:?} level {level} {}",
                    field.name()
                );
            }
            let column = old.schema().index_of("geometry").unwrap();
            let array =
                from_arrow_array(old.column(column).as_ref(), old.schema().field(column)).unwrap();
            let mut geoms = Vec::new();
            crate::batch_processor::extract_geometries_from_array(
                array.as_ref(),
                &mut geoms,
                &crate::diagnostics::Diagnostics::default(),
            )
            .unwrap();
            let packed: &BinaryArray = new.column(last).as_binary();
            assert_eq!(geoms.len(), packed.len());
            for (g, packed) in geoms.iter().zip(packed.iter()) {
                let mut want = Vec::new();
                grid.pack(&mut want, &g.map_coords(|c| from_metres(c.x, c.y)));
                assert_eq!(
                    grid.unpack(packed.unwrap()).unwrap(),
                    grid.unpack(&want).unwrap(),
                    "{layout:?} level {level}"
                );
            }
        }
        assert_eq!(old_level, old_reader.num_levels());
        if layout == Layout::Product && options.zoom_ceiling.is_none() && pivot.is_none() {
            // Every row pass 1 took is there once, with its source geometry.
            let stored = primary(&new_path);
            assert_eq!(stored.len(), new.input_features);
            let source = primary(input);
            for (row, wkb) in &stored {
                assert_eq!(
                    (*row, wkb),
                    (source[*row as usize].0, &source[*row as usize].1)
                );
            }
        }
    }
}

pub(super) fn zooms(min_zoom: u8, max_zoom: u8) -> ConvertOptions {
    ConvertOptions {
        levels: LevelPlan::ZoomRange { min_zoom, max_zoom },
        ..Default::default()
    }
}

pub(super) fn square(x: f64, y: f64, half: f64) -> Polygon<f64> {
    Polygon::new(
        LineString::from(vec![
            (x - half, y - half),
            (x + half, y - half),
            (x + half, y + half),
            (x - half, y + half),
            (x - half, y - half),
        ]),
        vec![],
    )
}

/// `f64` and text columns, with nulls.
pub(super) fn write(path: &Path, geoms: &[Option<Geometry<f64>>]) {
    let of = |f: &dyn Fn(usize) -> Option<f64>| -> ArrayRef {
        Arc::new((0..geoms.len()).map(f).collect::<Float64Array>())
    };
    let kinds: StringArray = (0..geoms.len())
        .map(|i| [Some("a"), Some("b"), None, Some("a:b")][i % 4])
        .collect();
    super::testutil::write_input_columns(
        path,
        geoms,
        true,
        vec![
            (
                Field::new("height", DataType::Float64, true),
                of(&|i| (i % 5 != 0).then_some(i as f64 * 0.5)),
            ),
            (Field::new("kind", DataType::Utf8, true), Arc::new(kinds)),
        ],
    );
}

pub(super) fn clustered(options: ConvertOptions) -> ConvertOptions {
    ConvertOptions {
        cluster: true,
        accumulate: vec![AccumulateSpec::new("height", AccumulateOp::Sum)],
        cluster_categories: Some("kind".into()),
        ..options
    }
}

/// A thin river whose z4 shape differs when z5 is not drawn first.
fn river() -> Polygon<f64> {
    let ring = vec![
        (100.000, 10.027),
        (100.040, 10.035),
        (100.080, 10.069),
        (100.120, 10.092),
        (100.160, 10.098),
        (100.164, 10.120),
        (100.122, 10.114),
        (100.090, 10.091),
        (100.048, 10.057),
        (100.008, 10.049),
    ];
    let river = Polygon::new(LineString::from(ring), vec![]);
    assert!(river.is_valid(), "the source itself needs no repair");
    river
}

/// Clumped points, chains of short lines, dust and large polygons, a river, a
/// collection past the pole, an empty line and a null.
pub(super) fn fixture() -> Vec<Option<Geometry<f64>>> {
    let mut geoms = Vec::new();
    for i in 0..120 {
        let t = f64::from(i);
        geoms.push(Geometry::Point(Point::new(
            -60.0 + t,
            f64::from(i % 5) * 0.01,
        )));
        geoms.push(Geometry::LineString(LineString::from(vec![
            (-60.0 + t, 10.0),
            (-59.0 + t, 10.0),
        ])));
        geoms.push(square(20.0 + t * 0.011, 30.0, 0.005).into());
        geoms.push(square(-60.0 + t, 45.0, 0.02 * (1.0 + t)).into());
    }
    geoms.push(river().into());
    geoms[7] = Geometry::LineString(LineString::new(vec![]));
    geoms.push(Geometry::GeometryCollection(GeometryCollection(vec![
        square(170.0, 88.0, 3.0).into(),
        Geometry::Point(Point::new(179.9, -90.0)),
        Geometry::MultiPolygon(MultiPolygon(vec![square(-179.0, -70.0, 1.0)])),
    ])));
    let mut geoms: Vec<_> = geoms.into_iter().map(Some).collect();
    geoms.insert(30, None);
    geoms
}

#[test]
fn every_level_equals_the_per_level_engines() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("in.parquet");
    write(&input, &fixture());
    let base = ConvertOptions {
        read_batch_size: 100,
        max_row_group_size: 64,
        ..zooms(0, 6)
    };
    let mut no_cascade = base.clone();
    no_cascade.simplify.cascade = false;
    // As `--max-zoom auto` plans when vertex spacing deepens its choice.
    let deepened = ConvertOptions {
        thinning_base_zoom: Some(4),
        ..base.clone()
    };
    let mut deepened_no_cascade = deepened.clone();
    deepened_no_cascade.simplify.cascade = false;
    let mut drop = base.clone();
    drop.simplify.collapse = CollapseMode::Drop;
    let cases = [
        ("default", base.clone()),
        ("no cascade", no_cascade),
        ("clusters past a thinning base", clustered(deepened.clone())),
        ("thinning base", deepened),
        ("thinning base, no cascade", deepened_no_cascade),
        ("drop", drop),
        ("clusters", clustered(base.clone())),
        (
            "no coalescing",
            ConvertOptions {
                coalesce_lines: false,
                ..base.clone()
            },
        ),
        (
            "ceiling",
            ConvertOptions {
                zoom_ceiling: Some(4),
                ..base.clone()
            },
        ),
        (
            "bands",
            ConvertOptions {
                representation: vec![
                    RepresentationBand::new(0, 2, Representation::Point),
                    RepresentationBand::new(4, 4, Representation::Square),
                ],
                ..base.clone()
            },
        ),
        (
            "filter and box",
            ConvertOptions {
                filter: Some("id < 200".into()),
                bbox: Some([-40.0, -5.0, 20.0, 50.0]),
                ..base.clone()
            },
        ),
        (
            "gsds",
            ConvertOptions {
                levels: LevelPlan::Gsds(vec![5000.0, 700.0, 90.0]),
                ..base
            },
        ),
    ];
    for (name, options) in cases {
        let mut seen = Seen::default();
        println!("{name}");
        check(&input, &options, &mut seen);
        assert!(seen.levels > 4 && seen.rows > 200, "{name}: {seen:?}");
    }
}

/// A source column whose name the format takes is kept under another one, and
/// one that only looks like it keeps its own.
#[test]
fn a_source_column_with_a_name_the_format_takes_is_kept() {
    let dir = tempfile::tempdir().unwrap();
    let (input, out) = (dir.path().join("in.parquet"), dir.path().join("out"));
    let geoms = fixture();
    let column = |name: &str| {
        (
            Field::new(name, DataType::Float64, true),
            Arc::new(Float64Array::from_iter_values(
                (0..geoms.len()).map(|i| i as f64),
            )) as ArrayRef,
        )
    };
    let kinds: StringArray = (0..geoms.len()).map(|i| Some(["a", "b"][i % 2])).collect();
    let mut columns: Vec<_> = [
        "extent",
        "Levels",
        "levels_point_count",
        "levels_EXTENT_",
        "levels_kind:b",
        "levels_above",
    ]
    .map(column)
    .into();
    columns.push((Field::new("kind", DataType::Utf8, true), Arc::new(kinds)));
    super::testutil::write_input_columns(&input, &geoms, true, columns);
    let options = ConvertOptions {
        cluster: true,
        sort_key: Some("extent".into()),
        accumulate: vec![AccumulateSpec::new("extent", AccumulateOp::Sum)],
        cluster_categories: Some("kind".into()),
        ..zooms(0, 6)
    };
    let mut seen = Seen::default();
    check(&input, &options, &mut seen);
    assert!(seen.levels > 4 && seen.rows > 200, "{seen:?}");

    convert_to_overviews_strategy(&input, &out, &options, once(Layout::Product)).unwrap();
    let reader = LevelsReader::open(&out).unwrap();
    let renamed = reader.meta().generalization.clone().unwrap();
    let renamed: Vec<_> = renamed.renamed_columns.unwrap().into_iter().collect();
    let pair = |new: &str, old: &str| (new.to_string(), old.to_string());
    assert_eq!(
        renamed,
        [
            pair("Levels_", "Levels"),
            pair("_levels_EXTENT_", "levels_EXTENT_"),
            pair("_levels_kind:b", "levels_kind:b"),
            pair("_levels_point_count", "levels_point_count"),
            pair("extent_", "extent"),
        ]
    );
    assert!(reader.schema().field_with_name("levels_above").is_ok());
}

/// Under a zoom ceiling the file is sized by the rows it holds: a size that
/// suits them is kept, though the whole input would not fit Parquet's row
/// groups at it (#507).
#[test]
fn a_zoom_ceiling_sizes_row_groups_by_the_rows_that_draw() {
    let dir = tempfile::tempdir().unwrap();
    let (input, out) = (dir.path().join("in.parquet"), dir.path().join("out"));
    // One point a z0 cell, and more in a few of them than groups may be.
    let geoms: Vec<_> = (0..17_000)
        .map(|i| {
            let (cell, rest) = (f64::from(i % 20), f64::from(i / 20));
            Some(Point::new(-90.0 + cell * 9.0 + rest * 1e-5, 0.0).into())
        })
        .collect();
    write(&input, &geoms);
    for (ceiling, fits) in [(None, false), (Some(0), true)] {
        let options = ConvertOptions {
            max_row_group_size: 1,
            zoom_ceiling: ceiling,
            ..zooms(0, 6)
        };
        convert_to_overviews_strategy(&input, &out, &options, once(Layout::Working)).unwrap();
        let file = tylertoo_io::open_parquet(std::fs::File::open(&out).unwrap()).unwrap();
        let groups = file.metadata().row_groups();
        let largest = groups.iter().map(|g| g.num_rows()).max().unwrap();
        assert_eq!(largest == 1, fits, "{ceiling:?}: {largest} rows a group");
    }
}

/// A memory profile may not change a file's bytes: not where the rows of all
/// levels together end a row group either.
#[test]
fn every_memory_profile_writes_the_same_file() {
    let dir = tempfile::tempdir().unwrap();
    let (input, out) = (dir.path().join("in.parquet"), dir.path().join("out"));
    let geoms = fixture();
    let text = "x".repeat(100_000);
    let heavy: StringArray = geoms.iter().map(|_| Some(&text)).collect();
    let heavy: ArrayRef = Arc::new(heavy);
    let column = (Field::new("heavy", DataType::Utf8, false), heavy);
    super::testutil::write_input_columns(&input, &geoms, true, vec![column]);
    for layout in [Layout::Working, Layout::Product] {
        let [auto, bounded, speed] = [
            MemoryProfile::Auto,
            MemoryProfile::Bounded,
            MemoryProfile::Speed,
        ]
        .map(|profile| {
            let options = ConvertOptions {
                profile,
                ..zooms(0, 6)
            };
            convert_to_overviews_strategy(&input, &out, &options, once(layout)).unwrap();
            std::fs::read(&out).unwrap()
        });
        assert!(auto == bounded && auto == speed, "{layout:?}");
        let file = tylertoo_io::open_parquet(std::fs::File::open(&out).unwrap()).unwrap();
        let levels = LevelsReader::open(&out).unwrap().meta().levels.len();
        let bands = if layout == Layout::Product { levels } else { 1 };
        let groups = file.metadata().num_row_groups();
        assert!(groups > bands, "{layout:?}: {groups} groups");
    }
}

/// How a file says which column is its geometry.
#[derive(Debug, Clone, Copy)]
enum Known<'a> {
    /// By the `geo` key, in a CRS.
    Key(Option<&'a str>),
    /// By its name.
    Name,
}

/// `from` again, without the Arrow annotation of its geometry.
fn unannotated(from: &Path, to: &Path, known: Known<'_>) {
    let file = tylertoo_io::open_parquet(std::fs::File::open(from).unwrap()).unwrap();
    let keys = file.metadata().file_metadata().key_value_metadata();
    let mut geo = keys
        .unwrap()
        .iter()
        .find(|k| k.key == "geo")
        .unwrap()
        .clone();
    if let Known::Key(Some(crs)) = known {
        let mut json: serde_json::Value =
            serde_json::from_str(geo.value.as_ref().unwrap()).unwrap();
        json["columns"]["geometry"]["crs"] = crs.into();
        geo.value = Some(json.to_string());
    }
    let mut writer = tylertoo_io::test_support::ArrowWriter::try_new_with_options(
        std::fs::File::create(to).unwrap(),
        file.schema().clone(),
        tylertoo_io::test_support::ArrowWriterOptions::new().with_skip_arrow_metadata(true),
    )
    .unwrap();
    for b in file.build().unwrap() {
        writer.write(&b.unwrap()).unwrap();
    }
    if matches!(known, Known::Key(_)) {
        writer.append_key_value_metadata(geo);
    }
    writer.close().unwrap();
}

/// As most GeoParquet is written: no Arrow annotation on the geometry.
#[test]
fn geometry_without_an_annotation_is_kept() {
    let dir = tempfile::tempdir().unwrap();
    let (written, input) = (dir.path().join("written"), dir.path().join("in.parquet"));
    write(&written, &fixture());
    for known in [Known::Key(None), Known::Name] {
        unannotated(&written, &input, known);
        let mut seen = Seen::default();
        check(&input, &zooms(0, 6), &mut seen);
        assert!(seen.levels > 4 && seen.rows > 200, "{known:?}: {seen:?}");
    }
}

/// A native point column is a struct, which only its type tells from WKB.
#[test]
fn a_native_point_column_is_marked_as_one() {
    use geoarrow::datatypes::{CoordType, Dimension, GeoArrowType, PointType};
    let typ =
        PointType::new(Dimension::XY, Default::default()).with_coord_type(CoordType::Separated);
    let field = typ
        .to_field("geometry", true)
        .with_metadata(Default::default());
    let marked = super::convert::source_geometry_schema(
        &Schema::new(vec![field]),
        0,
        super::level::Crs::Epsg3857,
    )
    .unwrap();
    let marked = GeoArrowType::from_extension_field(marked.field(0)).unwrap();
    assert!(matches!(marked, Some(GeoArrowType::Point(_))), "{marked:?}");
}

/// The product declares the CRS its coordinates are in: the input's own for
/// one convert reads as it is, lon/lat for one it reprojects.
#[test]
fn the_product_declares_the_crs_of_its_coordinates() {
    let dir = tempfile::tempdir().unwrap();
    let path = |name: &str| dir.path().join(name);
    // Metres, valid in both.
    let geoms: Vec<_> = (0..40)
        .map(|i| Some(square(300_000.0 + f64::from(i) * 9_000.0, 5_500_000.0, 900.0).into()))
        .collect();
    write(&path("written"), &geoms);
    for (code, crs, kept) in [
        ("EPSG:3857", super::level::Crs::Epsg3857, true),
        ("EPSG:32633", super::level::Crs::Epsg4326, false),
    ] {
        unannotated(&path("written"), &path("in"), Known::Key(Some(code)));
        convert_to_overviews_strategy(path("in"), path("out"), &zooms(4, 8), once(Layout::Product))
            .unwrap();
        let file = tylertoo_io::open_parquet(std::fs::File::open(path("out")).unwrap()).unwrap();
        let out = crate::resolved_schema::ResolvedSchema::from_metadata(file.metadata()).unwrap();
        assert_eq!((out.crs(), out.reprojects()), (Some(crs), false), "{code}");
        let (stored, source) = (primary(&path("out")), primary(&path("in")));
        assert_eq!(stored.len(), geoms.len());
        assert_eq!(stored == source, kept, "{code}");
    }
}

/// The product declares every geometry its source declares, also one only the
/// `geo` key tells of, and in its own CRS.
#[test]
fn the_product_declares_the_other_geometries() {
    use geoarrow::datatypes::GeoArrowType;
    let dir = tempfile::tempdir().unwrap();
    let path = |name: &str| dir.path().join(name);
    let geoms: Vec<_> = (0..40)
        .map(|i| square(f64::from(i), 1.0, 0.4).into())
        .collect();
    // Whole row groups of nulls, then points of which some have a height.
    let centre = |i: u32| {
        let (kind, z) = if i >= 36 { (1001u32, 7f64) } else { (1, 0.0) };
        let mut wkb = vec![1];
        wkb.extend(kind.to_le_bytes());
        wkb.extend((f64::from(i) * 1e5).to_le_bytes());
        wkb.extend(1e5f64.to_le_bytes());
        wkb.extend(if kind == 1 {
            vec![]
        } else {
            z.to_le_bytes().to_vec()
        });
        (i >= 20).then_some(wkb)
    };
    let centres: ArrayRef = Arc::new((0..40).map(centre).collect::<BinaryArray>());
    super::testutil::write_input_columns(
        &path("written"),
        &geoms.into_iter().map(Some).collect::<Vec<_>>(),
        true,
        vec![(
            Field::new("centre", DataType::Binary, true),
            centres.clone(),
        )],
    );
    let file = tylertoo_io::open_parquet(std::fs::File::open(path("written")).unwrap()).unwrap();
    let batches: Vec<_> = file.build().unwrap().map(Result::unwrap).collect();
    let bare = |f: &Arc<Field>| f.as_ref().clone().with_metadata(Default::default());
    let fields: Vec<_> = batches[0].schema().fields().iter().map(bare).collect();
    let schema = Arc::new(Schema::new(fields));
    let crs = serde_json::json!({"type": "ProjectedCRS", "name": "WGS 84 / Pseudo-Mercator",
        "id": {"authority": "EPSG", "code": 3857}});
    let options = ConvertOptions {
        max_row_group_size: 5,
        ..zooms(2, 5)
    };
    for declared in [crs, serde_json::Value::Null] {
        let geo = serde_json::json!({"version": "1.1.0", "primary_column": "geometry", "columns": {
            "geometry": {"encoding": "WKB", "geometry_types": ["Polygon"]},
            "centre": {"encoding": "WKB", "geometry_types": ["Point"], "crs": declared},
        }});
        let keys = vec![tylertoo_io::KeyValue::new("geo".into(), geo.to_string())];
        let props = tylertoo_io::test_support::WriterProperties::builder()
            .set_key_value_metadata(Some(keys))
            .build();
        let write = |centres: Option<ArrayRef>| {
            let to = std::fs::File::create(path("in")).unwrap();
            let mut writer = tylertoo_io::test_support::ArrowWriter::try_new(
                to,
                schema.clone(),
                Some(props.clone()),
            )
            .unwrap();
            for b in &batches {
                let mut columns = b.columns().to_vec();
                if let Some(centres) = &centres {
                    columns[schema.index_of("centre").unwrap()] = centres.clone();
                }
                let b = RecordBatch::try_new(schema.clone(), columns).unwrap();
                writer.write(&b).unwrap();
            }
            writer.close().unwrap();
        };
        // One value cut short, in input row 31.
        let cut = (0..40)
            .map(|i| centre(i).map(|wkb| wkb[..if i == 31 { 9 } else { wkb.len() }].to_vec()));
        write(Some(Arc::new(cut.collect::<BinaryArray>())));
        let error =
            convert_to_overviews_strategy(path("in"), path("out"), &options, once(Layout::Product))
                .unwrap_err()
                .to_string();
        assert!(
            error.contains(r#"invalid geometry in column "centre" (input row 31)"#),
            "{error}"
        );
        write(None);

        convert_to_overviews_strategy(path("in"), path("out"), &options, once(Layout::Product))
            .unwrap();
        let file = tylertoo_io::open_parquet(std::fs::File::open(path("out")).unwrap()).unwrap();
        let out = crate::resolved_schema::ResolvedSchema::from_metadata(file.metadata()).unwrap();
        assert_eq!(out.geometry_name(), Some("geometry"));
        assert_eq!(out.geometry_columns(), ["centre", "geometry"]);
        let keys = file.metadata().file_metadata().key_value_metadata();
        let written = keys.unwrap().iter().find(|kv| kv.key == "geo").unwrap();
        let written: serde_json::Value =
            serde_json::from_str(written.value.as_deref().unwrap()).unwrap();
        assert_eq!(
            written["columns"]["centre"].get("crs"),
            Some(&declared),
            "{written}"
        );
        assert_eq!(
            written["columns"]["centre"]["bbox"],
            serde_json::json!([2e6, 1e5, 3.9e6, 1e5])
        );
        assert_eq!(
            written["columns"]["centre"]["geometry_types"],
            serde_json::json!(["Point", "Point Z"])
        );
        assert!(written["columns"]["geometry"]
            .get("crs")
            .is_none_or(|c| c.is_null()));
        let field = file.schema().field_with_name("centre").unwrap();
        assert!(GeoArrowType::from_extension_field(field).unwrap().is_some());
        let read: Vec<_> = file.build().unwrap().map(Result::unwrap).collect();
        let mut stored: Vec<_> = read
            .iter()
            .flat_map(|b| {
                let c = b.column_by_name("centre").unwrap().as_binary::<i32>();
                (0..c.len())
                    .map(|i| c.is_valid(i).then(|| c.value(i).to_vec()))
                    .collect::<Vec<_>>()
            })
            .collect();
        let mut source: Vec<_> = centres
            .as_binary::<i32>()
            .iter()
            .map(|v| v.map(<[u8]>::to_vec))
            .collect();
        stored.sort();
        source.sort();
        assert_eq!(stored, source, "its bytes pass through");
    }
}

/// Every job of a sharded build snaps to the grid of the whole pyramid, the
/// coarse one too, whose own levels would do with a wider one.
#[test]
fn a_level_ceiling_keeps_the_grid_of_the_whole_ladder() {
    let dir = tempfile::tempdir().unwrap();
    let path = |name: &str| dir.path().join(name);
    write(&path("in"), &fixture());
    let grid = |name: &str, zoom_ceiling| {
        let options = ConvertOptions {
            zoom_ceiling,
            ..zooms(17, 22)
        };
        convert_to_overviews_strategy(path("in"), path(name), &options, once(Layout::Working))
            .unwrap();
        let file = super::levels::reader::LevelsReader::open(&path(name)).unwrap();
        file.meta().grid()
    };
    let whole = grid("whole", None);
    assert!(whole.exponent() > crate::world::Grid::for_tiles(18, 4096).exponent());
    assert_eq!(grid("coarse", Some(18)), whole);
}

/// A shard replays the plan: its rows are a part of the input, its tables are
/// trimmed to them, and its file lists only the levels from the pivot on.
#[test]
fn a_shard_writes_the_levels_it_owns() {
    const PIVOT: u8 = 4;
    let dir = tempfile::tempdir().unwrap();
    let (input, plan) = (dir.path().join("in.parquet"), dir.path().join("plan"));
    let geoms: Vec<_> = fixture().into_iter().flatten().collect();
    super::testutil::write_one_row_groups(&input, &geoms, true, None);
    let options = zooms(0, 6);
    let save = ConvertOptions {
        save_plan: Some(plan.clone()),
        ..options.clone()
    };
    convert_to_overviews_strategy(
        &input,
        dir.path().join("whole"),
        &save,
        once(Layout::Working),
    )
    .unwrap();
    let mut seen = Seen::default();
    // The tiles over the dust at (20, 30) and the chains at latitude 10.
    for (x, y) in [(8, 6), (7, 7)] {
        let id = crate::pmtiles_writer::tile_id(PIVOT, x, y);
        let shard = ConvertOptions {
            plan: Some(plan.clone()),
            shard: Some(crate::shard::TileRange::new(PIVOT, id, id).unwrap()),
            ..options.clone()
        };
        check(&input, &shard, &mut seen);
    }
    assert!(seen.levels == 12 && seen.rows > 100, "{seen:?}");
}

/// A geometry on a coarse lattice, so that lines share ends and polygons
/// share cells.
pub(super) fn shape() -> impl Strategy<Value = Option<Geometry<f64>>> {
    let at = || (-18i32..=18, -8i32..=8).prop_map(|(x, y)| (f64::from(x), f64::from(y)));
    let half = (-3.0f64..1.2).prop_map(|e| 10f64.powf(e));
    let one = prop_oneof![
        at().prop_map(|(x, y)| Geometry::Point(Point::new(x, y))),
        proptest::collection::vec(at(), 2..5)
            .prop_map(|line| Geometry::LineString(LineString::from(line))),
        (at(), half).prop_map(|((x, y), half)| square(x, y, half).into()),
    ];
    let one = one.boxed();
    prop_oneof![
        1 => Just(None),
        20 => one.clone().prop_map(Some),
        2 => proptest::collection::vec(one, 1..4)
            .prop_map(|parts| Some(Geometry::GeometryCollection(GeometryCollection(parts)))),
    ]
}

proptest! {
    // Three converts a case.
    #![proptest_config(ProptestConfig::with_cases(12))]
    #[test]
    fn any_input_and_options_give_the_per_level_engines_levels(
        geoms in proptest::collection::vec(shape(), 1..60),
        (min_zoom, more) in (0u8..3, 0u8..6),
        (cluster, coalesce_lines, cascade, full) in any::<(bool, bool, bool, bool)>(),
        collapse in prop_oneof![
            Just(CollapseMode::Drop),
            Just(CollapseMode::Point),
            Just(CollapseMode::Square),
        ],
        ceiling in proptest::option::of(0u8..8),
        thinning_base in proptest::option::of(0u8..8),
        (read_batch_size, max_row_group_size) in (1usize..70, 1usize..40),
    ) {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("in.parquet");
        write(&input, &geoms);
        let max_zoom = min_zoom + more;
        let mut options = ConvertOptions {
            coalesce_lines,
            read_batch_size,
            max_row_group_size,
            full_column_stats: full,
            zoom_ceiling: ceiling.map(|c| c.clamp(min_zoom, max_zoom)),
            thinning_base_zoom: thinning_base.map(|z| z.clamp(min_zoom, max_zoom)),
            ..zooms(min_zoom, max_zoom)
        };
        options.simplify.cascade = cascade;
        options.simplify.collapse = collapse;
        if cluster {
            options = clustered(options);
        }
        check(&input, &options, &mut Seen::default());
    }
}
