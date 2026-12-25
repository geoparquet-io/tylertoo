//! Pass 2 of a conversion (#840): the rows, values and geometries of every
//! level, and what the file declares about them.

use std::path::Path;
use std::sync::Arc;

use arrow_array::cast::AsArray;
use arrow_array::types::UInt64Type;
use arrow_array::{
    Array, ArrayRef, BinaryArray, Float64Array, RecordBatch, StringArray, StructArray,
};
use arrow_schema::{DataType, Field, Schema, SchemaRef};
use geo::{
    Geometry, GeometryCollection, LineString, MapCoords, MultiPolygon, Point, Polygon, Validation,
};
use proptest::prelude::*;

use super::cluster::{AccumulateOp, AccumulateSpec};
use super::convert::{convert_to_overviews_shape, ConvertOptions, LevelPlan, RepresentationBand};
use super::levels::reader::LevelsReader;
use super::levels::writer::Layout;
use super::memory::MemoryBudget;
use super::read::{ReadFlow, ReadTuning};
use super::simplify::{CollapseMode, Representation};
use super::stream::FileShape;
use crate::world::from_metres;
use crate::MemoryProfile;

const EXTENT: u32 = 4096;

fn once(layout: Layout) -> FileShape {
    FileShape {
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

/// What a conversion wrote: its report, and per level of the file the rows that
/// draw there, their packed geometry last.
struct Out {
    facts: Facts,
    levels: Vec<RecordBatch>,
}

#[derive(Debug, PartialEq)]
struct Facts {
    /// Per level that draws: its features and vertices.
    drawn: Vec<(usize, usize)>,
    skipped: Vec<usize>,
    input_features: usize,
    drawn_features: usize,
}

fn convert(
    input: &Path,
    out: &Path,
    options: &ConvertOptions,
    layout: Layout,
) -> Result<Out, String> {
    let report =
        convert_to_overviews_shape(input, out, options, once(layout)).map_err(|e| e.to_string())?;
    assert!(report.levels.iter().all(|l| l.compressed_bytes > 0));
    let reader = LevelsReader::open(out).unwrap();
    let count = reader.schema().fields().len();
    let columns: Vec<usize> = (0..count - 2).collect();
    let mut levels = Vec::new();
    for (level, facts) in reader.meta().levels.iter().enumerate() {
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
            .read_level(level, &groups, &columns, (tuning, None), |b, _| {
                batches.push(b);
                Ok(ReadFlow::Continue)
            })
            .unwrap();
        let rows: usize = batches.iter().map(RecordBatch::num_rows).sum();
        assert_eq!(rows as u64, facts.features, "level {level}");
        let schema = batches
            .first()
            .map_or(reader.schema().clone(), RecordBatch::schema);
        levels.push(joined(&schema, &batches));
    }
    let drawn: Vec<_> = (report.levels.iter())
        .map(|l| (l.feature_count, l.vertex_count))
        .collect();
    let rows: Vec<_> = (levels.iter().map(RecordBatch::num_rows))
        .filter(|&n| n > 0)
        .collect();
    assert_eq!(drawn.iter().map(|d| d.0).collect::<Vec<_>>(), rows);
    Ok(Out {
        facts: Facts {
            drawn,
            skipped: (report.skipped_empty_levels.iter())
                .map(|s| s.planned_level)
                .collect(),
            input_features: report.input_features,
            drawn_features: report.drawn_features,
        },
        levels,
    })
}

/// Convert `input` to both layouts and return the levels of the working file.
/// They hold the same rows, values, geometries and order; how the input is
/// batched changes neither; the product passes its own check; and the finest
/// level is the input's rows as they are.
fn check(input: &Path, options: &ConvertOptions, seen: &mut Seen) -> Vec<(usize, usize)> {
    let dir = tempfile::tempdir().unwrap();
    let path = |name: &str| dir.path().join(name);
    let other = ConvertOptions {
        read_batch_size: options.read_batch_size * 3 + 1,
        in_flight_batches: 1,
        ..options.clone()
    };
    let working = convert(input, &path("working"), options, Layout::Working);
    let product = convert(input, &path("product"), &other, Layout::Product);
    let (working, product) = match (working, product) {
        (Ok(working), Ok(product)) => (working, product),
        (Err(working), Err(product)) => {
            assert_eq!(working, product);
            return Vec::new();
        }
        (working, product) => panic!("working {:?}, product {:?}", working.err(), product.err()),
    };
    assert_eq!(working.facts, product.facts);
    for (level, (w, p)) in working.levels.iter().zip(&product.levels).enumerate() {
        assert_eq!(w, p, "level {level}");
        seen.rows += w.num_rows();
        match w.num_rows() {
            0 => seen.skipped += 1,
            _ => seen.levels += 1,
        }
    }
    // Among its rules: every row's extent is the cells it draws in.
    let report = super::check::validate_file(path("product")).unwrap();
    let failures: Vec<_> = report
        .failures()
        .filter(|c| c.name != "complete_pyramid")
        .collect();
    assert!(failures.is_empty(), "{failures:?}");
    if options.zoom_ceiling.is_none() && options.shard.is_none() {
        // Every row pass 1 took is there once, with its source geometry.
        let stored = primary(&path("product"));
        assert_eq!(stored.len(), product.facts.input_features);
        let source = primary(input);
        for (row, wkb) in &stored {
            assert_eq!(
                (*row, wkb),
                (source[*row as usize].0, &source[*row as usize].1)
            );
        }
        if options.filter.is_none() && options.bbox.is_none() {
            verbatim(input, &path("product"), working.levels.last().unwrap());
        }
    }
    working.facts.drawn
}

/// Whether `finest`, the last level of the file at `out`, draws every row of
/// `input` that has a geometry, as it is.
fn verbatim(input: &Path, out: &Path, finest: &RecordBatch) {
    let grid = LevelsReader::open(out).unwrap().meta().grid();
    let file = tylertoo_io::open_parquet(std::fs::File::open(input).unwrap()).unwrap();
    let schema = file.schema().clone();
    let batches: Vec<_> = file.build().unwrap().map(Result::unwrap).collect();
    let source = joined(&schema, &batches);
    let wkb = source
        .column_by_name("geometry")
        .unwrap()
        .as_binary::<i32>();
    let (mut rows, mut packed) = (Vec::new(), Vec::new());
    for (row, wkb) in wkb.iter().enumerate() {
        let Some(wkb) = wkb else { continue };
        let g = crate::wkb::wkb_to_geometry(wkb).unwrap();
        let g = super::level::Crs::Epsg4326.geometry_to_mercator(g);
        if geo::CoordsIter::coords_count(&g) == 0 {
            continue;
        }
        rows.push(row as u64);
        let mut bytes = Vec::new();
        super::convert::with_member(&g, |g| {
            grid.pack(&mut bytes, &g.map_coords(|c| from_metres(c.x, c.y)));
        });
        packed.push(bytes);
    }
    let last = finest.num_columns() - 1;
    let drawn = finest.column(last - 1).as_primitive::<UInt64Type>();
    assert_eq!(drawn.values(), &rows[..]);
    let geometry: &BinaryArray = finest.column(last).as_binary();
    for (i, want) in packed.iter().enumerate() {
        assert_eq!(geometry.value(i), want, "input row {}", rows[i]);
    }
    let rows = arrow_array::UInt64Array::from(rows);
    for name in ["id", "height", "kind"] {
        let Some(column) = source.column_by_name(name) else {
            continue;
        };
        let want = arrow_select::take::take(column, &rows, None).unwrap();
        assert_eq!(finest.column_by_name(name).unwrap(), &want, "{name}");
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
    super::testutil::write_input_columns(path, geoms, true, properties(geoms.len()));
}

fn properties(rows: usize) -> Vec<(Field, ArrayRef)> {
    let of = |f: &dyn Fn(usize) -> Option<f64>| -> ArrayRef {
        Arc::new((0..rows).map(f).collect::<Float64Array>())
    };
    let kinds: StringArray = (0..rows)
        .map(|i| [Some("a"), Some("b"), None, Some("a:b")][i % 4])
        .collect();
    vec![
        (
            Field::new("height", DataType::Float64, true),
            of(&|i| (i % 5 != 0).then_some(i as f64 * 0.5)),
        ),
        (Field::new("kind", DataType::Utf8, true), Arc::new(kinds)),
    ]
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

/// The counts are those of the engine that wrote each level on its own, which
/// this one had to match row for row before that engine was deleted (#840).
#[test]
fn every_level_draws_what_it_did_before() {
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
    let cases: [(_, _, &[_]); 12] = [
        (
            "default",
            base.clone(),
            &[
                (237, 708),
                (239, 718),
                (241, 728),
                (248, 764),
                (269, 870),
                (354, 1297),
                (481, 1577),
            ],
        ),
        (
            "no cascade",
            no_cascade,
            &[
                (237, 708),
                (239, 718),
                (241, 728),
                (248, 765),
                (269, 870),
                (354, 1297),
                (481, 1577),
            ],
        ),
        (
            "clusters past a thinning base",
            clustered(deepened.clone()),
            &[
                (237, 708),
                (239, 718),
                (241, 728),
                (248, 764),
                (481, 1573),
                (481, 1575),
                (481, 1577),
            ],
        ),
        (
            "thinning base",
            deepened,
            &[
                (237, 708),
                (239, 718),
                (241, 728),
                (248, 764),
                (481, 1573),
                (481, 1575),
                (481, 1577),
            ],
        ),
        (
            "thinning base, no cascade",
            deepened_no_cascade,
            &[
                (237, 708),
                (239, 718),
                (241, 728),
                (248, 765),
                (481, 1573),
                (481, 1575),
                (481, 1577),
            ],
        ),
        (
            "drop",
            drop,
            &[
                (232, 683),
                (237, 708),
                (240, 723),
                (241, 729),
                (242, 735),
                (242, 737),
                (481, 1577),
            ],
        ),
        (
            "clusters",
            clustered(base.clone()),
            &[
                (237, 708),
                (239, 718),
                (241, 728),
                (248, 764),
                (269, 870),
                (354, 1297),
                (481, 1577),
            ],
        ),
        (
            "no coalescing",
            ConvertOptions {
                coalesce_lines: false,
                ..base.clone()
            },
            &[
                (236, 706),
                (238, 716),
                (240, 726),
                (367, 1002),
                (388, 1108),
                (473, 1535),
                (481, 1577),
            ],
        ),
        (
            "ceiling",
            ConvertOptions {
                zoom_ceiling: Some(4),
                ..base.clone()
            },
            &[(237, 708), (239, 718), (241, 728), (248, 764), (269, 870)],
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
            &[
                (245, 256),
                (247, 258),
                (251, 262),
                (248, 764),
                (270, 875),
                (362, 1337),
                (481, 1577),
            ],
        ),
        (
            "filter and box",
            ConvertOptions {
                filter: Some("id < 200".into()),
                bbox: Some([-40.0, -5.0, 20.0, 50.0]),
                ..base.clone()
            },
            &[
                (60, 177),
                (60, 177),
                (60, 177),
                (60, 177),
                (60, 177),
                (60, 177),
                (91, 242),
            ],
        ),
        (
            "gsds",
            ConvertOptions {
                levels: LevelPlan::Gsds(vec![5000.0, 700.0, 90.0]),
                ..base
            },
            &[(248, 764), (362, 1338), (481, 1577)],
        ),
    ];
    for (name, options, want) in cases {
        let mut seen = Seen::default();
        let drawn = check(&input, &options, &mut seen);
        assert_eq!(drawn, want, "{name}: features and vertices of each level");
        assert!(seen.levels > 2 && seen.rows > 200, "{name}: {seen:?}");
    }
}

/// Two source columns that differ only in case are both renamed, and an option
/// means the one it spells, on the source and on its overview.
#[test]
fn an_option_means_the_column_it_spells() {
    let dir = tempfile::tempdir().unwrap();
    let (input, out) = (dir.path().join("in"), dir.path().join("out"));
    let geoms = fixture();
    let column = |name: &str, of: fn(usize) -> f64| {
        let values = Float64Array::from_iter_values((0..geoms.len()).map(of));
        (
            Field::new(name, DataType::Float64, true),
            Arc::new(values) as ArrayRef,
        )
    };
    let columns = vec![
        column("LEVEL", |_| 0.0),
        column("level", |i| if i < 5 { 9.0 } else { 1.0 }),
    ];
    super::testutil::write_input_columns(&input, &geoms, true, columns);
    let again = dir.path().join("again");
    for (from, to) in [(&input, &out), (&out, &again)] {
        convert_to_overviews_shape(from, to, &zooms(0, 6), once(Layout::Product)).unwrap();
    }
    for source in [&input, &out, &again] {
        let kept = |filter: &str| {
            let options = ConvertOptions {
                filter: Some(filter.into()),
                ..zooms(0, 6)
            };
            let to = dir.path().join("kept");
            let report = convert_to_overviews_shape(source, &to, &options, once(Layout::Product));
            report.map(|r| r.input_features).unwrap_or_default()
        };
        assert_eq!(kept("level > 5"), 5, "{source:?}");
        assert_eq!(kept("LEVEL > 5"), 0, "{source:?}");
    }
    let source = crate::input_set::ConvertSource::resolve_path(&input).unwrap();
    let mut options = ConvertOptions {
        sort_key: Some("level".into()),
        ..zooms(0, 6)
    };
    let (schema, _) = super::convert::resolve_reserved_column_collisions(
        source.resolved_schema().unwrap(),
        &mut options,
    );
    let names: Vec<_> = schema.fields().iter().map(|f| f.name().as_str()).collect();
    let level = names.iter().rfind(|n| n.starts_with("level")).unwrap();
    assert_eq!(options.sort_key.as_deref(), Some(*level), "{names:?}");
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

    convert_to_overviews_shape(&input, &out, &options, once(Layout::Product)).unwrap();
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
        convert_to_overviews_shape(&input, &out, &options, once(Layout::Working)).unwrap();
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
            convert_to_overviews_shape(&input, &out, &options, once(layout)).unwrap();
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
        convert_to_overviews_shape(path("in"), path("out"), &zooms(4, 8), once(Layout::Product))
            .unwrap();
        let file = tylertoo_io::open_parquet(std::fs::File::open(path("out")).unwrap()).unwrap();
        let out = crate::resolved_schema::ResolvedSchema::from_metadata(file.metadata()).unwrap();
        assert_eq!((out.crs(), out.reprojects()), (Some(crs), false), "{code}");
        let (stored, source) = (primary(&path("out")), primary(&path("in")));
        assert_eq!(stored.len(), geoms.len());
        assert_eq!(stored == source, kept, "{code}");
    }
}

/// Write `geoms` with the columns `extra`, of which only the `geo` key tells
/// what the source says: `others`, by column.
fn write_declared(
    path: &Path,
    geoms: &[Option<Geometry<f64>>],
    extra: Vec<(Field, ArrayRef)>,
    others: serde_json::Value,
) {
    let dir = tempfile::tempdir().unwrap();
    let annotated = dir.path().join("annotated");
    let covering = extra.iter().all(|(f, _)| f.name() != "bbox");
    super::testutil::write_input_columns(&annotated, geoms, covering, extra);
    let file = tylertoo_io::open_parquet(std::fs::File::open(&annotated).unwrap()).unwrap();
    let bare = |f: &Arc<Field>| f.as_ref().clone().with_metadata(Default::default());
    let fields: Vec<_> = file.schema().fields().iter().map(bare).collect();
    let schema = Arc::new(Schema::new(fields));
    let mut geo = serde_json::json!({"version": "1.1.0", "primary_column": "geometry",
        "columns": {"geometry": {"encoding": "WKB", "geometry_types": []}}});
    let columns = geo["columns"].as_object_mut().unwrap();
    columns.extend(others.as_object().unwrap().clone());
    let mut writer = tylertoo_io::test_support::ArrowWriter::try_new(
        std::fs::File::create(path).unwrap(),
        schema.clone(),
        None,
    )
    .unwrap();
    for b in file.build().unwrap() {
        let b = RecordBatch::try_new(schema.clone(), b.unwrap().columns().to_vec()).unwrap();
        writer.write(&b).unwrap();
    }
    writer.append_key_value_metadata(tylertoo_io::KeyValue::new("geo".into(), geo.to_string()));
    writer.close().unwrap();
}

/// A second geometry is copied. It gets no covering, whose name another column
/// may have and whose place would change from run to run, and a value of it
/// that is no geometry stops nothing.
#[test]
fn a_second_geometry_is_copied_unread() {
    let dir = tempfile::tempdir().unwrap();
    let path = |name: &str| dir.path().join(name);
    let geoms: Vec<_> = (0..40)
        .map(|i| Some(square(f64::from(i), 1.0, 0.4).into()))
        .collect();
    let binary = |name: &str, value: &dyn Fn(usize) -> Vec<u8>| {
        let values: BinaryArray = (0..40).map(|i| Some(value(i))).collect();
        (
            Field::new(name, DataType::Binary, true),
            Arc::new(values) as ArrayRef,
        )
    };
    let text = |name: &str| {
        let values: StringArray = (0..40).map(|i| Some(format!("{name}{i}"))).collect();
        (
            Field::new(name, DataType::Utf8, true),
            Arc::new(values) as ArrayRef,
        )
    };
    // A curve, a value cut short, an empty one and a number of no type.
    let mut curve = vec![1u8, 8, 0, 0, 0, 3, 0, 0, 0];
    curve.extend([0u8; 48]);
    let odd = [curve, vec![1, 2], vec![], vec![1, 99, 0, 0, 0]];
    let utm =
        serde_json::json!({"type": "ProjectedCRS", "id": {"authority": "EPSG", "code": 32633}});
    let declared = serde_json::json!({
        "geography": {"encoding": "WKB", "geometry_types": [], "edges": "spherical"},
        "extent": {"encoding": "WKB", "geometry_types": ["Point"], "crs": utm},
        "odd": {"encoding": "WKB", "geometry_types": [], "orientation": "counterclockwise"},
    });
    let point =
        |i: usize| crate::wkb::geometry_to_wkb(&Point::new(100.0, i as f64).into()).unwrap();
    write_declared(
        &path("in"),
        &geoms,
        vec![
            binary("geography", &point),
            binary("extent", &point),
            binary("odd", &|i| odd[i % 4].clone()),
            text("bbox"),
            text("geography_bbox"),
            text("odd_bbox"),
        ],
        declared,
    );
    let options = ConvertOptions {
        max_row_group_size: 5,
        ..zooms(2, 5)
    };
    let run = |to: &str| {
        convert_to_overviews_shape(path("in"), path(to), &options, once(Layout::Product)).unwrap();
        std::fs::read(path(to)).unwrap()
    };
    let first = run("out");
    for _ in 0..4 {
        assert!(run("again") == first, "the same file each time");
    }
    let report = super::check::validate_file(path("out")).unwrap();
    assert!(report.is_valid(), "{report:?}");

    let file = tylertoo_io::open_parquet(std::fs::File::open(path("out")).unwrap()).unwrap();
    let names: Vec<_> = file
        .schema()
        .fields()
        .iter()
        .map(|f| f.name().clone())
        .collect();
    assert_eq!(
        names[names.len() - 1],
        "bbox_",
        "the covering makes way for a column: {names:?}"
    );
    let declared = |name: &str| -> serde_json::Value {
        let file = tylertoo_io::open_parquet(std::fs::File::open(path(name)).unwrap()).unwrap();
        let keys = file.metadata().file_metadata().key_value_metadata();
        let geo = keys.unwrap().iter().find(|k| k.key == "geo").unwrap();
        serde_json::from_str(geo.value.as_ref().unwrap()).unwrap()
    };
    let geo = declared("out");
    // An overview of the overview has them all still.
    convert_to_overviews_shape(path("out"), path("twice"), &options, once(Layout::Product))
        .unwrap();
    let twice = tylertoo_io::open_parquet(std::fs::File::open(path("twice")).unwrap()).unwrap();
    let again: Vec<_> = twice
        .schema()
        .fields()
        .iter()
        .map(|f| f.name().clone())
        .collect();
    assert_eq!(again, names);
    let entries = |geo: &serde_json::Value| {
        ["geography", "extent_", "odd"].map(|name| geo["columns"][name].clone())
    };
    assert_eq!(entries(&declared("twice")), entries(&geo));
    let columns = &geo["columns"];
    assert_eq!(
        columns["geometry"]["covering"]["bbox"]["xmin"],
        serde_json::json!(["bbox_", "xmin"])
    );
    let plain = |entry: serde_json::Value| {
        let mut all = serde_json::json!({"encoding": "WKB", "geometry_types": []});
        all.as_object_mut()
            .unwrap()
            .extend(entry.as_object().unwrap().clone());
        all
    };
    assert_eq!(
        columns["geography"],
        plain(serde_json::json!({"edges": "spherical"}))
    );
    assert_eq!(columns["extent_"], plain(serde_json::json!({"crs": utm})));
    assert_eq!(
        columns["odd"],
        plain(serde_json::json!({"orientation": "counterclockwise"}))
    );
    for b in file.build().unwrap().chain(twice.build().unwrap()) {
        let b = b.unwrap();
        let odd_out = b.column_by_name("odd").unwrap().as_binary::<i32>();
        let text_out = b.column_by_name("bbox").unwrap().as_string::<i32>();
        for (text, value) in text_out.iter().zip(odd_out) {
            let row: usize = text.unwrap().strip_prefix("bbox").unwrap().parse().unwrap();
            assert_eq!(value.unwrap(), odd[row % 4]);
        }
    }
}

/// The product declares every geometry its source declares, also one only the
/// `geo` key tells of, and in its own CRS.
#[test]
fn the_product_declares_the_other_geometries() {
    let dir = tempfile::tempdir().unwrap();
    let path = |name: &str| dir.path().join(name);
    let geoms: Vec<_> = (0..40)
        .map(|i| Some(square(f64::from(i), 1.0, 0.4).into()))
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
    let crs = serde_json::json!({"type": "ProjectedCRS", "name": "WGS 84 / Pseudo-Mercator",
        "id": {"authority": "EPSG", "code": 3857}});
    let options = ConvertOptions {
        max_row_group_size: 5,
        ..zooms(2, 5)
    };
    for declared in [crs, serde_json::Value::Null] {
        write_declared(
            &path("in"),
            &geoms,
            vec![(
                Field::new("centre", DataType::Binary, true),
                centres.clone(),
            )],
            serde_json::json!({"centre": {"encoding": "WKB", "geometry_types": ["Point"],
                "crs": declared, "bbox": [0.0, 0.0, 1.0, 1.0]}}),
        );
        convert_to_overviews_shape(path("in"), path("out"), &options, once(Layout::Product))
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
        // What only a look at every value could confirm is not said.
        assert_eq!(written["columns"]["centre"].get("bbox"), None);
        assert_eq!(
            written["columns"]["centre"]["geometry_types"],
            serde_json::json!([])
        );
        assert!(written["columns"]["geometry"]
            .get("crs")
            .is_none_or(|c| c.is_null()));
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

/// A second geometry has one declaration for the rows of every part. A CRS
/// that is not the same in each is unknown, never the first part's; edges have
/// no such value.
#[test]
fn parts_that_disagree_on_a_second_geometry_declare_no_crs() {
    let geoms: Vec<_> = (0..10)
        .map(|i| Some(square(f64::from(i), 1.0, 0.4).into()))
        .collect();
    let centres: ArrayRef = Arc::new((0..10).map(|_| Some([1u8])).collect::<BinaryArray>());
    let id = |code: u32| serde_json::json!({"id": {"authority": "EPSG", "code": code}});
    let named = |code: u32| {
        let mut crs = id(code);
        crs["name"] = "another spelling".into();
        crs
    };
    // The declared `crs` of the output, or the error, and whether it warns.
    let run_all = |declared: Vec<serde_json::Value>| {
        let dir = tempfile::tempdir().unwrap();
        let parts = dir.path().join("parts");
        std::fs::create_dir(&parts).unwrap();
        for (i, declared) in declared.into_iter().enumerate() {
            let name = format!("{i}.parquet");
            let field = Field::new("centre", DataType::Binary, true);
            let others = match declared {
                serde_json::Value::Null => serde_json::json!({}),
                declared => serde_json::json!({"centre": declared}),
            };
            write_declared(
                &parts.join(name),
                &geoms,
                vec![(field, centres.clone())],
                others,
            );
        }
        let out = dir.path().join("out");
        let report =
            convert_to_overviews_shape(parts, out.clone(), &zooms(2, 5), once(Layout::Product))
                .map_err(|e| e.to_string())?;
        let file = tylertoo_io::open_parquet(std::fs::File::open(out).unwrap()).unwrap();
        let keys = file.metadata().file_metadata().key_value_metadata();
        let geo = keys.unwrap().iter().find(|kv| kv.key == "geo").unwrap();
        let geo: serde_json::Value = serde_json::from_str(geo.value.as_deref().unwrap()).unwrap();
        let warns = (report.diagnostics.iter()).any(|d| d.to_string().contains("\"centre\""));
        assert_eq!(geo["columns"]["centre"].get("epoch"), None);
        assert_eq!(geo["columns"]["centre"].get("orientation"), None);
        Ok::<_, String>((geo["columns"]["centre"].get("crs").cloned(), warns))
    };
    let run = |a, b| run_all(vec![a, b]);
    let with = |key: &str, value: serde_json::Value| {
        let mut entry = serde_json::json!({"encoding": "WKB", "geometry_types": []});
        entry[key] = value;
        entry
    };
    let plain = serde_json::json!({"encoding": "WKB", "geometry_types": []});
    let unknown = with("crs", serde_json::Value::Null);
    for (a, b, declared) in [
        (with("crs", id(2154)), with("crs", id(3857)), None),
        // No CRS is lon/lat, `null` an unknown one.
        (plain.clone(), unknown.clone(), None),
        (with("crs", id(2154)), plain.clone(), None),
        (with("epoch", 2020.5.into()), plain.clone(), None),
        // One part does not say that it is a geometry, and may be the first.
        (
            serde_json::Value::Null,
            with("orientation", "counterclockwise".into()),
            None,
        ),
        (
            with("orientation", "counterclockwise".into()),
            serde_json::Value::Null,
            None,
        ),
        (with("crs", id(2154)), serde_json::Value::Null, None),
        (
            with("crs", id(2154)),
            with("crs", named(2154)),
            Some(Some(id(2154))),
        ),
        (plain.clone(), with("crs", id(4326)), Some(None)),
        (
            unknown.clone(),
            unknown,
            Some(Some(serde_json::Value::Null)),
        ),
    ] {
        let (crs, warns) = run(a.clone(), b.clone()).unwrap();
        let want = declared.clone().unwrap_or(Some(serde_json::Value::Null));
        assert_eq!((crs, warns), (want, declared.is_none()), "{a} {b}");
    }
    let round = with("edges", "spherical".into());
    let silent = serde_json::Value::Null;
    for (a, b) in [(&round, &plain), (&round, &silent), (&silent, &round)] {
        let err = run(a.clone(), b.clone()).unwrap_err();
        assert!(err.contains("\"centre\"") && err.contains("edges"), "{err}");
    }
    // The file that differs is the one named.
    let err = run_all(vec![silent.clone(), silent, round]).unwrap_err();
    assert!(
        err.contains("2.parquet") && !err.contains("1.parquet"),
        "{err}"
    );
}

/// A native geometry that only a later part declares stays the data it is in
/// the first one, with a warning.
#[test]
fn a_native_geometry_the_first_part_does_not_declare_stays_data() {
    let dir = tempfile::tempdir().unwrap();
    let parts = dir.path().join("parts");
    std::fs::create_dir(&parts).unwrap();
    let geoms: Vec<_> = (0..10)
        .map(|i| Some(square(f64::from(i), 1.0, 0.4).into()))
        .collect();
    let axis = |name: &str| {
        let values: ArrayRef = Arc::new(Float64Array::from(vec![1.0; 10]));
        (Arc::new(Field::new(name, DataType::Float64, false)), values)
    };
    let centres: ArrayRef = Arc::new(StructArray::from(vec![axis("x"), axis("y")]));
    let field = Field::new("centre", centres.data_type().clone(), true);
    let declared = serde_json::json!({"centre": {"encoding": "point", "geometry_types": []}});
    for (name, others) in [
        ("a.parquet", serde_json::json!({})),
        ("b.parquet", declared),
    ] {
        let column = (field.clone(), centres.clone());
        write_declared(&parts.join(name), &geoms, vec![column], others);
    }
    let out = dir.path().join("out");
    let report =
        convert_to_overviews_shape(parts, &out, &zooms(2, 5), once(Layout::Product)).unwrap();
    let warned = report.diagnostics.iter().map(ToString::to_string);
    let warned = warned.filter(|d| d.contains("\"centre\"") && d.contains("plain data"));
    assert_eq!(warned.count(), 1);
    let file = tylertoo_io::open_parquet(std::fs::File::open(out).unwrap()).unwrap();
    let resolved = crate::resolved_schema::ResolvedSchema::from_metadata(file.metadata()).unwrap();
    assert_eq!(resolved.geometry_columns(), ["geometry"]);
    let kept = file.schema().field_with_name("centre").unwrap();
    assert_eq!(kept.data_type(), field.data_type());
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
        convert_to_overviews_shape(path("in"), path(name), &options, once(Layout::Working))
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
    convert_to_overviews_shape(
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
    assert!(seen.levels == 6 && seen.rows > 50, "{seen:?}");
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

/// Names a second geometry, a covering or the format itself would take, each
/// for a second geometry or for text.
fn others() -> impl Strategy<Value = Vec<(&'static str, bool)>> {
    let names = ["geography", "bbox", "c2", "c2_bbox", "extent", "level"];
    let of = |name| proptest::option::of(any::<bool>().prop_map(move |geometry| (name, geometry)));
    names
        .map(of)
        .prop_map(|all| all.into_iter().flatten().collect())
}

/// [`write`], with the columns of [`others`].
fn write_with(path: &Path, geoms: &[Option<Geometry<f64>>], others: &[(&str, bool)]) {
    let (mut extra, mut declared) = (properties(geoms.len()), serde_json::json!({}));
    for &(name, geometry) in others {
        let n = 0..geoms.len();
        extra.push(if geometry {
            declared[name] = serde_json::json!({"encoding": "WKB", "geometry_types": []});
            // Not all of them geometries.
            let values: BinaryArray = n.map(|i| (i % 3 > 0).then_some([i as u8; 5])).collect();
            (
                Field::new(name, DataType::Binary, true),
                Arc::new(values) as ArrayRef,
            )
        } else {
            let values: StringArray = n.map(|i| Some(i.to_string())).collect();
            (
                Field::new(name, DataType::Utf8, true),
                Arc::new(values) as ArrayRef,
            )
        });
    }
    write_declared(path, geoms, extra, declared);
}

proptest! {
    // Four converts a case.
    #![proptest_config(ProptestConfig::with_cases(12))]
    #[test]
    fn any_input_and_options_give_one_set_of_levels(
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
        others in others(),
    ) {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("in.parquet");
        write_with(&input, &geoms, &others);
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
        let product = |name: &str| {
            let out = dir.path().join(name);
            convert_to_overviews_shape(&input, &out, &options, once(Layout::Product)).ok()?;
            Some(std::fs::read(out).unwrap())
        };
        prop_assert!(product("one") == product("two"), "the same file each time");
    }
}
