//! `--property-min-zoom` (#794), end to end.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Arc;

use arrow_array::{ArrayRef, Int64Array, StringArray};
use arrow_schema::{DataType, Field};
use geo::{Geometry, LineString, MultiPoint, Point};
use proptest::prelude::*;
use prost::Message;

use super::cells::{CellBand, CellSystem};
use super::config::ConfigError;
use super::export::{export_pmtiles, ExportOptions, SizeValve};
use super::once_shard_tests::tiles;
use super::pass2_tests::{cases, input, square, zooms};
use super::tiles::{convert_to_pmtiles, TilesInput, TilesOptions, TilesOutcome};
use crate::compression::{decompress, Compression};
use crate::diagnostics::Diagnostic;
use crate::pyramid::{build_pyramid, Band, PyramidOptions};
use crate::vector_tile::tile::Value;
use crate::vector_tile::Tile;

/// Each feature of an archive, by zoom, tile and place: its layer, its
/// properties, its type and its shape.
type Feature = (String, BTreeMap<String, String>, Option<i32>, Vec<u32>);

fn features(path: &Path) -> Vec<(u8, u64, Feature)> {
    features_of(path, |tile| tile)
}

fn features_of(path: &Path, to_mvt: impl Fn(Vec<u8>) -> Vec<u8>) -> Vec<(u8, u64, Feature)> {
    let mut out = Vec::new();
    for (id, tile) in tiles(path) {
        let raw = to_mvt(decompress(&tile, Compression::Gzip).unwrap());
        let (z, ..) = crate::pmtiles_writer::tile_id_to_zxy(id).unwrap();
        for layer in Tile::decode(&raw[..]).unwrap().layers {
            for f in &layer.features {
                let tag = |kv: &[u32]| {
                    let value: &Value = &layer.values[kv[1] as usize];
                    (layer.keys[kv[0] as usize].clone(), format!("{value:?}"))
                };
                let props = f.tags.chunks(2).map(tag).collect();
                let shape = (layer.name.clone(), props, f.r#type, f.geometry.clone());
                out.push((z, id, shape));
            }
        }
    }
    out
}

/// `(zoom, id)` of the features that carry `name`, and of those that do not.
/// A feature says the same in every tile it reaches.
fn carriers(path: &Path, name: &str) -> [BTreeSet<(u8, String)>; 2] {
    let mut out = [BTreeSet::new(), BTreeSet::new()];
    for (z, _, (_, props, ..)) in features(path) {
        out[usize::from(!props.contains_key(name))].insert((z, props["id"].clone()));
    }
    assert!(out[0].is_disjoint(&out[1]), "{out:?}");
    out
}

fn options(min_zoom: u8, max_zoom: u8, rules: &[&str]) -> TilesOptions {
    TilesOptions {
        convert: zooms(min_zoom, max_zoom).verbatim(),
        export: export(rules),
        layer_name: Some("l".into()),
        ..Default::default()
    }
}

fn export(rules: &[&str]) -> ExportOptions {
    let rules = rules.iter().map(|rule| rule.parse().unwrap()).collect();
    ExportOptions::default().with_property_min_zooms(rules)
}

fn build(input: &Path, out: &Path, options: &TilesOptions) -> Vec<Diagnostic> {
    match convert_to_pmtiles(&TilesInput::Path(input.into()), out, options).unwrap() {
        TilesOutcome::Converted(report) => report.export.diagnostics,
        other => panic!("{other:?}"),
    }
}

/// `(rule zoom, last zoom)` of each warning that the archive, or a band, ends
/// before a rule's zoom.
fn warned(diagnostics: &[Diagnostic]) -> Vec<(u8, u8)> {
    (diagnostics.iter())
        .filter_map(|d| match d {
            Diagnostic::PropertyMinZoomPastTop { zoom, top, .. } => Some((*zoom, *top)),
            Diagnostic::PropertyMinZoomPastBand { zoom, end, .. } => Some((*zoom, *end)),
            _ => None,
        })
        .collect()
}

fn write(path: &Path, geoms: Vec<Geometry<f64>>) {
    let geoms: Vec<_> = geoms.into_iter().map(Some).collect();
    let names: ArrayRef = Arc::new(StringArray::from(vec!["a name"; geoms.len()]));
    super::testutil::write_input_with_column(path, &geoms, "name", names, None);
}

/// A pixel of zoom 12, in degrees of longitude.
const PX: f64 = 360.0 / 256.0 / 4096.0;

/// The issue's own example: names on large features at z13, on all at z14.
#[test]
fn a_property_waits_for_its_zoom_or_its_size() {
    let dir = tempfile::tempdir().unwrap();
    let at = |name: &str| dir.path().join(name);
    let (x, y) = (10.0, 0.01);
    let spread = [(x, y), (x + 100.0 * PX, y)].map(Point::from);
    write(
        &at("in"),
        vec![
            // Diagonals of 14 and 7 pixels at z12, so 28 and 14 at z13.
            square(x, y, 5.0 * PX).into(),
            square(x, y, 2.5 * PX).into(),
            // Larger than a tile, so in several.
            LineString::from(vec![(x, y), (x + 600.0 * PX, y)]).into(),
            Point::new(x, y).into(),
            MultiPoint::from(spread.to_vec()).into(),
        ],
    );
    let warnings = build(&at("in"), &at("out"), &options(12, 14, &["name:14:24px"]));
    assert!(warned(&warnings).is_empty());
    let [with, without] = carriers(&at("out"), "name");
    let ids = |of: &BTreeSet<(u8, String)>, zoom| -> Vec<i64> {
        let ids = of.iter().filter(|(z, _)| *z == zoom);
        let id = |id: &str| -> i64 {
            let digits: String = id.chars().filter(char::is_ascii_digit).collect();
            digits[digits.len() - 1..].parse().unwrap()
        };
        let mut ids: Vec<_> = ids.map(|(_, s)| id(s)).collect();
        ids.sort_unstable();
        ids
    };
    assert_eq!(
        (ids(&with, 12), ids(&without, 12)),
        (vec![2, 4], vec![0, 1, 3])
    );
    assert_eq!(
        (ids(&with, 13), ids(&without, 13)),
        (vec![0, 2, 4], vec![1, 3])
    );
    assert_eq!(
        (ids(&with, 14), ids(&without, 14)),
        (vec![0, 1, 2, 3, 4], vec![])
    );

    // Of a rule with no size, no feature is large enough.
    build(&at("in"), &at("out"), &options(12, 14, &["name:13"]));
    let [with, without] = carriers(&at("out"), "name");
    assert!(with.iter().all(|(z, _)| *z >= 13) && without.iter().all(|(z, _)| *z == 12));

    // The finest zoom has every property, and the run says so.
    let warnings = build(&at("in"), &at("out"), &options(12, 13, &["name:15"]));
    assert_eq!(warned(&warnings), [(15, 13)]);
    let [with, without] = carriers(&at("out"), "name");
    assert!(with.iter().all(|(z, _)| *z == 13) && without.iter().all(|(z, _)| *z == 12));
}

/// The size is that of the shape drawn: two lines joined into one, and the
/// square that stands in for a polygon too small to draw.
#[test]
fn a_size_is_that_of_the_drawn_shape() {
    let dir = tempfile::tempdir().unwrap();
    let at = |name: &str| dir.path().join(name);
    let (x, y) = (10.0, 0.01);
    let line = |i: u32| {
        let from = x + 20.0 * PX * f64::from(i);
        LineString::from(vec![(from, y), (from + 20.0 * PX, y)]).into()
    };
    // Whether the features of z12 carry the name.
    let named = |rule: &str, join: bool| -> BTreeSet<bool> {
        let mut options = options(12, 13, &[rule]);
        options.convert = zooms(12, 13);
        options.convert.coalesce_lines = join;
        build(&at("in"), &at("out"), &options);
        let coarse = features(&at("out")).into_iter().filter(|(z, ..)| *z == 12);
        let named = coarse.map(|(_, _, (_, props, ..))| props.contains_key("name"));
        named.collect()
    };
    write(&at("in"), (0..2).map(line).collect());
    assert_eq!(named("name:13:30px", false), [false].into());
    assert_eq!(named("name:13:30px", true), [true].into());

    // A tenth of a pixel wide, drawn a quarter wide: a diagonal of 0.35.
    let tiny = |i: u32| {
        let (i, j) = (f64::from(i % 20), f64::from(i / 20));
        square(x + i * 0.2 * PX, y + j * 0.2 * PX, 0.05 * PX).into()
    };
    write(&at("in"), (0..400).map(tiny).collect());
    assert_eq!(named("name:13:0.3px", false), [true].into());
    assert_eq!(named("name:13:0.4px", false), [false].into());
}

proptest! {
    // Two builds a case.
    #![proptest_config(cases(12))]
    /// A rule takes one property away and changes nothing else.
    #[test]
    fn a_rule_changes_no_feature_but_its_property(
        input in input(1..40),
        (zoom, px) in (0u8..7, proptest::option::of(1u32..200)),
        coalesce_lines in any::<bool>(),
    ) {
        let dir = tempfile::tempdir().unwrap();
        let at = |name: &str| dir.path().join(name);
        let input = input.write(dir.path()).path;
        let mut options = options(0, 5, &[]);
        options.convert = zooms(0, 5);
        options.convert.coalesce_lines = coalesce_lines;
        options.export.tile_size_limit = None;
        options.export.compressed_tile_size_limit = None;
        let plain = convert_to_pmtiles(&TilesInput::Path(input.clone()), &at("plain"), &options);
        prop_assume!(plain.is_ok());
        let size = px.map_or(String::new(), |px| format!(":{px}px"));
        let rule = format!("height:{zoom}{size}");
        options.export.property_min_zooms = vec![rule.parse().unwrap()];
        build(&input, &at("ruled"), &options);
        let (plain, ruled) = (features(&at("plain")), features(&at("ruled")));
        prop_assert_eq!(plain.len(), ruled.len());
        for ((z, tile, mut want), (_, at, got)) in plain.into_iter().zip(ruled) {
            if !got.1.contains_key("height") {
                let had = want.1.remove("height").is_some();
                prop_assert!(!had || z < zoom.min(5), "missing at z{}", z);
            } else if px.is_none() {
                prop_assert!(z >= zoom.min(5), "present at z{}", z);
            }
            prop_assert_eq!((tile, want), (at, got));
        }
    }
}

/// MLT stores a property by column, so one that no feature of a tile has is
/// the case to check: withheld by a rule, or null in the source.
#[cfg(feature = "mlt")]
#[test]
fn mlt_carries_what_mvt_does() {
    use crate::tile_format::{mlt_to_mvt, TileFormat};

    let dir = tempfile::tempdir().unwrap();
    let at = |name: &str| dir.path().join(name);
    // Tiles apart: one of small features with no `code`, one with a large one.
    // The large one is in the middle of a z14 tile, so in one tile a zoom.
    let sides = [(10.0, 2.5), (10.01, 2.5), (20.0, 2.5), (20.0061, 20.0)];
    let geoms = sides.map(|(x, half)| Some(square(x, 0.05493, half * PX).into()));
    let codes = Int64Array::from(vec![None, None, Some(1 << 40), Some(7)]);
    super::testutil::write_input_columns(
        &at("in"),
        &geoms,
        false,
        vec![
            (
                Field::new("name", DataType::Utf8, true),
                Arc::new(StringArray::from(vec!["a", "b", "c", "d"])) as ArrayRef,
            ),
            (Field::new("code", DataType::Int64, true), Arc::new(codes)),
        ],
    );
    let run = |format| {
        let mut options = options(12, 14, &["name:13", "code:14:24px"]);
        options.export.tile_format = format;
        build(&at("in"), &at("out"), &options);
        let held = |(z, tile, (layer, props, kind, shape)): (u8, u64, Feature)| {
            let names: Vec<_> = props.into_keys().collect();
            (z, tile, layer, names, kind, shape)
        };
        let mvt = |tile: Vec<u8>| match format {
            TileFormat::Mlt => mlt_to_mvt(&tile).unwrap(),
            TileFormat::Mvt => tile,
        };
        let features = features_of(&at("out"), mvt).into_iter();
        features.map(held).collect::<Vec<_>>()
    };
    let mlt = run(TileFormat::Mlt);
    assert_eq!(mlt, run(TileFormat::Mvt));
    let names = |zoom| -> Vec<_> {
        let of = mlt.iter().filter(|f| f.0 == zoom);
        let mut names: Vec<_> = of.map(|f| f.3.join(" ")).collect();
        names.sort_unstable();
        names
    };
    assert_eq!(names(12), ["code id", "id", "id", "id"]);
    assert_eq!(names(13), ["code id name", "id name", "id name", "id name"]);
    assert_eq!(
        names(14),
        ["code id name", "code id name", "id name", "id name"]
    );
}

/// The valve prices a tile by the properties it will carry there: a rule and
/// an exclusion give the same tiles below the rule's zoom.
#[test]
fn a_size_limit_counts_only_what_a_zoom_carries() {
    let dir = tempfile::tempdir().unwrap();
    let at = |name: &str| dir.path().join(name);
    let geoms: Vec<_> = (0..3_000)
        .map(|i| {
            let (x, y) = (f64::from(i % 60), f64::from(i / 60));
            Some(Point::new(x * 0.4 + 5.0, y * 0.4 + 5.0).into())
        })
        .collect();
    let long: ArrayRef = Arc::new(StringArray::from_iter_values(
        (0..geoms.len()).map(|i| format!("{i:0>200}")),
    ));
    super::testutil::write_input_with_column(&at("in"), &geoms, "name", long, None);
    let run = |name: &str, rules: &[&str], exclude: &[&str]| {
        let mut options = options(3, 6, rules);
        options.convert.properties.exclude = exclude.iter().map(ToString::to_string).collect();
        options.export.tile_size_limit = Some(60_000);
        options.export.size_valve = SizeValve::Drop;
        options.export.compressed_tile_size_limit = None;
        build(&at("in"), &at(name), &options);
        let below = |id: &u64| crate::pmtiles_writer::tile_id_to_zxy(*id).unwrap().0 < 6;
        let mut tiles = tiles(&at(name));
        tiles.retain(|id, _| below(id));
        tiles
    };
    let (ruled, without) = (
        run("ruled", &["name:6"], &[]),
        run("without", &[], &["name"]),
    );
    assert!(ruled == without, "the tiles differ");
    assert!(ruled != run("with", &[], &[]));
}

/// Each cell zoom is a file of its own, but only the archive's finest zoom
/// has every property.
#[test]
fn cell_zooms_follow_the_rules() {
    let dir = tempfile::tempdir().unwrap();
    let at = |name: &str| dir.path().join(name);
    let point = |i| Point::new(f64::from(i) * 0.5, 1.0).into();
    write(&at("in"), (0..40).map(point).collect());
    let zooms_with = |name: &str, property: &str| -> [BTreeSet<u8>; 2] {
        let mut out = [BTreeSet::new(), BTreeSet::new()];
        for (z, _, (_, props, ..)) in features(&at(name)) {
            let held = props.contains_key(property);
            out[usize::from(!held)].insert(z);
        }
        out
    };
    let mut options = options(3, 4, &["point_count:2", "name:9"]);
    options.cell_bands = vec![CellBand::new(0, 2, CellSystem::Grid)];
    assert_eq!(warned(&build(&at("in"), &at("out"), &options)), [(9, 4)]);
    let set = |zooms: &[u8]| zooms.iter().copied().collect::<BTreeSet<_>>();
    assert_eq!(
        zooms_with("out", "point_count"),
        [set(&[2]), set(&[0, 1, 3, 4])]
    );
    assert_eq!(zooms_with("out", "name"), [set(&[4]), set(&[0, 1, 2, 3])]);

    // Features below the cells never have the name; cells do not hold it.
    let mut under = options.clone();
    under.convert.levels = zooms(0, 2).levels;
    under.cell_bands = vec![CellBand::new(3, 4, CellSystem::Grid)];
    assert_eq!(warned(&build(&at("in"), &at("out"), &under)), [(9, 2)]);
    assert_eq!(zooms_with("out", "name")[0], set(&[]));

    let bands = [
        Band::new(at("in"), "l", 0, 2).with_cells(CellSystem::Grid),
        Band::new(at("in"), "other", 0, 4),
    ];
    let pyramid = |bands: &[Band], rule| {
        let options = PyramidOptions {
            export: export(&[rule]),
            work_dir: Some(dir.path().into()),
            ..Default::default()
        };
        build_pyramid(bands, &at("cells"), &options)
    };
    pyramid(&bands, "point_count:2").unwrap();
    assert_eq!(
        zooms_with("cells", "point_count"),
        [set(&[2]), set(&[0, 1, 2, 3, 4])]
    );
    pyramid(&bands[..1], "point_count:2").unwrap();
    assert_eq!(
        zooms_with("cells", "point_count"),
        [set(&[2]), set(&[0, 1])]
    );

    let under = [
        Band::new(at("in"), "l", 0, 1),
        Band::new(at("in"), "l", 2, 2),
        Band::new(at("in"), "l", 3, 4).with_cells(CellSystem::Grid),
    ];
    let warnings = pyramid(&under, "name:9").unwrap().diagnostics;
    assert_eq!(warned(&warnings), [(9, 2)]);

    // A pre-tiled band is copied, and says so if a rule would change it.
    build(&at("in"), &at("tiled"), &self::options(3, 4, &[]));
    let tiled = [bands[1].clone(), Band::new(at("tiled"), "l", 3, 4)];
    let kept = |rule| {
        let said = pyramid(&tiled, rule).unwrap().diagnostics;
        let kept = |d: &&Diagnostic| matches!(d, Diagnostic::PropertyMinZoomNotApplied { .. });
        said.iter().filter(kept).count()
    };
    assert_eq!((kept("name:4"), kept("name:3")), (1, 0));

    // It continues a property only if it has it.
    let mut nameless = self::options(3, 4, &[]);
    nameless.convert.properties.exclude = vec!["name".into()];
    build(&at("in"), &at("nameless"), &nameless);
    let then = |name: &str| {
        let bands = [
            Band::new(at("in"), "l", 0, 2),
            Band::new(at(name), "l", 3, 4),
        ];
        warned(&pyramid(&bands, "name:9").unwrap().diagnostics)
    };
    assert!(then("tiled").is_empty());
    assert_eq!(then("nameless"), [(9, 2)]);

    // Only the data says which counts there are.
    let counted = |bands: &[Band], rule| {
        let options = PyramidOptions {
            cluster_categories: Some("name".into()),
            export: export(&[rule]),
            work_dir: Some(dir.path().into()),
            ..Default::default()
        };
        build_pyramid(bands, &at("cells"), &options)
    };
    counted(&bands, "name:a name:2").unwrap();
    let count = zooms_with("cells", "name:a name");
    assert_eq!(count, [set(&[2]), set(&[0, 1, 2, 3, 4])]);
    for bands in [
        &bands[..],
        &bands[..1],
        &[bands[1].clone(), bands[0].clone()],
    ] {
        let refused = counted(bands, "name:XX:2").unwrap_err().to_string();
        assert!(
            refused.contains("--property-min-zoom \"name:XX\""),
            "{refused}"
        );
    }

    // One band with the property is enough.
    let plain = [Some(Point::new(1.0, 1.0).into())];
    super::testutil::write_input(&at("plain"), &plain, false, None);
    let two = [
        Band::new(at("plain"), "l", 0, 2),
        Band::new(at("in"), "other", 3, 4),
    ];
    pyramid(&two, "name:4").unwrap();
    assert_eq!(zooms_with("cells", "name"), [set(&[4]), set(&[0, 1, 2, 3])]);
    let refused = pyramid(&two, "nmae:4").unwrap_err().to_string();
    assert!(refused.contains("\"nmae\""), "{refused}");
}

/// A pyramid ends where its finest band does, and the tile that two bands
/// share is fitted again under the rules it was built with.
#[test]
fn a_bands_last_zoom_is_not_the_pyramids() {
    let dir = tempfile::tempdir().unwrap();
    let at = |name: &str| dir.path().join(name);
    let squares = |x: f64| {
        let square = move |i| square(x + f64::from(i % 20), f64::from(i / 20), 0.4).into();
        (0..400).map(square).collect()
    };
    write(&at("a"), squares(10.0));
    write(&at("b"), squares(40.0));
    let bands = [Band::new(at("a"), "a", 1, 2), Band::new(at("b"), "b", 1, 3)];
    let run = |rule, limit| {
        let options = PyramidOptions {
            export: ExportOptions {
                tile_size_limit: limit,
                compressed_tile_size_limit: None,
                ..export(&[rule])
            },
            work_dir: Some(dir.path().into()),
            ..Default::default()
        };
        build_pyramid(&bands, &at("out"), &options).unwrap()
    };
    let named = || -> Vec<(u8, String, bool)> {
        let every = features(&at("out")).into_iter();
        let named = every.map(|(z, _, (layer, props, ..))| (z, layer, props.contains_key("name")));
        named.collect::<BTreeSet<_>>().into_iter().collect()
    };
    let want = [
        (1, "a", false),
        (1, "b", false),
        (2, "a", false),
        (2, "b", false),
        (3, "b", true),
    ]
    .map(|(z, layer, held)| (z, layer.to_string(), held));
    assert_eq!(warned(&run("name:9", None).diagnostics), [(9, 2), (9, 3)]);
    let whole = features(&at("out")).len();
    assert_eq!(named(), want);
    run("name:9", Some(6_000));
    assert!(
        features(&at("out")).len() < whole,
        "no tile was over the limit"
    );
    assert_eq!(named(), want);

    // Said of a layer that ends first, too: it never has every name.
    assert_eq!(warned(&run("name:3", None).diagnostics), [(3, 2)]);
    assert!(warned(&run("name:2", None).diagnostics).is_empty());
}

/// Clients draw a tile that stops early at every zoom below it.
#[test]
fn a_tile_that_stops_early_has_every_property() {
    let dir = tempfile::tempdir().unwrap();
    let at = |name: &str| dir.path().join(name);
    let mut geoms: Vec<Geometry<f64>> = (0..2_500)
        .map(|i| {
            Point::new(
                10.0 + f64::from(i % 50) * 1e-4,
                45.0 + f64::from(i / 50) * 1e-4,
            )
        })
        .map(Geometry::from)
        .collect();
    geoms.push(Point::new(-70.0, -30.0).into());
    write(&at("in"), geoms);
    let mut options = options(0, 10, &["name:10"]);
    options.export.variable_depth = true;
    options.export.tile_size_limit = Some(20_000);
    options.export.compressed_tile_size_limit = None;
    build(&at("in"), &at("out"), &options);
    let mut stopped = 0;
    for (z, tile, (_, props, ..)) in features(&at("out")) {
        let (_, x, _) = crate::pmtiles_writer::tile_id_to_zxy(tile).unwrap();
        let alone = z > 0 && x < 1 << (z - 1);
        stopped += usize::from(alone && z < 10);
        assert_eq!(props.contains_key("name"), alone || z == 10, "z{z}");
    }
    assert_eq!(stopped, 1);
}

#[test]
fn a_rule_that_cannot_apply_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let at = |name: &str| dir.path().join(name);
    let geoms = [Some(Point::new(1.0, 1.0).into())];
    let column = |name, data_type, array| (Field::new(name, data_type, true), array);
    super::testutil::write_input_columns(
        &at("in"),
        &geoms,
        false,
        vec![
            column(
                "name",
                DataType::Utf8,
                Arc::new(StringArray::from(vec!["a"])) as ArrayRef,
            ),
            column(
                "ns:14",
                DataType::Int64,
                Arc::new(Int64Array::from(vec![1])),
            ),
        ],
    );
    let refused = |rules: &[&str], change: &dyn Fn(&mut TilesOptions)| {
        let mut options = options(0, 2, rules);
        change(&mut options);
        let input = TilesInput::Path(at("in"));
        let refused = convert_to_pmtiles(&input, &at("out"), &options);
        refused.unwrap_err().to_string()
    };
    let none = |_: &mut TilesOptions| {};
    for (said, part) in [
        (refused(&["nmae:3"], &none), "\"nmae\""),
        (refused(&["name:14:16"], &none), "name:14:32px"),
        (refused(&[" name :1"], &none), "\" name \""),
        (refused(&["name:3", "name:4:9px"], &none), "two rules"),
        (
            refused(&["id:3"], &|o| o.export.feature_id = Some("id".into())),
            "--feature-id",
        ),
        (
            refused(&["name:3"], &|o| {
                o.export.feature_order = "name".parse().unwrap()
            }),
            "--feature-order",
        ),
        (
            refused(&["name:3"], &|o| {
                o.convert.properties.exclude = vec!["name".into()]
            }),
            "excluded",
        ),
    ] {
        assert!(
            said.contains(part) && said.contains("--property-min-zoom"),
            "{said}"
        );
    }
    // A name may hold colons.
    build(&at("in"), &at("out"), &options(0, 2, &["ns:14:2"]));
    let [with, without] = carriers(&at("out"), "ns:14");
    assert_eq!((with.len(), without.len()), (1, 2));

    let twice = export(&["name:3", "name:4"]);
    let refused = export_pmtiles(at("in"), at("out"), &twice).unwrap_err();
    assert!(
        matches!(
            refused,
            super::export::ExportError::Config(ConfigError::InvalidSpec { .. })
        ),
        "{refused:?}"
    );
}

