//! Pass 2 of a conversion (#840): the rows, values and geometries of every
//! level, and what the file declares about them.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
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

use super::assign_stream::{last_path_streamed, with_stream_assign};
use super::cluster::{AccumulateOp, AccumulateSpec};
use super::convert::{convert_to_overviews_shape, ConvertOptions, LevelPlan, RepresentationBand};
use super::level::Crs;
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
    if batches.is_empty() {
        return RecordBatch::new_empty(schema.clone());
    }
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
            // A source may have one that is not the format's.
            .and_then(|r| r.as_primitive_opt::<UInt64Type>().cloned());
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
    let source = Written {
        path: input.into(),
        whole: input.into(),
        crs: Some(Crs::Epsg4326),
    };
    check_written(&source, options, seen)
}

/// [`check`], for an input of any parts and CRS.
fn check_written(
    source: &Written,
    options: &ConvertOptions,
    seen: &mut Seen,
) -> Vec<(usize, usize)> {
    let input = &source.path;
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
        let Some(crs) = source.crs else {
            return working.facts.drawn;
        };
        let rows = primary(&source.whole);
        for (row, wkb) in &stored {
            assert_eq!((*row, wkb), (rows[*row as usize].0, &rows[*row as usize].1));
        }
        if options.filter.is_none() && options.bbox.is_none() {
            let finest = working.levels.last().unwrap();
            verbatim((&source.whole, crs), &path("product"), finest);
        }
    }
    working.facts.drawn
}

