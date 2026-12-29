//! `--cluster` counts every point in the tiles too, whatever the size valve
//! drops (#992).

use proptest::prelude::*;

use super::*;
use crate::overview::cluster::{AccumulateOp, AccumulateSpec};
use crate::overview::convert::{convert_to_overviews, ConvertOptions, LevelPlan};
use crate::overview::testutil;
use crate::vector_tile::tile::{GeomType, Value};

const MAX_ZOOM: u8 = 3;

/// Longitude, latitude and `total`.
type Point = (f64, f64, i64);
/// Longitude, latitude and size.
type Square = (f64, f64, f64);

/// What the points of one zoom say they stand for, but for buffer copies.
#[derive(Debug, Default, Clone, PartialEq)]
struct Said {
    count: i64,
    sum: i64,
    min: Option<i64>,
    max: Option<i64>,
    /// Of `mean * point_count`.
    weighted: f64,
    a: i64,
    b: i64,
}

/// The source: a point's place, and its value; `v % 3 == 0` is category `a`.
fn source(points: &[Point]) -> Said {
    let v = || points.iter().map(|p| p.2);
    let a = v().filter(|v| v % 3 == 0).count() as i64;
    Said {
        count: points.len() as i64,
        sum: v().sum(),
        min: v().min(),
        max: v().max(),
        weighted: v().sum::<i64>() as f64,
        a,
        b: points.len() as i64 - a,
    }
}

fn number(v: &Value) -> f64 {
    let text = v.string_value.as_ref().map(|s| s.parse().unwrap());
    let whole = v.int_value.or(v.sint_value).map(|n| n as f64);
    text.or(whole)
        .or(v.uint_value.map(|n| n as f64))
        .or(v.double_value)
        .or(v.float_value.map(f64::from))
        .unwrap()
}

/// Whether the source point `id` lies in tile `(z, x, y)`, if `rounded` to a
/// unit of its full grid.
fn lies_in(points: &[Point], id: f64, (z, x, y): (u8, u32, u32), rounded: bool) -> bool {
    let (lng, lat, _) = points[id as usize];
    let units = 4096.0 * f64::from(1u32 << z);
    let north = lat.to_radians().tan().asinh() / std::f64::consts::PI;
    let (at_x, at_y) = ((lng / 360.0 + 0.5) * units, (0.5 - north / 2.0) * units);
    let tile = |v: f64| ((v + if rounded { 0.5 } else { 0.0 }).floor() as i64).div_euclid(4096);
    (tile(at_x), tile(at_y)) == (i64::from(x), i64::from(y))
}

/// Each tile of the archive, as MVT.
fn raw_tiles(path: &Path) -> Vec<(TileCoord, Vec<u8>)> {
    let index = crate::archive_index::ArchiveIndex::open(path).unwrap();
    let tiles = index.tiles().map(|tile| {
        let tile = tile.unwrap();
        let gz = index.read_range(tile.range).unwrap();
        let most = crate::compression::MAX_TILE_BYTES;
        let raw = crate::compression::decompress_capped(&gz, Compression::Gzip, most).unwrap();
        let raw = match index.header().tile_type {
            crate::pmtiles_writer::TileType::Mlt => crate::tile_format::mlt_to_mvt(&raw).unwrap(),
            _ => raw,
        };
        (TileCoord::new(tile.x, tile.y, tile.z), raw)
    });
    tiles.collect()
}