proptest! {
    /// The size is measured before `max_zoom_simplify_factor` simplifies a
    /// band's last zoom, which draws the feature at most 0.71 pixels times
    /// the factor smaller, and never larger.
    #[test]
    fn simplifying_a_bands_last_zoom_hardly_changes_a_size(
        points in proptest::collection::vec((0.0..4.0f64, 0.0..4.0f64), 4..40),
        ring in any::<bool>(),
        factor in 0.05..8.0f64,
    ) {
        // In pixels, of which a GSD is a quarter.
        let tol = factor * 0.25;
        // Each side of a square bulges by just under the tolerance.
        let worst = [(0., 0.), (400., -0.99), (800., 0.), (800.99, 400.), (800., 800.),
            (400., 800.99), (0., 800.), (-0.99, 400.), (0., 10.)]
            .map(|(x, y): (f64, f64)| (x * tol, y * tol));
        let size = |geom: &Geometry<f64>| {
            let rect = geo::BoundingRect::bounding_rect(geom).unwrap();
            rect.width().hypot(rect.height())
        };
        let shape = |points: Vec<(f64, f64)>| -> Geometry<f64> {
            if ring { geo::Polygon::new(points.into(), vec![]).into() } else { LineString::from(points).into() }
        };
        let run = crate::diagnostics::Diagnostics::default();
        let less = |geom: Geometry<f64>| {
            let drawn = super::simplify::simplify_vertices_only(&geom, tol, None, &run).unwrap();
            (size(&geom) - size(&drawn)) / factor
        };
        let lost = less(shape(points));
        prop_assert!((-1e-9..0.708).contains(&lost), "{lost}");
        let lost = less(LineString::from(worst.to_vec()).into());
        prop_assert!((0.69..0.708).contains(&lost), "{lost}");
    }
}