/// Whether `finest`, the last level of the file at `out`, draws every row of
/// `input`, in `crs`, that has a geometry, as it is.
fn verbatim((input, crs): (&Path, Crs), out: &Path, finest: &RecordBatch) {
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
        if !is_drawable(&Some(g.clone())) {
            continue;
        }
        let g = crs.geometry_to_mercator(g);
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

pub(crate) fn zooms(min_zoom: u8, max_zoom: u8) -> ConvertOptions {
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

/// Two specks far apart are as wide as a feature the coarse levels take, and
/// draw nothing there: a file that ends at those levels does not hold them.
#[test]
fn a_file_cut_by_a_ceiling_holds_no_row_it_does_not_draw() {
    let dir = tempfile::tempdir().unwrap();
    let (input, out) = (dir.path().join("in.parquet"), dir.path().join("out"));
    let specks = MultiPolygon(vec![square(-20.0, 1.0, 1e-4), square(20.0, 1.0, 1e-4)]);
    write(
        &input,
        &[Some(specks.into()), Some(square(0.0, 1.0, 15.0).into())],
    );
    for (ceiling, want) in [(None, vec![0, 1]), (Some(3), vec![1])] {
        let mut options = ConvertOptions {
            zoom_ceiling: ceiling,
            ..zooms(0, 6)
        };
        options.simplify.collapse = CollapseMode::Drop;
        convert_to_overviews_shape(&input, &out, &options, once(Layout::Product)).unwrap();
        let rows: Vec<_> = primary(&out).into_iter().map(|r| r.0).collect();
        assert_eq!(rows, want, "{ceiling:?}");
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
    // A selection drops it: that is what an exclusion asks for.
    for source in ["in", "out"] {
        let select = |include: Option<Vec<String>>, exclude: Vec<String>| {
            let options = ConvertOptions {
                properties: super::properties::PropertySelection {
                    include,
                    exclude,
                    ..Default::default()
                },
                ..options.clone()
            };
            let to = path("selected");
            convert_to_overviews_shape(path(source), to, &options, once(Layout::Product))
        };
        let excluded = select(None, vec!["extent".into()]).unwrap().diagnostics;
        let excluded = format!("{excluded:?}");
        assert!(!excluded.contains("excluded property"), "{excluded}");
        let included = select(Some(vec!["extent".into()]), vec![]).unwrap_err();
        let included = included.to_string();
        assert!(
            included.contains(r#""extent" is a second geometry column"#),
            "{included}"
        );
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

/// `cases` of a property, or `PROPTEST_CASES`; a failure shrinks for a minute.
pub(crate) fn cases(cases: u32) -> ProptestConfig {
    let asked = std::env::var("PROPTEST_CASES").ok();
    ProptestConfig {
        cases: asked.and_then(|n| n.parse().ok()).unwrap_or(cases),
        max_shrink_iters: 2_000,
        max_shrink_time: 60_000,
        ..Default::default()
    }
}

/// A place on a coarse lattice, so that lines share ends and polygons share
/// cells, or at an edge of the world.
fn place() -> impl Strategy<Value = (f64, f64)> + Clone {
    let lattice = (-18i32..=18, -8i32..=8).prop_map(|(x, y)| (f64::from(x), f64::from(y)));
    let edge = (
        prop::sample::select(vec![-190.0, -180.0, -179.99, 0.0, 179.99, 180.0, 186.0]),
        prop::sample::select(vec![-90.0, -89.95, -85.06, 0.0, 85.06, 89.95, 90.0]),
    );
    prop_oneof![12 => lattice, 1 => edge]
}

/// The cell of the lattice whose south-west corner is `(x, y)`. Its borders
/// are crooked, and those two cells share have the same vertices.
fn cell(x: f64, y: f64) -> Polygon<f64> {
    // The places between two corners, the lower first.
    let border = |a: (f64, f64), b: (f64, f64)| -> Vec<(f64, f64)> {
        let bend = |i: u32| {
            let seed = a.0 * 12.9898 + a.1 * 78.233 + b.0 * 3.7 + f64::from(i) * 37.719;
            0.2 * libm::sin(seed)
        };
        let at = |i: u32| {
            let t = f64::from(i) / 8.0;
            let (dx, dy) = (b.0 - a.0, b.1 - a.1);
            let off = if i % 8 == 0 { 0.0 } else { bend(i) };
            (a.0 + t * dx - off * dy, a.1 + t * dy + off * dx)
        };
        (0..=8).map(at).collect()
    };
    let (e, n) = (x + 1.0, y + 1.0);
    let back = |line: Vec<_>| line.into_iter().rev();
    let ring = (border((x, y), (e, y)).into_iter())
        .chain(border((e, y), (e, n)))
        .chain(back(border((x, n), (e, n))))
        .chain(back(border((x, y), (x, n))));
    let mut ring: Vec<_> = ring.collect();
    ring.dedup();
    Polygon::new(ring.into(), vec![])
}

/// A polygon of any outline: a square, a cell of a mosaic, a star of up to 29
/// points, with a hole or not and wound either way, a sliver, one that touches
/// itself in a point or along its hole, or one that crosses itself.
fn polygon() -> impl Strategy<Value = Polygon<f64>> {
    let half = (-3.0f64..1.2).prop_map(|e| 10f64.powf(e)).boxed();
    let around = |(x, y): (f64, f64), half: f64, ring: &[(f64, f64)]| -> LineString<f64> {
        let place = |&(dx, dy): &(f64, f64)| (x + dx * half, y + dy * half);
        ring.iter().map(place).collect::<Vec<_>>().into()
    };
    let star = |reach: &[f64], scale: f64| -> Vec<(f64, f64)> {
        let n = reach.len() as f64;
        let place = |(ray, i): (&f64, u32)| {
            let turn = std::f64::consts::TAU * f64::from(i) / n;
            (ray * scale * libm::cos(turn), ray * scale * libm::sin(turn))
        };
        reach.iter().zip(0..).map(place).collect()
    };
    prop_oneof![
        4 => (place(), half.clone()).prop_map(|((x, y), half)| square(x, y, half)),
        3 => (-18i32..18, -8i32..8).prop_map(|(x, y)| cell(x.into(), y.into())),
        3 => (
            place(),
            half.clone(),
            proptest::collection::vec(0.3f64..1.0, 5..30),
            any::<(bool, bool)>(),
        )
            .prop_map(move |(at, half, reach, (holed, back))| {
                let mut shell = star(&reach, 1.0);
                if back {
                    shell.reverse();
                }
                let hole = holed.then(|| around(at, half, &star(&reach, 0.5)));
                Polygon::new(around(at, half, &shell), hole.into_iter().collect())
            }),
        1 => (place(), half.clone(), -5.0f64..-1.0).prop_map(move |(at, half, thin)| {
            let sliver = [(-1.0, 0.0), (1.0, 0.3), (1.0, 0.3 + 10f64.powf(thin))];
            Polygon::new(around(at, half, &sliver), vec![])
        }),
        1 => (place(), half, 0u8..3).prop_map(move |(at, half, how)| {
            let (shell, hole): (&[_], &[_]) = match how {
                // Two squares that share a corner, in one ring.
                0 => (
                    &[(0., 0.), (1., 0.), (1., 1.), (0., 1.), (0., 0.), (-1., 0.), (-1., -1.), (0., -1.)],
                    &[],
                ),
                1 => (
                    &[(-1., -1.), (1., -1.), (1., 1.), (-1., 1.)],
                    &[(-1., 0.), (0., 0.5), (0.5, 0.), (0., -0.5)],
                ),
                _ => (&[(-1., -1.), (1., 1.), (1., -1.), (-1., 0.4)], &[]),
            };
            let hole = (!hole.is_empty()).then(|| around(at, half, hole));
            Polygon::new(around(at, half, shell), hole.into_iter().collect())
        }),
    ]
}

/// A line, a polygon, or several.
fn outline() -> impl Strategy<Value = Geometry<f64>> {
    let line = || proptest::collection::vec(place(), 2..5).prop_map(LineString::from);
    prop_oneof![
        8 => line().prop_map(Geometry::LineString),
        10 => polygon().prop_map(Geometry::Polygon),
        1 => proptest::collection::vec(line(), 0..4)
            .prop_map(|all| Geometry::MultiLineString(geo::MultiLineString(all))),
        2 => proptest::collection::vec(polygon(), 0..4)
            .prop_map(|all| Geometry::MultiPolygon(MultiPolygon(all))),
    ]
}

/// Any geometry, alone or in collections; one with no vertex, or with one that
/// is nowhere.
pub(super) fn shape() -> impl Strategy<Value = Option<Geometry<f64>>> {
    let one = prop_oneof![
        8 => place().prop_map(|(x, y)| Geometry::Point(Point::new(x, y))),
        2 => proptest::collection::vec(place(), 0..4)
            .prop_map(|all| Geometry::MultiPoint(all.into())),
        18 => outline(),
    ];
    let one = one.prop_recursive(2, 8, 4, |inner| {
        proptest::collection::vec(inner, 0..4)
            .prop_map(|parts| Geometry::GeometryCollection(GeometryCollection(parts)))
    });
    prop_oneof![
        1 => Just(None),
        1 => Just(Some(Geometry::Point(Point::new(f64::NAN, 1.0)))),
        30 => one.prop_map(Some),
    ]
}

/// Whether a conversion takes `geom`: it has a vertex, and all are somewhere.
pub(super) fn is_drawable(geom: &Option<Geometry<f64>>) -> bool {
    use geo::CoordsIter;
    geom.as_ref().is_some_and(|g| {
        g.coords_count() > 0 && g.coords_iter().all(|c| c.x.is_finite() && c.y.is_finite())
    })
}

/// What the `geo` key says of a second geometry.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) enum Declared {
    Plain,
    Utm,
    Unknown,
    Spherical,
}

impl Declared {
    fn entry(self) -> serde_json::Value {
        let mut entry = serde_json::json!({"encoding": "WKB", "geometry_types": []});
        match self {
            Self::Plain => {}
            Self::Utm => {
                entry["crs"] = serde_json::json!({"type": "ProjectedCRS",
                "id": {"authority": "EPSG", "code": 32633}})
            }
            Self::Unknown => entry["crs"] = serde_json::Value::Null,
            Self::Spherical => entry["edges"] = "spherical".into(),
        }
        entry
    }
}

#[derive(Debug, Clone, Copy)]
pub(super) enum Column {
    Text,
    /// Long text, few values.
    Dictionary,
    List,
    Number,
    /// Bytes, not all of them a geometry.
    Geometry(Declared),
}

impl Column {
    fn values(self, name: &str, rows: usize) -> (Field, ArrayRef) {
        use arrow_array::types::{Int32Type, Int64Type};
        let n = 0..rows;
        let array: ArrayRef = match self {
            // Long in every third run of 32 rows.
            Self::Text => Arc::new(
                n.map(|i| {
                    (i % 6 > 0).then(|| format!("{name} {i}{:1$}", "", i / 32 % 3 / 2 * 900))
                })
                .collect::<StringArray>(),
            ),
            Self::Dictionary => {
                let values = ["a".repeat(300), "b".into()];
                let of = |i: usize| (!i.is_multiple_of(5)).then(|| values[i % 2].as_str());
                Arc::new(
                    n.map(of)
                        .collect::<arrow_array::DictionaryArray<Int32Type>>(),
                )
            }
            Self::List => {
                let of = |i: usize| {
                    (!i.is_multiple_of(4)).then(|| (0..i % 4).map(move |j| Some((i * j) as i64)))
                };
                Arc::new(arrow_array::ListArray::from_iter_primitive::<Int64Type, _, _>(n.map(of)))
            }
            Self::Number => Arc::new(
                n.map(|i| (i % 7 > 0).then_some(i as f64 * 0.5))
                    .collect::<Float64Array>(),
            ),
            Self::Geometry(_) => Arc::new(
                n.map(|i| (i % 3 > 0).then_some([i as u8; 5]))
                    .collect::<BinaryArray>(),
            ),
        };
        (Field::new(name, array.data_type().clone(), true), array)
    }
}

/// Names that a covering or the format takes, or that differ from one it takes
/// in case or underscores.
const NAMES: [&str; 17] = [
    "geography",
    "bbox",
    "bbox_",
    "c2",
    "c2_bbox",
    "extent",
    "Extent",
    "extent_",
    "level",
    "LEVEL",
    "level_",
    "levels",
    "input_row",
    "point_count",
    "levels_point_count",
    "coalesced_count",
    "levels_height",
];

/// A source: any geometries in any CRS, columns under any name, in any parts
/// and row groups. Its `id` counts the rows of all parts.
#[derive(Debug, Clone)]
pub(crate) struct Input {
    pub(super) geoms: Vec<Option<Geometry<f64>>>,
    /// Lon/lat when `None`.
    pub(super) crs: Option<&'static str>,
    pub(super) others: Vec<(&'static str, Column)>,
    /// Whether the `geo` key lists the kinds of `geoms`, or none.
    typed: bool,
    /// What the last part says of its second geometries, unless as the others.
    odd: Option<Declared>,
    pub(super) rows_a_group: usize,
    parts: usize,
}

/// An [`Input`] on disk.
pub(crate) struct Written {
    /// What to convert: a file, or a folder of parts.
    pub(crate) path: PathBuf,
    /// Every row in one file.
    pub(crate) whole: PathBuf,
    /// The CRS a conversion reads it in; `None` when it reprojects.
    crs: Option<Crs>,
}

pub(crate) fn input(rows: std::ops::Range<usize>) -> impl Strategy<Value = Input> {
    let declared = || {
        prop::sample::select(vec![
            Declared::Plain,
            Declared::Utm,
            Declared::Unknown,
            Declared::Spherical,
        ])
    };
    let column = prop_oneof![
        1 => Just(Column::Text),
        1 => Just(Column::Dictionary),
        1 => Just(Column::List),
        1 => Just(Column::Number),
        3 => declared().prop_map(Column::Geometry),
    ];
    let others = (
        prop::sample::subsequence(NAMES.to_vec(), 0..7).prop_shuffle(),
        proptest::collection::vec(column, 7),
    );
    let crs = prop_oneof![
        3 => Just(None),
        1 => Just(Some("EPSG:3857")),
        1 => Just(Some("EPSG:32633")),
    ];
    // Outlines alone, once declared, are assigned as they stream: polygons by
    // default, lines too where no line is joined.
    let some = |all: BoxedStrategy<Geometry<f64>>| {
        proptest::collection::vec(
            prop_oneof![1 => Just(None), 20 => all.prop_map(Some)],
            rows.clone(),
        )
    };
    let geoms = prop_oneof![
        proptest::collection::vec(shape(), rows.clone()),
        some(outline().boxed()),
        some(polygon().prop_map(Geometry::Polygon).boxed()),
    ];
    (
        (geoms, any::<bool>()),
        crs,
        others.prop_map(|(names, columns)| names.into_iter().zip(columns).collect()),
        proptest::option::weighted(0.4, declared()),
        prop_oneof![Just(1000), 1usize..20],
        prop_oneof![Just(1), 2usize..4],
    )
        .prop_map(
            |((geoms, typed), crs, others, odd, rows_a_group, parts)| Input {
                geoms,
                crs,
                others,
                typed,
                odd,
                rows_a_group,
                parts,
            },
        )
}

impl Input {
    pub(crate) fn write(&self, dir: &Path) -> Written {
        let to_crs = |c: geo::Coord<f64>| match self.crs {
            None => c,
            Some("EPSG:3857") => crate::world::lnglat_to_metres(c.x, c.y).into(),
            Some(_) => (500_000.0 + c.x * 2_000.0, c.y * 100_000.0).into(),
        };
        let geoms: Vec<_> = (self.geoms.iter())
            .map(|g| g.as_ref().map(|g| g.map_coords(to_crs)))
            .collect();
        let (mut extra, mut declared) = (properties(geoms.len()), serde_json::json!({}));
        for &(name, column) in &self.others {
            extra.push(column.values(name, geoms.len()));
            if let Column::Geometry(says) = column {
                declared[name] = says.entry();
            }
        }
        let mut primary = Declared::Plain.entry();
        if self.typed {
            primary["geometry_types"] = self.kinds().into_iter().collect();
        }
        if let Some(crs) = self.crs {
            primary["crs"] = crs.into();
        }
        if self.others.iter().all(|(name, _)| *name != "bbox") {
            let side = |side: &str| serde_json::json!(["bbox", side]);
            primary["covering"] = serde_json::json!({"bbox": {"xmin": side("xmin"),
                "ymin": side("ymin"), "xmax": side("xmax"), "ymax": side("ymax")}});
        }
        declared["geometry"] = primary;
        let (whole, path) = (dir.join("whole.parquet"), dir.join("parts"));
        write_declared(&whole, &geoms, extra, declared);
        self.split(&whole, &path);
        Written {
            path,
            whole,
            crs: match self.crs {
                None => Some(Crs::Epsg4326),
                Some("EPSG:3857") => Some(Crs::Epsg3857),
                Some(_) => None,
            },
        }
    }

    /// The kinds of geometry the rows hold, as GeoParquet names them.
    fn kinds(&self) -> std::collections::BTreeSet<&'static str> {
        let kind = |g: &Geometry<f64>| match g {
            Geometry::Point(_) => "Point",
            Geometry::MultiPoint(_) => "MultiPoint",
            Geometry::Line(_) | Geometry::LineString(_) => "LineString",
            Geometry::MultiLineString(_) => "MultiLineString",
            Geometry::Polygon(_) | Geometry::Rect(_) | Geometry::Triangle(_) => "Polygon",
            Geometry::MultiPolygon(_) => "MultiPolygon",
            Geometry::GeometryCollection(_) => "GeometryCollection",
        };
        self.geoms.iter().flatten().map(kind).collect()
    }

    /// The rows of `whole` in the parts and row groups of this input.
    fn split(&self, whole: &Path, dir: &Path) {
        std::fs::create_dir(dir).unwrap();
        let file = tylertoo_io::open_parquet(std::fs::File::open(whole).unwrap()).unwrap();
        let schema = file.schema().clone();
        let batches: Vec<_> = file.build().unwrap().map(Result::unwrap).collect();
        let rows = joined(&schema, &batches);
        let step = rows.num_rows().div_ceil(self.parts).max(1);
        let starts: Vec<_> = (0..rows.num_rows()).step_by(step).collect();
        for (part, &start) in starts.iter().enumerate() {
            let mut geo = geo_key(whole);
            if part > 0 && part + 1 == starts.len() {
                for (name, column) in &self.others {
                    if let (Column::Geometry(_), Some(odd)) = (column, self.odd) {
                        geo["columns"][*name] = odd.entry();
                    }
                }
            }
            let props = tylertoo_io::test_support::WriterProperties::builder()
                .set_max_row_group_row_count(Some(self.rows_a_group))
                .set_key_value_metadata(Some(vec![tylertoo_io::KeyValue::new(
                    "geo".into(),
                    geo.to_string(),
                )]))
                .build();
            let part = dir.join(format!("{part}.parquet"));
            let part = std::fs::File::create(part).unwrap();
            let mut writer =
                tylertoo_io::test_support::ArrowWriter::try_new(part, schema.clone(), Some(props))
                    .unwrap();
            let end = rows.num_rows().min(start + step);
            // It recurses once for each row group of a batch.
            for at in (start..end).step_by(self.rows_a_group) {
                let n = self.rows_a_group.min(end - at);
                writer.write(&rows.slice(at, n)).unwrap();
            }
            writer.close().unwrap();
        }
    }

    /// The second geometries, and what all parts say of each, if they agree.
    fn second_geometries(&self) -> impl Iterator<Item = (&str, Declared, Option<Declared>)> {
        let step = self.geoms.len().div_ceil(self.parts).max(1);
        let odd = self.odd.filter(|_| self.geoms.len() > step);
        self.others
            .iter()
            .filter_map(move |&(name, column)| match column {
                Column::Geometry(says) => Some((name, says, odd.filter(|&odd| odd != says))),
                _ => None,
            })
    }

    /// The columns that hold numbers.
    pub(super) fn numbers(&self) -> Vec<&'static str> {
        let others = self.others.iter();
        let numbers = others.filter(|(_, column)| matches!(column, Column::Number));
        ["id", "height"]
            .into_iter()
            .chain(numbers.map(|(name, _)| *name))
            .collect()
    }

    /// The rows a conversion takes.
    pub(super) fn drawable(&self) -> Vec<i64> {
        let rows = self.geoms.iter().enumerate();
        rows.filter(|(_, g)| is_drawable(g))
            .map(|(i, _)| i as i64)
            .collect()
    }
}

fn geo_key(path: &Path) -> serde_json::Value {
    let file = tylertoo_io::open_parquet(std::fs::File::open(path).unwrap()).unwrap();
    let keys = file.metadata().file_metadata().key_value_metadata();
    let geo = keys.unwrap().iter().find(|k| k.key == "geo").unwrap();
    serde_json::from_str(geo.value.as_ref().unwrap()).unwrap()
}

/// The rows of `whole` whose `id`s are `ids`, in that order.
pub(super) fn reordered(whole: &Path, to: &Path, ids: &[i64]) {
    let file = tylertoo_io::open_parquet(std::fs::File::open(whole).unwrap()).unwrap();
    let schema = file.schema().clone();
    let batches: Vec<_> = file.build().unwrap().map(Result::unwrap).collect();
    let ids = arrow_array::UInt64Array::from_iter_values(ids.iter().map(|&id| id as u64));
    let rows = arrow_select::take::take_record_batch(&joined(&schema, &batches), &ids).unwrap();
    let to = std::fs::File::create(to).unwrap();
    let mut writer = tylertoo_io::test_support::ArrowWriter::try_new(to, schema, None).unwrap();
    writer.write(&rows).unwrap();
    let geo = geo_key(whole).to_string();
    writer.append_key_value_metadata(tylertoo_io::KeyValue::new("geo".into(), geo));
    writer.close().unwrap();
}

/// The `id`s of the file at `path`, in its order.
pub(super) fn ids(path: &Path) -> Vec<i64> {
    let file = tylertoo_io::open_parquet(std::fs::File::open(path).unwrap()).unwrap();
    let ids = |b: RecordBatch| {
        let ids = b.column_by_name("id").unwrap();
        ids.as_primitive::<arrow_array::types::Int64Type>()
            .values()
            .to_vec()
    };
    file.build()
        .unwrap()
        .flat_map(|b| ids(b.unwrap()))
        .collect()
}

/// The values of `column` as text, whatever holds them.
pub(super) fn shown(column: &ArrayRef) -> Vec<String> {
    let options = arrow_cast::display::FormatOptions::new().with_null("null");
    let values = arrow_cast::display::ArrayFormatter::try_new(column, &options).unwrap();
    (0..column.len())
        .map(|i| values.value(i).to_string())
        .collect()
}

/// The data of the file at `path`, by `id`: every column but coverings and the
/// format's own, by the name its source has for it, and `geometry` only when
/// `exact`.
pub(super) fn data(path: &Path, exact: bool) -> BTreeMap<i64, BTreeMap<String, String>> {
    let file = tylertoo_io::open_parquet(std::fs::File::open(path).unwrap()).unwrap();
    let names = crate::resolved_schema::ResolvedSchema::from_metadata(file.metadata()).unwrap();
    let mut out = BTreeMap::new();
    for b in file.build().unwrap() {
        let b = b.unwrap();
        let ids = b.column_by_name("id").unwrap();
        let ids = ids.as_primitive::<arrow_array::types::Int64Type>();
        let mut rows = vec![BTreeMap::new(); b.num_rows()];
        for (field, column) in b.schema().fields().iter().zip(b.columns()) {
            let name = field.name();
            if super::levels::is_own_column(field)
                || matches!(field.data_type(), DataType::Struct(_))
                || name == "geometry" && !exact
            {
                continue;
            }
            let source = names.renames().get(name).unwrap_or(name);
            for (row, value) in rows.iter_mut().zip(shown(column)) {
                let twice = row.insert(source.clone(), value);
                assert_eq!(twice, None, "two columns are {source:?}");
            }
        }
        for (id, row) in ids.values().iter().zip(rows) {
            assert!(out.insert(*id, row).is_none(), "row {id} is stored twice");
        }
    }
    out
}

proptest! {
    // Seven converts a case.
    #![proptest_config(cases(12))]
    #[test]
    fn any_input_and_options_give_one_set_of_levels(
        input in input(1..60),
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
        let source = input.write(dir.path());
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
        let product = |from: &Path, name: &str| {
            let out = dir.path().join(name);
            convert_to_overviews_shape(from, &out, &options, once(Layout::Product))
                .map(|_| out)
                .map_err(|e| e.to_string())
        };
        // Its values pass through under their names, whatever holds them.
        let out = match product(&source.path, "one") {
            Ok(out) => out,
            Err(e) => {
                let edges = |(_, a, b): (&str, _, Option<_>)| {
                    b.is_some_and(|b| (a == Declared::Spherical) != (b == Declared::Spherical))
                };
                let nothing = input.drawable().is_empty() || options.zoom_ceiling.is_some();
                let known = nothing && e.contains("no output rows")
                    || input.second_geometries().any(edges) && e.contains("edges")
                    // 99 of 100 rows reach past the edge of the world.
                    || e.contains("nothing left to tile");
                prop_assert!(known, "{}", e);
                return Ok(());
            }
        };
        let (rows, exact) = (data(&source.whole, source.crs.is_some()), source.crs.is_some());
        let stored = data(&out, exact);
        for (id, row) in &stored {
            prop_assert_eq!(row, &rows[id]);
        }
        let whole = options.zoom_ceiling.is_none_or(|c| c >= max_zoom);
        if whole {
            prop_assert_eq!(stored.keys().copied().collect::<Vec<_>>(), input.drawable());
        }
        let schema = tylertoo_io::open_parquet(std::fs::File::open(&out).unwrap()).unwrap();
        let schema = crate::resolved_schema::ResolvedSchema::from_metadata(schema.metadata()).unwrap();
        let geo = geo_key(&out);
        for (name, says, odd) in input.second_geometries() {
            let renamed = schema.renames().iter().find(|(_, from)| *from == name);
            let got = &geo["columns"][renamed.map_or(name, |(to, _)| to)];
            let want = odd.map_or(says, |_| Declared::Unknown).entry();
            prop_assert_eq!(got.get("crs"), want.get("crs"), "{}: {}", name, geo);
            let says = says.entry();
            prop_assert_eq!(got.get("edges"), says.get("edges"), "{}: {}", name, geo);
        }
        let streams = |kind: &&str| !kind.contains("Point") && *kind != "GeometryCollection";
        let kinds = input.kinds();
        let lines = kinds.iter().any(|kind| kind.contains("Line"));
        let streamed = input.typed
            && !kinds.is_empty()
            && kinds.iter().all(streams)
            && !cluster
            && !(coalesce_lines && lines);
        prop_assert_eq!(last_path_streamed(), Some(streamed));
        let table = with_stream_assign(false, || product(&source.path, "table")).unwrap();
        prop_assert_eq!(last_path_streamed(), Some(false));
        prop_assert!(std::fs::read(&out).unwrap() == std::fs::read(table).unwrap(), "each path");
        let twice = product(&source.path, "two").unwrap();
        prop_assert!(std::fs::read(&out).unwrap() == std::fs::read(twice).unwrap(), "each time");
        check_written(&source, &options, &mut Seen::default());
        // The file is a source like the one it was made from, or none.
        let again = product(&out, "again");
        prop_assert_eq!(again.is_ok(), whole, "{:?}", again);
        if let Ok(again) = again {
            prop_assert_eq!(data(&again, true), data(&out, true));
            let (columns, was) = (geo_key(&again)["columns"].clone(), &geo["columns"]);
            for (name, entry) in was.as_object().unwrap() {
                prop_assert_eq!(columns[name].get("crs"), entry.get("crs"), "{}", name);
                prop_assert_eq!(columns[name].get("edges"), entry.get("edges"), "{}", name);
            }
        }
    }
}

/// The generated inputs reach both assigners, or the properties say nothing
/// of one of them.
#[test]
fn generated_inputs_take_both_assignment_paths() {
    use proptest::strategy::ValueTree;

    let mut runner = proptest::test_runner::TestRunner::deterministic();
    let mut paths = [0; 2];
    for _ in 0..40 {
        let input = input(1..20).new_tree(&mut runner).unwrap().current();
        let dir = tempfile::tempdir().unwrap();
        let source = input.write(dir.path()).path;
        let to = dir.path().join("out");
        if convert_to_overviews_shape(source, to, &zooms(0, 4), once(Layout::Product)).is_ok() {
            paths[usize::from(last_path_streamed().unwrap())] += 1;
        }
    }
    assert!(paths.iter().all(|&n| n >= 5), "table, streamed: {paths:?}");
}