/// What each zoom's tiles say, by layer, read back from the archive, of the
/// features that are `points` in the source.
fn said(path: &Path, points: &[Point], buffered: bool) -> BTreeMap<(u8, String), Said> {
    let mut out: BTreeMap<(u8, String), Said> = BTreeMap::new();
    for (tile, raw) in raw_tiles(path) {
        for layer in decode_tile(&raw).layers {
            let total = out.entry((tile.z, layer.name.clone())).or_default();
            let inside = 0..layer.extent.unwrap_or(4096) as i32;
            for f in layer
                .features
                .iter()
                .filter(|f| f.r#type() == GeomType::Point)
            {
                let get = |name: &str| {
                    let mut tags = f.tags.chunks(2);
                    let tag = tags.find(|t| layer.keys[t[0] as usize] == name);
                    tag.map(|t| number(&layer.values[t[1] as usize]))
                };
                let Some(id) = get("point") else {
                    continue;
                };
                let own = match layer.extent.unwrap_or(4096) {
                    4096 if buffered => (crate::mvt::parts(&f.geometry).iter().flatten())
                        .any(|(x, y)| inside.contains(x) && inside.contains(y)),
                    // A coarser grid can round it onto the tile's edge, and
                    // without a buffer it is in no other tile then.
                    _ => lies_in(points, id, (tile.z, tile.x, tile.y), buffered),
                };
                if !own {
                    continue;
                }
                let whole = |name: &str| get(name).map_or(0, |v| v as i64);
                total.count += whole("point_count");
                total.sum += whole("total");
                total.a += whole("kind:a");
                total.b += whole("kind:b");
                total.weighted += get("avg").unwrap() * get("point_count").unwrap();
                let (low, high) = (get("low").unwrap() as i64, get("high").unwrap() as i64);
                total.min = Some(total.min.map_or(low, |v| v.min(low)));
                total.max = Some(total.max.map_or(high, |v| v.max(high)));
            }
        }
    }
    out
}

/// Points first, then squares of `size` degrees, which `v` says nothing of.
fn write_source(path: &Path, points: &[Point], squares: &[Square]) {
    let mut geoms: Vec<Option<Geometry<f64>>> = Vec::new();
    // Mixed, so that no kind has one run of rows.
    let mut values: Vec<Option<i64>> = Vec::new();
    let every = points.len() / (squares.len() + 1) + 1;
    let mut squares = squares.iter();
    for (i, &(x, y, v)) in points.iter().enumerate() {
        if i % every == 0 {
            if let Some(&(x, y, size)) = squares.next() {
                let square = geo::Rect::new((x, y), (x + size, y + size)).to_polygon();
                geoms.push(Some(square.into()));
                values.push(None);
            }
        }
        geoms.push(Some(geo::Point::new(x, y).into()));
        values.push(Some(v));
    }
    let ints = || Arc::new(arrow_array::Int64Array::from(values.clone())) as Arc<dyn Array>;
    let mut next = 0i64..;
    let ids = values.iter().map(|v| v.and_then(|_| next.next()));
    let ids: arrow_array::Int64Array = ids.collect();
    let doubles = values.iter().map(|v| v.map(|v| v as f64));
    let doubles: arrow_array::Float64Array = doubles.collect();
    let kinds = values
        .iter()
        .map(|v| v.map(|v| if v % 3 == 0 { "a" } else { "b" }));
    let kinds: arrow_array::StringArray = kinds.collect();
    let int = |name: &str| {
        (
            arrow_schema::Field::new(name, DataType::Int64, true),
            ints(),
        )
    };
    testutil::write_input_columns(
        path,
        &geoms,
        false,
        vec![
            (
                arrow_schema::Field::new("point", DataType::Int64, true),
                Arc::new(ids),
            ),
            int("total"),
            int("low"),
            int("high"),
            (
                arrow_schema::Field::new("avg", DataType::Float64, true),
                Arc::new(doubles),
            ),
            (
                arrow_schema::Field::new("kind", DataType::Utf8, true),
                Arc::new(kinds),
            ),
        ],
    );
}

fn clustered() -> ConvertOptions {
    ConvertOptions {
        cluster: true,
        accumulate: [
            ("total", AccumulateOp::Sum),
            ("low", AccumulateOp::Min),
            ("high", AccumulateOp::Max),
            ("avg", AccumulateOp::Mean),
        ]
        .map(|(column, op)| AccumulateSpec::new(column, op))
        .into(),
        cluster_categories: Some("kind".into()),
        levels: LevelPlan::ZoomRange {
            min_zoom: 0,
            max_zoom: MAX_ZOOM,
        },
        ..ConvertOptions::default()
    }
}

/// What the tiles of `points` and `squares` say, by zoom, and how many
/// features the valve dropped.
fn tiled(
    (points, squares): (&[Point], &[Square]),
    convert: &ConvertOptions,
    export: &ExportOptions,
) -> (BTreeMap<u8, Said>, usize) {
    let dir = tempfile::tempdir().unwrap();
    let [src, ov, out] = ["src.parquet", "ov.parquet", "out.pmtiles"].map(|f| dir.path().join(f));
    write_source(&src, points, squares);
    convert_to_overviews(&src, &ov, convert).unwrap();
    let report = export_pmtiles(&ov, &out, export).unwrap();
    let said = said(&out, points, export.tile_buffer > 0)
        .into_iter()
        .map(|((z, _), s)| (z, s))
        .collect();
    (
        said,
        report.zooms.iter().map(|z| z.valve_dropped_features).sum(),
    )
}

fn assert_said(said: &BTreeMap<u8, Said>, want: &Said) {
    assert_eq!(said.len(), usize::from(MAX_ZOOM) + 1);
    for (z, got) in said {
        let near = (got.weighted - want.weighted).abs() <= 1e-6 * want.weighted.abs().max(1.0);
        assert!(near, "z{z}: {got:?}, not {want:?}");
        let weighted = want.weighted;
        assert_eq!(
            &Said {
                weighted,
                ..got.clone()
            },
            want,
            "z{z}"
        );
    }
}

fn capped(bytes: usize) -> ExportOptions {
    ExportOptions {
        tile_size_limit: Some(bytes),
        compressed_tile_size_limit: None,
        ..ExportOptions::default()
    }
}

#[test]
fn capped_cluster_counts_with_an_invisible_first_member() {
    let tb = tile_box(TileCoord::new(512, 511, 10));
    let hidden = geo::Polygon::new(
        LineString::from(vec![
            (0.05, 0.1),
            (0.25, 0.1),
            (0.25, 0.100_001),
            (0.05, 0.1),
        ]),
        vec![],
    );
    let members = [
        Geometry::from(hidden),
        geo::Point::new(0.05, 0.2).into(),
        geo::Point::new(0.1, 0.2).into(),
    ]
    .into_iter()
    .enumerate()
    .map(|(seq, geometry)| {
        let geom = placed(&geometry);
        let props = if seq == 0 {
            vec![]
        } else {
            vec![(Arc::from("point_count"), PropertyValue::Int(1))]
        };
        Member {
            key: tile_key(512, 511, 10),
            seq: seq as u64,
            rank: point_rank(seq as u64),
            bbox: GapBox::of(&geom),
            geom,
            props: SharedProps::new(props),
            id: None,
            layer: 0,
        }
    })
    .collect::<Vec<_>>();
    let columns = ClusterColumns {
        count: "point_count".into(),
        aggregates: vec![("point_count".into(), AccumulateOp::Sum)],
    };
    let opts = capped(1);
    let mut encoding = TileEncoding::single(&opts);
    encoding.counted = Some(&columns);
    let diagnostics = crate::diagnostics::Diagnostics::silent();
    assert_eq!(order_to_drop(&members)[0], 0);
    assert!(!members[0].encode(&tb, opts.extent, &diagnostics).shows());
    let tile = drop_to_fit(&test_gzip_cache(), &members, &tb, &encoding, &diagnostics);
    assert_eq!(tile.features, 1);
    assert_eq!(tile.valve.over_limit, 1);
    assert!(tile.valve.passes <= valve::MAX_DROP_PASSES);
    let decoded = crate::vector_tile::Tile::decode(tile.data.as_slice()).unwrap();
    let layer = &decoded.layers[0];
    let tags = &layer.features[0].tags;
    assert_eq!(layer.keys[tags[0] as usize], "point_count");
    assert_eq!(number(&layer.values[tags[1] as usize]), 2.0);
}

/// `n` points around a few places, some of them on tile edges.
fn towns(n: usize) -> Vec<Point> {
    let place = |i: usize| [(0.0, 0.0), (45.0, 40.0), (-120.0, -30.0)][i % 3];
    let spread = |i: usize, k: usize| ((i * k) % 97) as f64 / 97.0 * 8.0 - 4.0;
    (0..n)
        .map(|i| {
            let (x, y) = place(i);
            (x + spread(i, 31), y + spread(i, 57), (i % 41) as i64 - 5)
        })
        .collect()
}

#[test]
fn dropped_points_stay_counted() {
    let points = towns(3000);
    let mut dropped = 0;
    for squares in [&[][..], &[(1.0, 1.0, 20.0), (46.0, 41.0, 0.001)]] {
        for limit in [600, 4000] {
            let (said, n) = tiled((&points, squares), &clustered(), &capped(limit));
            assert_said(&said, &source(&points));
            dropped += n;
        }
    }
    assert!(dropped > 0);
}

/// One polygon too large for its tile, whatever else goes.
#[test]
fn a_tile_that_never_fits_keeps_a_point() {
    let points = towns(300);
    let (said, _) = tiled((&points, &[(-20.0, -20.0, 60.0)]), &clustered(), &capped(1));
    assert_said(&said, &source(&points));
}

/// #992: without thinning the density budget still leaves points out.
#[test]
fn points_stay_counted_without_thinning() {
    let points = towns(3000);
    let mut convert = clustered();
    convert.assign.point_thinning = 0.0;
    let (said, _) = tiled((&points, &[]), &convert, &capped(4000));
    assert_said(&said, &source(&points));
}

#[test]
fn text_counts_stay_text_and_add_up() {
    let points = towns(3000);
    let names = [
        "point_count",
        "total",
        "low",
        "high",
        "avg",
        "kind:a",
        "kind:b",
    ];
    let export = ExportOptions {
        string_properties: names.map(String::from).into(),
        ..capped(4000)
    };
    let (said, dropped) = tiled((&points, &[]), &clustered(), &export);
    assert!(dropped > 0);
    assert_said(&said, &source(&points));
}

#[test]
fn mlt_tiles_count_every_point() {
    let points = towns(3000);
    let export = ExportOptions {
        tile_format: TileFormat::Mlt,
        ..capped(4000)
    };
    let (said, dropped) = tiled((&points, &[]), &clustered(), &export);
    assert!(dropped > 0);
    assert_said(&said, &source(&points));
}

/// A square drawn as a point counts as the one it is drawn as: what its zoom
/// says does not depend on the limit.
#[test]
fn polygons_drawn_as_points_stay_counted() {
    let points = towns(1500);
    let squares: Vec<_> = points.iter().map(|p| (p.0, p.1, 1e-3)).collect();
    let mut convert = clustered();
    convert.simplify.collapse = crate::overview::simplify::CollapseMode::Point;
    convert.density.enabled = false;
    convert.assign.polygon_visibility = 0.0;
    let dir = tempfile::tempdir().unwrap();
    let [src, ov, out] = ["src.parquet", "ov.parquet", "out.pmtiles"].map(|f| dir.path().join(f));
    write_source(&src, &points, &squares);
    convert_to_overviews(&src, &ov, &convert).unwrap();
    let counts = |export: &ExportOptions| {
        let report = export_pmtiles(&ov, &out, export).unwrap();
        let mut counts = BTreeMap::<u8, i64>::new();
        for (tile, raw) in raw_tiles(&out) {
            for layer in decode_tile(&raw).layers {
                let key = layer.keys.iter().position(|k| k == "point_count").unwrap();
                for f in &layer.features {
                    let at = crate::mvt::parts(&f.geometry)[0][0];
                    let inside = [at.0, at.1].iter().all(|v| (0..4096).contains(v));
                    if f.r#type() == GeomType::Point && inside {
                        let tag = f.tags.chunks(2).find(|t| t[0] as usize == key).unwrap();
                        *counts.entry(tile.z).or_default() +=
                            number(&layer.values[tag[1] as usize]) as i64;
                    }
                }
            }
        }
        (
            counts,
            report
                .zooms
                .iter()
                .map(|z| z.valve_dropped_features)
                .sum::<usize>(),
        )
    };
    let (whole, none) = counts(&capped(100_000_000));
    let (thinned, dropped) = counts(&ExportOptions {
        size_valve: SizeValve::Drop,
        ..capped(3000)
    });
    assert_eq!(none, 0);
    assert!(dropped > 0);
    assert_eq!(whole[&0], 3000);
    assert_eq!(whole, thinned);
}

/// `--feature-order` goes by the counts the tile shows, not those from before
/// the limit.
#[test]
fn features_are_ordered_by_the_counts_they_show() {
    let points = towns(3000);
    for (order, descending) in [("point_count:asc", false), ("point_count:desc", true)] {
        let dir = tempfile::tempdir().unwrap();
        let [src, ov, out] =
            ["src.parquet", "ov.parquet", "out.pmtiles"].map(|f| dir.path().join(f));
        write_source(&src, &points, &[]);
        convert_to_overviews(&src, &ov, &clustered()).unwrap();
        let export = ExportOptions {
            feature_order: order.parse().unwrap(),
            ..capped(4000)
        };
        let report = export_pmtiles(&ov, &out, &export).unwrap();
        assert!(report.zooms.iter().any(|z| z.valve_dropped_features > 0));
        for (tile, raw) in raw_tiles(&out) {
            for layer in decode_tile(&raw).layers {
                let key = layer.keys.iter().position(|k| k == "point_count").unwrap();
                let count = |f: &crate::vector_tile::tile::Feature| {
                    let tag = f.tags.chunks(2).find(|t| t[0] as usize == key).unwrap();
                    number(&layer.values[tag[1] as usize]) as i64
                };
                let mut counts: Vec<i64> = layer.features.iter().map(count).collect();
                if descending {
                    counts.reverse();
                }
                assert!(counts.is_sorted(), "{order} {tile:?}: {counts:?}");
            }
        }
    }
}

/// A copy of a neighbour's point does not stay beside the one that must.
#[test]
fn a_tile_that_never_fits_keeps_its_own_point_alone() {
    let (mut members, columns) = counted_tile(&[(-10, 10, 1), (100, 100, 2), (200, 200, 3)], 1);
    let options = ExportOptions {
        tile_size_limit: Some(1),
        compressed_tile_size_limit: None,
        ..ExportOptions::default()
    };
    for size_valve in [SizeValve::Drop, SizeValve::Merge] {
        let options = ExportOptions {
            size_valve,
            ..options.clone()
        };
        let mut encoding = TileEncoding::single(&options);
        encoding.counted = Some(&*columns);
        let tile = encode_tile_layers(
            &test_gzip_cache(),
            &mut members,
            &tile_box(TileCoord::new(3, 3, 3)),
            &encoding,
            &crate::diagnostics::Diagnostics::silent(),
        );
        let layers = decode_tile(&tile.data).layers;
        assert_eq!(layers[0].features.len(), 1, "{size_valve:?}");
        let count = layers[0].features[0].tags[1] as usize;
        assert_eq!(number(&layers[0].values[count]), 5.0);
    }
}

/// Members of one tile, some in its buffer, with what their clusters count.
fn counted_tile(points: &[(i32, i32, i64)], layers: u16) -> (Vec<Member>, Arc<ClusterColumns>) {
    let tb = tile_box(TileCoord::new(3, 3, 3));
    let unit = (tb.lng_max - tb.lng_min) / 4096.0;
    let member = |(seq, &(x, y, n)): (u64, &(i32, i32, i64))| {
        let x = tb.lng_min + f64::from(x) * unit;
        let geom: Geometry<f64> = geo::Point::new(x, tb.lat_max - f64::from(y) * unit).into();
        Member {
            key: tile_key(3, 3, 3),
            seq,
            rank: point_rank(seq),
            bbox: GapBox::of(&geom),
            geom,
            props: SharedProps::new(vec![
                ("point_count".into(), PropertyValue::Int(n)),
                ("row".into(), PropertyValue::UInt(seq)),
            ]),
            id: None,
            layer: (seq % u64::from(layers)) as u16,
        }
    };
    let columns = ClusterColumns {
        count: "point_count".into(),
        aggregates: vec![("point_count".into(), AccumulateOp::Sum)],
    };
    ((0..).zip(points).map(member).collect(), Arc::new(columns))
}

proptest! {
    /// Each layer of a joined tile keeps its own count, whether the limit or
    /// a neighbour's floor thins it, and a tile that loses nothing does not
    /// change.
    #[test]
    fn each_layer_of_a_tile_keeps_its_count(
        points in prop::collection::vec((-60i32..4160, -60i32..4160, 1i64..1000), 1..200),
        layers in 1u16..4,
        limit in prop::option::of(1usize..3000),
        floor in prop::option::of(1u64..64),
    ) {
        let (members, columns) = counted_tile(&points, layers);
        let options = ExportOptions {
            tile_size_limit: limit,
            compressed_tile_size_limit: None,
            ..ExportOptions::default()
        };
        let encode = |counted: Option<&Arc<ClusterColumns>>| {
            let joined: Vec<_> = (0..layers)
                .filter(|_| layers > 1)
                .map(|i| JoinedLayer {
                    name: format!("l{i}"),
                    order: FeatureOrder::Input,
                    counted: counted.cloned(),
                })
                .collect();
            let mut encoding = TileEncoding::single(&options);
            (encoding.layers, encoding.counted) = (&joined, counted.map(|c| &**c));
            encoding.floor.drop = floor.map_or(0, |f| valve_predict::KEEP_ALL * f);
            encode_tile_layers(
                &test_gzip_cache(),
                &mut members.clone(),
                &tile_box(TileCoord::new(3, 3, 3)),
                &encoding,
                &crate::diagnostics::Diagnostics::silent(),
            )
        };
        let (tile, plain) = (encode(Some(&columns)), encode(None));
        if plain.valve.dropped == 0 {
            prop_assert_eq!(&*plain.data, &*tile.data);
        }

        let counts = |row: u64| {
            let (x, y, _) = points[row as usize];
            (0..4096).contains(&x) && (0..4096).contains(&y)
        };
        let layer = |row: u64| (row % u64::from(layers)) as usize;
        let mut want = vec![0; usize::from(layers)];
        for (row, p) in (0..).zip(&points).filter(|(row, _)| counts(*row)) {
            want[layer(row)] += p.2;
        }
        let mut got = vec![0; usize::from(layers)];
        for l in decode_tile(&tile.data).layers {
            for f in &l.features {
                let value = |i: usize| number(&l.values[f.tags[i] as usize]) as i64;
                let (n, row) = (value(1), value(3) as u64);
                if counts(row) {
                    got[layer(row)] += n;
                } else {
                    prop_assert_eq!(n, points[row as usize].2);
                }
            }
        }
        prop_assert_eq!(got, want);
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(24))]

    #[test]
    fn every_zoom_counts_every_point(
        points in prop::collection::vec((-170.0..170.0f64, -80.0..80.0f64, -50i64..50), 1..60),
        copies in 1usize..40,
        spread in prop::sample::select(vec![0.0, 1e-6, 0.01, 3.0]),
        squares in prop::collection::vec((-150.0..100.0f64, -60.0..40.0f64, 1e-4..30.0f64), 0..12),
        limit in prop::sample::select(vec![1usize, 300, 1500, 6000]),
        tile_buffer in prop::sample::select(vec![0u32, 5, 40]),
        thinning in prop::sample::select(vec![0.0, 0.5, 2.0]),
        drop_only in any::<bool>(),
        column_order in any::<bool>(),
    ) {
        let points: Vec<_> = points
            .iter()
            .flat_map(|&(x, y, v)| (0..copies).map(move |i| {
                let off = i as f64 / copies as f64 * spread;
                (x + off, y - off * 0.7, v + i as i64 % 7)
            }))
            .collect();
        let mut convert = clustered();
        convert.assign.point_thinning = thinning;
        let export = ExportOptions {
            tile_buffer,
            size_valve: if drop_only { SizeValve::Drop } else { SizeValve::Merge },
            feature_order: match column_order {
                true => FeatureOrder::Column { name: "low".into(), descending: true },
                false => FeatureOrder::Input,
            },
            ..capped(limit)
        };
        let (said, _) = tiled((&points, &squares), &convert, &export);
        assert_said(&said, &source(&points));
    }
}
