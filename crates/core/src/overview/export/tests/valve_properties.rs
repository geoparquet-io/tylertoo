//! What must hold of any tile the size valve fits (#939, #925).

use std::cell::Cell;

use proptest::prelude::*;
use proptest::test_runner::TestRunner;

use super::*;
use crate::diagnostics::{Diagnostics, SourceLossCause};
use crate::vector_tile::tile::GeomType;

/// A tile to fit: its features, and what is asked of it.
#[derive(Clone, Debug)]
struct Case {
    /// Of each, which of `kinds` it is, and its place and size on a lattice.
    features: Vec<(u8, u8, u8, u8)>,
    kinds: Vec<u8>,
    columns: Vec<u8>,
    layers: u16,
    ids: bool,
    extent: u32,
    drop: bool,
    /// The limits, as shares of the size of the tile without one.
    raw: Option<f64>,
    gzip: Option<f64>,
    /// Of the smooth scope: how far to join before the first encode, and if
    /// the tile was predicted over its limit itself.
    floor: Option<(u64, bool)>,
}

fn any_case() -> impl Strategy<Value = Case> {
    let feature = (any::<u8>(), 0u8..32, 0u8..32, 1u8..4);
    // Polygons that touch and overlap, most of all.
    let kind = prop_oneof![6 => Just(4u8), 8 => 0u8..14];
    // Each column so many times.
    let columns = (
        proptest::collection::vec(0u8..13, 0..5),
        prop_oneof![9 => Just(1), 1 => Just(70)],
    )
        .prop_map(|(columns, times)| columns.repeat(times));
    let extent = prop_oneof![
        6 => Just(4096u32),
        4 => prop::sample::select(vec![1, 2, 100, 256, 511, 512, 1000, 1024, 2048, 8192, 1 << 16, 1 << 20]),
    ];
    let share = || prop_oneof![1 => Just(0.0), 9 => 0.01f64..1.3];
    let limits = prop_oneof![
        share().prop_map(|s| (Some(s), None)),
        share().prop_map(|s| (None, Some(s))),
        (share(), share()).prop_map(|(a, b)| (Some(a), Some(b))),
    ];
    let floor = proptest::option::weighted(0.4, (0u32..64, any::<bool>()));
    (
        proptest::collection::vec(feature, 1..160),
        proptest::collection::vec(kind, 1..5),
        (columns, 1u16..4),
        any::<(bool, bool, bool)>(),
        (extent, limits, floor),
    )
        .prop_map(
            |(features, kinds, (columns, layers), flags, (extent, (raw, gzip), floor))| {
                let (ids, drop, coverage) = flags;
                let (mut features, mut kinds) = (features, kinds);
                if extent > 8192 {
                    // Large shapes take long on a fine grid.
                    features.truncate(20);
                }
                if coverage {
                    // Some of which draw nothing.
                    kinds = vec![4, 4, 4, 10];
                    let places = features.iter_mut().zip(0..);
                    places.for_each(|((_, x, y, size), i)| (*x, *y, *size) = (i % 12, i / 12, 1));
                }
                Case {
                    features,
                    kinds,
                    columns,
                    layers,
                    ids,
                    extent,
                    drop,
                    raw,
                    gzip,
                    floor: floor.map(|(bits, own)| (1 << bits, own)),
                }
            },
        )
}

/// The value of `column` of the feature in row `row`.
fn value(column: u8, row: u64) -> Option<PropertyValue> {
    let any = xxhash_rust::xxh3::xxh3_64(&(row * 16 + u64::from(column)).to_le_bytes());
    let text = |s: String| Some(PropertyValue::String(s));
    let one_of = |i: usize| (any % i as u64) as usize;
    match column {
        0 => text("one".into()),
        1 => Some(PropertyValue::UInt(row)),
        2 => text(format!("kind {}", any % 5)),
        3 => Some(PropertyValue::Double((any % 10_000) as f64 / 7.0)),
        4 => (any.is_multiple_of(9)).then(|| PropertyValue::String("yes".into())),
        5 => text(format!("{}{:2$}", any % 50, "", 300)),
        6 => Some(PropertyValue::Double(
            [
                f64::NAN,
                f64::INFINITY,
                f64::NEG_INFINITY,
                -0.0,
                0.0,
                f64::MIN,
                f64::MAX,
            ][one_of(7)],
        )),
        7 => Some(PropertyValue::Int([i64::MIN, i64::MAX, -1, 0][one_of(4)])),
        8 => Some(PropertyValue::UInt([u64::MAX, 1 << 63, 0][one_of(3)])),
        9 => text(format!("20{:02}-{:02}-01", any % 30, any % 12 + 1)),
        10 => Some(PropertyValue::Bool(any.is_multiple_of(2))),
        11 => match any % 3 {
            0 => text("NaN".into()),
            1 => Some(PropertyValue::Float(f32::NAN)),
            _ => Some(PropertyValue::Int(any as i64)),
        },
        _ => None,
    }
}

const ZOOM: (u32, u32, u8) = (512, 511, 10);

fn bounds() -> TileBounds {
    tile_box(TileCoord::new(ZOOM.0, ZOOM.1, ZOOM.2))
}

/// A shape on the lattice of 32 cells a side of the tile.
fn geometry(kind: u8, (x, y, size): (u8, u8, u8)) -> Geometry<f64> {
    let tb = bounds();
    let step = (tb.lng_max - tb.lng_min) / 32.0;
    let at = |dx: f64, dy: f64| {
        let (x, y) = (f64::from(x) + dx, f64::from(y) + dy);
        geo::coord! { x: tb.lng_min + x * step, y: tb.lat_min + y * step }
    };
    let size = f64::from(size);
    let ring = |x: f64, y: f64, side: f64| {
        let [a, b, c, d] = [
            at(x, y),
            at(x + side, y),
            at(x + side, y + side),
            at(x, y + side),
        ];
        LineString::new(vec![a, b, c, d, a])
    };
    let square = |x, y, side| geo::Polygon::new(ring(x, y, side), vec![]);
    match kind {
        0 => Point::from(at(0.5, 0.5)).into(),
        1 => geo::MultiPoint(vec![at(0.0, 0.0).into(), at(size, 0.0).into()]).into(),
        2 => LineString::new(vec![at(0.0, 0.0), at(size, 1.0)]).into(),
        3 => geo::MultiLineString(vec![
            LineString::new(vec![at(0.0, 0.0), at(size, 1.0)]),
            LineString::new(vec![at(0.0, 2.0), at(size, 2.0), at(0.0, 3.0)]),
        ])
        .into(),
        4 => square(0.0, 0.0, size.min(2.0)).into(),
        5 => {
            let ring = vec![at(0.0, 0.0), at(size, 0.3), at(0.7, size), at(0.0, 0.0)];
            geo::Polygon::new(LineString::new(ring), vec![]).into()
        }
        6 => geo::Polygon::new(ring(0.0, 0.0, size), vec![ring(0.25, 0.25, 0.5)]).into(),
        7 => geo::MultiPolygon(vec![square(0.0, 0.0, 1.0), square(size + 0.5, 0.0, 1.0)]).into(),
        8 => Geometry::GeometryCollection(
            vec![geometry(0, (x, y, 1)), square(0.0, 0.0, size).into()].into(),
        ),
        // Of a unit or a few, which a coarser grid may not show.
        9 => square(0.0, 0.0, 0.01 * size).into(),
        10 => {
            let ring = vec![at(0.0, 0.0), at(size, 0.0), at(0.0, 0.0), at(0.0, 0.0)];
            geo::Polygon::new(LineString::new(ring), vec![]).into()
        }
        // A coast, of steps of a unit or two.
        11 => {
            let ring = (0..=99).map(|i| {
                let turn = std::f64::consts::TAU * f64::from(i % 99) / 99.0;
                let out = 0.3 * size + 0.01 * f64::from(i % 3);
                at(out * turn.cos(), out * turn.sin())
            });
            geo::Polygon::new(ring.collect(), vec![]).into()
        }
        12 => LineString::new(vec![at(0.0, 0.0), at(0.01 * size, 0.0)]).into(),
        _ => geo::Rect::new((tb.lng_min, tb.lat_min), (tb.lng_max, tb.lat_max))
            .to_polygon()
            .into(),
    }
}

fn member(seq: u64, geom: Geometry<f64>, props: Vec<(Arc<str>, PropertyValue)>) -> Member {
    Member {
        key: tile_key(ZOOM.0, ZOOM.1, ZOOM.2),
        seq,
        rank: point_rank(seq),
        bbox: GapBox::of(&geom),
        geom,
        props: SharedProps::new(props),
        id: None,
        layer: 0,
    }
}

impl Case {
    fn members(&self) -> Vec<Member> {
        let names: Vec<Arc<str>> = (0..self.columns.len())
            .map(|i| format!("c{i}").into())
            .collect();
        let members = self
            .features
            .iter()
            .zip(0..)
            .map(|((kind, x, y, size), seq)| {
                let kind = match self.kinds[usize::from(*kind) % self.kinds.len()] {
                    // It is two features to a reader, whom only its id tells.
                    8 if !self.ids => 4,
                    kind => kind,
                };
                let geom = geometry(kind, (*x, *y, *size));
                let props = names.iter().zip(&self.columns);
                let props = props.filter_map(|(k, &c)| Some((k.clone(), value(c, seq)?)));
                Member {
                    id: self.ids.then_some(seq),
                    layer: (seq % u64::from(self.layers)) as u16,
                    ..member(seq, geom, props.collect())
                }
            });
        members.collect()
    }

    fn encode(&self, limits: (Option<usize>, Option<usize>), threads: usize) -> TileMvt {
        let options = ExportOptions {
            extent: self.extent,
            feature_id: self.ids.then(|| "id".into()),
            size_valve: if self.drop {
                SizeValve::Drop
            } else {
                SizeValve::Merge
            },
            tile_size_limit: limits.0,
            compressed_tile_size_limit: limits.1,
            ..Default::default()
        };
        let layers = (0..self.layers).map(|i| JoinedLayer {
            name: format!("l{i}"),
            order: FeatureOrder::Input,
            counted: None,
        });
        let layers: Vec<_> = layers.filter(|_| self.layers > 1).collect();
        let mut encoding = TileEncoding::single(&options);
        encoding.layers = &layers;
        if let Some((floor, own)) = self.floor.filter(|_| limits != (None, None)) {
            (
                encoding.floor.merge,
                encoding.floor.drop,
                encoding.floor.own,
            ) = (floor, floor, own);
        }
        let pool = rayon::ThreadPoolBuilder::new().num_threads(threads);
        pool.build().unwrap().install(|| {
            encode_tile_layers(
                &test_gzip_cache(),
                &mut self.members(),
                &bounds(),
                &encoding,
                &Diagnostics::silent(),
            )
        })
    }
}

fn gzipped(bytes: &[u8]) -> usize {
    crate::compression::compress(bytes, Compression::Gzip)
        .unwrap()
        .len()
}

/// A decoded feature.
#[derive(Debug, Clone, PartialEq)]
struct Shown {
    layer: String,
    extent: u32,
    id: Option<u64>,
    kind: GeomType,
    values: BTreeMap<String, String>,
    geometry: Vec<u32>,
}

impl Shown {
    fn all(tile: &[u8]) -> Vec<Self> {
        let layers = decode_tile(tile).layers;
        let features = layers.iter().flat_map(|l| {
            l.features.iter().map(|f| Self {
                layer: l.name.clone(),
                extent: l.extent.unwrap(),
                id: f.id,
                kind: f.r#type(),
                values: f
                    .tags
                    .chunks(2)
                    .map(|t| {
                        (
                            l.keys[t[0] as usize].clone(),
                            format!("{:?}", l.values[t[1] as usize]),
                        )
                    })
                    .collect(),
                geometry: f.geometry.clone(),
            })
        });
        features.collect()
    }

    /// If it is `other` but for its shape.
    fn is(&self, other: &Self) -> bool {
        (&self.layer, self.id, self.kind) == (&other.layer, other.id, other.kind)
            && self.values == other.values
    }
}

const SIDE: usize = 256;

/// The pixels whose centre the polygons of `shown` cover.
fn pixels<'a>(shown: impl Iterator<Item = &'a Shown>) -> Vec<bool> {
    let mut covered = vec![false; SIDE * SIDE];
    for f in shown.filter(|f| f.kind == GeomType::Polygon) {
        let scale = SIDE as f64 / f64::from(f.extent);
        let place = |&(x, y): &(i32, i32)| (f64::from(x) * scale - 0.5, f64::from(y) * scale - 0.5);
        let mut crossings: Vec<Vec<f64>> = vec![Vec::new(); SIDE];
        for ring in crate::mvt::parts(&f.geometry) {
            for (a, b) in ring.iter().zip(ring.iter().cycle().skip(1)) {
                let (a, b) = (place(a), place(b));
                let (a, b) = if a.1 < b.1 { (a, b) } else { (b, a) };
                let rows = |y: f64| y.ceil().clamp(0.0, SIDE as f64) as usize;
                let (top, bottom) = (rows(a.1), rows(b.1));
                for (row, crossings) in crossings.iter_mut().enumerate().take(bottom).skip(top) {
                    let along = (row as f64 - a.1) / (b.1 - a.1);
                    crossings.push(a.0 + along * (b.0 - a.0));
                }
            }
        }
        for (row, mut crossings) in crossings.into_iter().enumerate() {
            crossings.sort_by(f64::total_cmp);
            for run in crossings.chunks(2) {
                let [from, to] =
                    [run[0], run[1]].map(|x| x.ceil().clamp(0.0, SIDE as f64) as usize);
                covered[row * SIDE + from..row * SIDE + to].fill(true);
            }
        }
    }
    covered
}

/// Whether all of `some` is within `near` pixels of `all`.
fn within(some: &[bool], all: &[bool], near: usize) -> bool {
    // On a grid of a unit or two, everywhere is near.
    if near >= SIDE {
        return true;
    }
    let around = |at: usize| at.saturating_sub(near)..(at + near + 1).min(SIDE);
    some.iter()
        .enumerate()
        .filter(|(_, on)| **on)
        .all(|(i, _)| around(i / SIDE).any(|y| around(i % SIDE).any(|x| all[y * SIDE + x])))
}

/// How many cases joined, dropped, went to a coarser grid, dissolved, lost
/// nothing, and stayed over the limit.
type Reached = [Cell<usize>; 6];

fn note(counter: &Cell<usize>, came: bool) {
    counter.set(counter.get() + usize::from(came));
}

fn check(case: &Case, reached: &Reached) -> Result<(), TestCaseError> {
    let members = case.members();
    let whole = case.encode((None, None), 4);
    let size = (whole.data.len(), gzipped(&whole.data));
    let limit =
        |share: Option<f64>, size: usize| share.map(|s| ((size as f64 * s) as usize).max(1));
    let limits = (limit(case.raw, size.0), limit(case.gzip, size.1));
    let tile = case.encode(limits, 1);
    let v = &tile.valve;

    // It fits, or the run says that it does not.
    let fits = |bytes: &[u8]| {
        limits.0.is_none_or(|l| bytes.len() <= l) && limits.1.is_none_or(|l| gzipped(bytes) <= l)
    };
    prop_assert_eq!(fits(&tile.data), v.over_limit == 0, "{:?}", v);
    let (before, after) = (Shown::all(&whole.data), Shown::all(&tile.data));
    let gave_up = case.drop && v.passes == MAX_DROP_PASSES;
    prop_assert!(v.over_limit == 0 || after.len() <= 2 || gave_up, "{:?}", v);
    if case.floor.is_none() && fits(&whole.data) {
        prop_assert!(whole.data[..] == tile.data[..], "it fitted as it was");
    }
    prop_assert!(
        case.encode(limits, 4).data[..] == tile.data[..],
        "the threads show"
    );

    // Each feature the tile would show is drawn, joined or left out.
    let sources = |tile: &TileMvt| match case.ids {
        true => tile
            .source_ids
            .iter()
            .collect::<std::collections::BTreeSet<_>>()
            .len(),
        false => tile.features,
    };
    let (merged, left_out) = v.lost();
    prop_assert_eq!(
        sources(&tile) + merged + left_out,
        sources(&whole),
        "{:?}",
        v
    );
    prop_assert!(!case.drop || v.merged == 0);
    if case.ids {
        let ledger = Diagnostics::default();
        let options = ExportOptions {
            feature_id: Some("id".into()),
            ..Default::default()
        };
        account_sources(&members, &tile, ZOOM.2, &options, &ledger).unwrap();
        let losses = ledger.source_losses().unwrap();
        prop_assert_eq!(losses.len() + sources(&tile), members.len());
        let left_out = losses
            .iter()
            .filter(|l| l.as_ref().unwrap().cause == SourceLossCause::ValveDropped);
        prop_assert_eq!(left_out.count(), v.dropped, "{:?}", v);
    }

    if case.drop {
        let mut rest = before.iter();
        prop_assert!(
            after.iter().all(|f| rest.any(|of| f == of)),
            "what is kept changed"
        );
    }
    // What is drawn is one of the features given, and none twice.
    let mut left: Vec<_> = before.iter().collect();
    for f in &after {
        let as_it_was = case.drop || f.kind == GeomType::Point && v.reduced_extent.is_none();
        let same = |of: &&Shown| f.is(of) && (!as_it_was || f.geometry == of.geometry);
        let of = left.iter().position(same);
        prop_assert!(of.is_some(), "{:?} is no feature of the tile", f);
        left.swap_remove(of.unwrap());
        if f.kind == GeomType::Polygon {
            prop_assert!(crate::mvt::polygons_are_valid(&f.geometry), "{:?}", f);
        }
    }

    // It lies where the features did, and covers what they did.
    let drawn_on = v.reduced_extent.unwrap_or(case.extent);
    let near = (0.5 + 2.5 * SIDE as f64 / f64::from(drawn_on)).ceil() as usize;
    let mut dissolved = false;
    for layer in 0..case.layers {
        let name = match case.layers {
            1 => ExportOptions::default().layer_name,
            _ => format!("l{layer}"),
        };
        let of = |all: &'_ [Shown]| {
            all.iter()
                .filter(|f| f.layer == name)
                .cloned()
                .collect::<Vec<_>>()
        };
        let (before, after) = (of(&before), of(&after));
        let (covered, covers) = (pixels(before.iter()), pixels(after.iter()));
        prop_assert!(
            within(&covers, &covered, near),
            "it draws where nothing was"
        );
        if v.dropped == 0 && (drawn_on >= 1024 || v.reduced_extent.is_none()) {
            prop_assert!(within(&covered, &covers, near), "it leaves a hole");
        }
        if v.reduced_extent.is_none() {
            let lines = |all: &[Shown]| {
                let of = all.iter().filter(|f| f.kind == GeomType::Linestring);
                let mut parts: Vec<_> = of.flat_map(|f| crate::mvt::parts(&f.geometry)).collect();
                parts.sort_unstable();
                parts
            };
            prop_assert!(
                v.dropped > 0 || lines(&before) == lines(&after),
                "lines are not as they were"
            );
        }
        let [was, is] = [&before, &after].map(|all| {
            let polygons = all.iter().filter(|f| f.kind == GeomType::Polygon);
            polygons
                .map(|f| crate::mvt::parts(&f.geometry).len())
                .sum::<usize>()
        });
        dissolved |= v.dropped == 0 && drawn_on >= 1024 && is < was;
    }

    let came = [
        merged > 0,
        left_out > 0,
        v.reduced_extent.is_some(),
        dissolved,
        merged + left_out == 0,
        v.over_limit > 0,
    ];
    reached
        .iter()
        .zip(came)
        .for_each(|(counter, came)| note(counter, came));
    Ok(())
}

/// Whatever is in a tile and asked of it, the valve makes it fit or says that
/// it does not, tells what became of each feature, draws none it was not
/// given, valid and in its place, and does the same on any threads.
#[test]
fn any_tile_is_fitted_and_accounted_for() {
    let config = ProptestConfig {
        source_file: Some(file!()),
        ..super::super::super::pass2_tests::cases(80)
    };
    // Fixed cases reach every outcome, whatever the random ones do.
    let reached = Reached::default();
    for (drop, raw) in [
        (false, None),
        (false, Some(0.2)),
        (false, Some(0.0)),
        (true, Some(0.3)),
    ] {
        let squares = Case {
            features: (0..144).map(|i| (0, i % 12, i / 12, 1)).collect(),
            kinds: vec![4],
            columns: vec![2],
            layers: 1,
            ids: true,
            extent: 4096,
            drop,
            raw,
            gzip: None,
            floor: None,
        };
        check(&squares, &reached).unwrap();
    }
    assert!(reached.iter().all(|came| came.get() > 0), "{reached:?}");
    let ran = TestRunner::new(config).run(&any_case(), |case| check(&case, &reached));
    ran.unwrap_or_else(|e| panic!("{e}"));
}

/// A build of several layers tells of each feature its tiles lost and each
/// tile over the limit, and with `--valve-scope tile` leaves alone the tiles
/// that fit.
#[test]
fn any_layered_build_tells_what_its_tiles_lost() {
    use crate::diagnostics::Diagnostic;
    use crate::pyramid::{build_pyramid, Band, PyramidOptions};
    use geo::MapCoords;

    let config = ProptestConfig {
        source_file: Some(file!()),
        max_shrink_time: 60_000,
        ..super::super::super::pass2_tests::cases(12)
    };
    let feature = (0u8..13, (0u8..32, 0u8..32, 1u8..4));
    let band = (proptest::collection::vec(feature, 1..300), 0u8..3, 0u8..2);
    let bands = proptest::collection::vec(band, 1..4);
    let options = (100usize..8_000, any::<(bool, bool, bool)>());
    let (lost_some, fitted, over) = (Cell::new(0), Cell::new(0), Cell::new(0));
    type Bands = Vec<(Vec<(u8, (u8, u8, u8))>, u8, u8)>;
    let holds = |(bands, (limit, flags)): (Bands, (usize, (bool, bool, bool)))| {
        let (drop, by_tile, ids) = flags;
        let dir = tempfile::tempdir().unwrap();
        // The tile of `geometry`, stretched over most of the world.
        let tb = bounds();
        let far =
            |v: f64, from: f64, to: f64, most: f64| (2.0 * (v - from) / (to - from) - 1.0) * most;
        let world = |c: geo::Coord| {
            geo::coord! {
                x: far(c.x, tb.lng_min, tb.lng_max, 150.0),
                y: far(c.y, tb.lat_min, tb.lat_max, 60.0),
            }
        };
        let bands: Vec<_> = bands
            .iter()
            .enumerate()
            .map(|(i, (features, min, more))| {
                let input = dir.path().join(format!("{i}.parquet"));
                let geoms = features.iter().filter(|(kind, _)| *kind != 8);
                let geoms = geoms.map(|&(kind, at)| Some(geometry(kind, at).map_coords(world)));
                let geoms: Vec<_> = geoms
                    .chain([Some(geometry(4, (0, 0, 2)).map_coords(world))])
                    .collect();
                crate::overview::testutil::write_input(&input, &geoms, false, None);
                Band::new(input, format!("l{i}"), *min, min + more)
            })
            .collect();
        let build = |tile_size_limit| {
            let export = ExportOptions {
                size_valve: if drop {
                    SizeValve::Drop
                } else {
                    SizeValve::Merge
                },
                valve_scope: if by_tile {
                    ValveScope::Tile
                } else {
                    ValveScope::Smooth
                },
                feature_id: ids.then(|| "id".into()),
                tile_size_limit,
                compressed_tile_size_limit: None,
                ..Default::default()
            };
            let output = dir.path().join("out.pmtiles");
            let options = PyramidOptions {
                export,
                ..Default::default()
            };
            let report = build_pyramid(&bands, &output, &options).unwrap();
            let tiles = crate::overview::once_shard_tests::tiles(&output).into_iter();
            let plain = |t: Vec<u8>| crate::compression::decompress(&t, Compression::Gzip).unwrap();
            let tiles: BTreeMap<_, _> = tiles.map(|(at, t)| (at, plain(t))).collect();
            (tiles, report.diagnostics)
        };
        let ((whole, none), (tiles, told)) = (build(None), build(Some(limit)));
        let count = |of: &dyn Fn(&Diagnostic) -> bool, all: &[Diagnostic]| -> usize {
            all.iter().filter(|d| of(d)).map(Diagnostic::count).sum()
        };
        let reduced = |d: &Diagnostic| matches!(d, Diagnostic::FeaturesReduced { .. });
        let too_large = |d: &Diagnostic| matches!(d, Diagnostic::TilesOverLimit { .. });
        let features = |tiles: &BTreeMap<u64, Vec<u8>>| -> usize {
            tiles.values().map(|t| Shown::all(t).len()).sum()
        };
        let (all, drawn, lost) = (features(&whole), features(&tiles), count(&reduced, &told));
        prop_assert_eq!(count(&reduced, &none), 0);
        prop_assert_eq!(drawn + lost, all);
        let above = tiles.values().filter(|t| t.len() > limit).count();
        prop_assert_eq!(count(&too_large, &told), above);
        for (at, tile) in &tiles {
            let was = &whole[at];
            let before = Shown::all(was);
            for f in Shown::all(tile) {
                prop_assert!(
                    before.iter().any(|of| f.is(of)),
                    "{:?} is no feature of the tile",
                    f
                );
            }
            if by_tile && was.len() <= limit {
                prop_assert!(was == tile, "it fitted as it was");
                note(&fitted, true);
            }
        }
        note(&lost_some, lost > 0);
        note(&over, above > 0);
        Ok(())
    };
    // A fixed build reaches every outcome, whatever the random ones do.
    let squares = |n: u8| (0..n).map(|i| (4, (i % 16 * 2, i / 16 * 2, 1))).collect();
    let fixed = vec![(squares(200), 0, 1), (squares(3), 0, 0)];
    holds((fixed, (2_000, (false, true, true)))).unwrap();
    assert!(lost_some.get() > 0 && fitted.get() > 0 && over.get() > 0);
    let ran = TestRunner::new(config).run(&(bands, options), holds);
    ran.unwrap_or_else(|e| panic!("{e}"));
}

/// `members` drawn whole, and in `share` of the size that takes.
fn whole_and_fitted(members: &[Member], share: f64) -> (Vec<Shown>, Vec<Shown>, ValveTally) {
    whole_and_fitted_at(4096, members, share)
}

fn whole_and_fitted_at(
    extent: u32,
    members: &[Member],
    share: f64,
) -> (Vec<Shown>, Vec<Shown>, ValveTally) {
    let encode = |tile_size_limit| {
        let options = ExportOptions {
            extent,
            tile_size_limit,
            compressed_tile_size_limit: None,
            ..Default::default()
        };
        encode_tile(
            &test_gzip_cache(),
            members,
            &bounds(),
            &options,
            &Diagnostics::silent(),
        )
    };
    let whole = encode(None);
    let tile = encode(Some((whole.data.len() as f64 * share) as usize));
    (Shown::all(&whole.data), Shown::all(&tile.data), tile.valve)
}

/// A coverage of 32 x 32 squares, with the attributes `props` tells.
fn coverage(props: impl Fn(u8, u8) -> Vec<(Arc<str>, PropertyValue)>) -> Vec<Member> {
    let cells = (0..32).flat_map(|y| (0..32).map(move |x| (x, y)));
    let cells = (0..).zip(cells);
    cells
        .map(|(seq, (x, y))| member(seq, geometry(4, (x, y, 1)), props(x, y)))
        .collect()
}

/// Whatever other columns say, long texts or next to nothing, a tile in a
/// fifth of its size still shows the kind of nearly every place.
#[test]
fn a_tile_keeps_its_colours_beside_another_column() {
    for other in [None, Some(5), Some(4)] {
        let members = coverage(|x, y| {
            // Slanted, so that no cut of the tile in squares follows them.
            let region = u64::from(x / 5) + u64::from((x + y) / 7) * 100;
            let seq = u64::from(y) * 32 + u64::from(x);
            let other = other.and_then(|column| match column {
                5 => Some(PropertyValue::String(format!("{seq}{:300}", ""))),
                column => value(column, seq).filter(|_| seq % 3 == 0),
            });
            let kind = ("kind".into(), value(2, region).unwrap());
            std::iter::once(kind)
                .chain(other.map(|v| ("other".into(), v)))
                .collect()
        });
        let (whole, tile, valve) = whole_and_fitted(&members, 0.2);
        assert!(valve.merged > 800, "{valve:?}");
        let kinds: std::collections::BTreeSet<_> =
            whole.iter().map(|f| &f.values["kind"]).collect();
        let lost = kinds.into_iter().map(|kind| {
            let of = |all: &[Shown]| pixels(all.iter().filter(|f| f.values["kind"] == *kind));
            let (was, is) = (of(&whole), of(&tile));
            was.iter().zip(is).filter(|(was, is)| **was && !is).count()
        });
        let lost = lost.sum::<usize>() * 100 / (SIDE * SIDE);
        assert!(
            lost < 10,
            "{lost} of 100 pixels show another kind beside {other:?}"
        );
    }
}

/// A coverage of one kind dissolves into compact pieces, not strips, and a
/// pile into one feature.
#[test]
fn dissolved_pieces_are_compact() {
    let one = |_, _| vec![("kind".into(), PropertyValue::UInt(1))];
    let (_, tile, valve) = whole_and_fitted(&coverage(one), 0.2);
    assert!(valve.merged > 800 && valve.dropped == 0, "{valve:?}");
    let long = tile.iter().map(|f| {
        let covered = pixels(std::iter::once(f)).iter().filter(|p| **p).count();
        let ring = crate::mvt::parts(&f.geometry).concat();
        let side = |of: fn(&(i32, i32)) -> i32| {
            let (min, max) = (ring.iter().map(of).min(), ring.iter().map(of).max());
            f64::from(max.unwrap() - min.unwrap()) * SIDE as f64 / f64::from(f.extent)
        };
        side(|c| c.0).max(side(|c| c.1)).powi(2) / covered as f64
    });
    // 1 for a square, and over 30 for a row of cells.
    let long = long.sum::<f64>() / tile.len() as f64;
    assert!(long < 12.0, "{long}");

    let pile: Vec<_> = (0..500)
        .map(|seq| member(seq, geometry(4, (3, 3, 2)), vec![]))
        .collect();
    let (_, tile, valve) = whole_and_fitted(&pile, 0.005);
    assert_eq!((tile.len(), valve.merged, valve.over_limit), (1, 499, 0));
}

/// An outline too long to look for its cells goes by its box, and the tile
/// around it still fits.
#[test]
fn a_tall_zigzag_is_fitted_among_squares() {
    let (w, n, e, s) = {
        let b = bounds();
        (b.lng_min, b.lat_max, b.lng_max, b.lat_min)
    };
    // A comb of 2,200 teeth as tall as the tile: 4,400 edges.
    let at = |i: i32| w + (e - w) * f64::from(i) / 4_400.0;
    let teeth = (0..4_400).map(|i| {
        (
            at(i),
            if i / 2 % 2 == 0 {
                n
            } else {
                s + (n - s) * 0.01
            },
        )
    });
    let comb = geo::Polygon::new(teeth.chain([(e, s), (w, s)]).collect(), vec![]);
    let mut members = coverage(|x, _| vec![("kind".into(), PropertyValue::UInt(u64::from(x / 8)))]);
    members.push(member(1_024, comb.into(), vec![]));
    let (whole, tile, valve) = whole_and_fitted_at(1 << 16, &members, 0.6);
    assert_eq!(whole.len(), 1_025);
    assert!(
        valve.merged > 500 && valve.dropped + valve.over_limit == 0,
        "{valve:?}"
    );
    assert!(tile.iter().any(|f| f.values.is_empty()), "the comb is gone");
}

/// #939: the drop valve leaves no long run of consecutive rows out, whatever
/// the shapes are.
#[test]
fn dropping_thins_every_run_of_rows() {
    for kind in [0, 2, 4] {
        let case = Case {
            features: (0..=255).flat_map(|i| [(0, i % 32, i / 8, 1); 4]).collect(),
            kinds: vec![kind],
            columns: vec![2],
            layers: 1,
            ids: true,
            extent: 4096,
            drop: true,
            raw: Some(0.25),
            gzip: None,
            floor: None,
        };
        let whole = case.encode((None, None), 1).data.len();
        let tile = case.encode((Some(whole / 4), None), 1);
        let kept = std::iter::once(0)
            .chain(tile.source_ids.iter().copied())
            .chain([1024]);
        let kept: Vec<_> = kept.collect();
        let longest = kept.windows(2).map(|w| w[1] - w[0]).max();
        assert!(
            tile.features > 150 && longest < Some(32),
            "{kind}: {longest:?}"
        );
    }
}

/// Towns of even cells over a block of 3 x 3 tiles of [`BLOCK`]'s zoom, 96
/// cells a side of a tile, each cell with one feature.
#[derive(Clone, Debug)]
struct Towns {
    /// Left, top, width and height, in cells.
    towns: Vec<(usize, usize, usize, usize)>,
    /// 0 points, 1 lines, 2 polygons that touch.
    kind: u8,
    /// Cells a side of the squares that share an attribute value.
    region: usize,
    /// Rows from the top of each tile with jagged borders; the rest are plain.
    /// So a tile's first members need not cost what the others do.
    jagged: i64,
    drop: bool,
    scope: ValveScope,
    step: f64,
    /// The limit, in bytes. A tile of under 1,023 members, which the scan does
    /// not predict, fits it.
    limit: usize,
    gzip: bool,
    /// How the same build is split: rows in a row group, members in a
    /// partition, and where two shards of the block part.
    split: (usize, usize, u64),
}

/// The first tile of the block. It crosses a corner of four tiles of the zoom
/// above, so that shards part inside it.
const BLOCK: (u32, u32, u8) = (300, 210, 9);

fn towns() -> impl Strategy<Value = Towns> {
    let town = (0usize..200, 0usize..200, 30usize..130, 30usize..130);
    let scope = prop_oneof![
        3 => Just(ValveScope::Smooth),
        1 => Just(ValveScope::Tile),
        1 => Just(ValveScope::Zoom),
    ];
    (
        proptest::collection::vec(town, 1..4),
        (
            prop::sample::select(vec![0u8, 1, 2, 2, 2]),
            prop::sample::select(vec![8usize, 32, 256]),
            prop::sample::select(vec![24i64, 48, 96, 96]),
        ),
        (
            proptest::bool::weighted(0.4),
            scope,
            prop::sample::select(vec![1.25, 2.0]),
        ),
        (70_000usize..140_000, any::<bool>()),
        (100usize..3_000, 200usize..5_000, 1u64..9),
    )
        .prop_map(
            |(towns, (kind, region, jagged), (drop, scope, step), (limit, gzip), split)| Towns {
                towns,
                kind,
                region,
                jagged,
                drop,
                scope,
                step,
                limit,
                gzip,
                split,
            },
        )
}

/// The side of a cell between two of its corners, without the last: a jagged
/// line, the same from both ends, so that a border costs by its length.
fn border(from: (i64, i64), to: (i64, i64), jagged: i64) -> Vec<(f64, f64)> {
    let ((x0, y0), (x1, y1)) = (from.min(to), from.max(to));
    if y0.min(y1) % 96 >= jagged {
        return vec![(from.0 as f64, from.1 as f64)];
    }
    let off = |i: i64| ((x0 * 7 + y0 * 13 + (x1 - x0) * 5 + i * 11) % 9 - 4) as f64 / 30.0;
    let mut line: Vec<_> = (0..4)
        .map(|i| {
            let (along, off) = (i as f64 / 4.0, if i == 0 { 0.0 } else { off(i) });
            let (dx, dy) = ((x1 - x0) as f64, (y1 - y0) as f64);
            (
                x0 as f64 + along * dx + off * dy,
                y0 as f64 + along * dy + off * dx,
            )
        })
        .collect();
    if from > to {
        line.push((x1 as f64, y1 as f64));
        line.reverse();
        line.pop();
    }
    line
}

impl Towns {
    fn cells(&self) -> std::collections::BTreeSet<(usize, usize)> {
        let of = |&(x, y, w, h): &(usize, usize, usize, usize)| {
            let rows = y..(y + h).min(288);
            rows.flat_map(move |row| (x..(x + w).min(288)).map(move |column| (row, column)))
        };
        self.towns.iter().flat_map(of).collect()
    }

    fn write(&self, path: &Path) {
        let world = f64::from(1u32 << BLOCK.2) * 96.0;
        let at = |x: f64, y: f64| {
            let x = (f64::from(BLOCK.0) * 96.0 + x) / world;
            let y = (f64::from(BLOCK.1) * 96.0 + y) / world;
            let lat = libm::atan(libm::sinh(std::f64::consts::PI * (1.0 - 2.0 * y)));
            geo::coord! { x: x * 360.0 - 180.0, y: lat.to_degrees() }
        };
        let cells = self.cells();
        let geoms = cells.iter().map(|&(y, x)| {
            let (x, y) = (x as f64, y as f64);
            let geom: Geometry<f64> = match self.kind {
                0 => Point::from(at(x + 0.5, y + 0.5)).into(),
                1 => LineString::new(vec![at(x + 0.2, y + 0.5), at(x + 0.8, y + 0.6)]).into(),
                _ => {
                    // Laid as bricks, two halves a cell: none meet at a corner
                    // alone, which a union would gain nothing by.
                    let (x, y) = (2 * x as i64 + y as i64 % 2, y as i64);
                    let corners = [(0, 0), (0, 1), (1, 1), (2, 1), (2, 0), (1, 0), (0, 0)];
                    let corners = corners.map(|(dx, dy)| (x + dx, y + dy));
                    let sides = corners
                        .windows(2)
                        .flat_map(|ends| border(ends[0], ends[1], self.jagged));
                    let mut ring: Vec<_> = sides.map(|(x, y)| at(x / 2.0, y)).collect();
                    ring.push(ring[0]);
                    geo::Polygon::new(ring.into(), vec![]).into()
                }
            };
            Some(geom)
        });
        let geoms = geoms.collect::<Vec<_>>();
        let kinds: arrow_array::StringArray = cells
            .iter()
            .map(|(y, x)| {
                Some(format!(
                    "kind {}",
                    (y / self.region * 7 + x / self.region) % 5
                ))
            })
            .collect();
        crate::overview::testutil::write_input_with_column(
            path,
            &geoms,
            "kind",
            Arc::new(kinds),
            None,
        );
    }
}

/// The features of each tile of a build.
type Block = BTreeMap<(u8, u32, u32), Vec<Shown>>;

/// The share of its limit that each tile fills.
fn fills(
    tiles: &BTreeMap<u64, Vec<u8>>,
    limit: usize,
    gzip: Option<usize>,
) -> BTreeMap<(u8, u32, u32), f64> {
    let fill = |(&id, gzipped): (&u64, &Vec<u8>)| {
        let tile = crate::compression::decompress(gzipped, Compression::Gzip).unwrap();
        let of = |size: usize, limit: usize| size as f64 / limit as f64;
        let gzip = gzip.map_or(0.0, |limit| of(gzipped.len(), limit));
        let at = crate::pmtiles_writer::tile_id_to_zxy(id).unwrap();
        (at, of(tile.len(), limit).max(gzip))
    };
    tiles.iter().map(fill).collect()
}

fn check_towns(case: &Towns, reached: &[Cell<usize>; 3]) -> Result<(), TestCaseError> {
    use crate::overview::{convert::convert_to_overviews, once_shard_tests::tiles, pass2_tests};
    use std::collections::BTreeSet;

    let dir = tempfile::tempdir().unwrap();
    let at = |name: &str| dir.path().join(name);
    case.write(&at("in"));
    let convert = |name: &str, max_row_group_size| {
        let options = crate::overview::convert::ConvertOptions {
            max_row_group_size,
            ..pass2_tests::zooms(BLOCK.2, BLOCK.2 + 1).verbatim()
        };
        convert_to_overviews(at("in"), at(name), &options).unwrap();
    };
    convert("overview", 100_000);
    let capped = ExportOptions {
        layer_name: "l".into(),
        feature_id: Some("id".into()),
        size_valve: match case.drop {
            true => SizeValve::Drop,
            false => SizeValve::Merge,
        },
        valve_scope: case.scope,
        valve_max_step: match case.scope {
            ValveScope::Smooth => case.step,
            _ => ExportOptions::default().valve_max_step,
        },
        tile_size_limit: Some(case.limit),
        compressed_tile_size_limit: case.gzip.then_some(case.limit / 3),
        max_zoom_simplify_factor: Some(0.0),
        ..Default::default()
    };
    let build = |file: &str, options: &ExportOptions, target| {
        let report = export_pmtiles_with_partition_target(at(file), at("out"), options, target);
        (report.unwrap(), tiles(&at("out")))
    };
    let (all, whole) = build("overview", &capped.clone().verbatim(), 100_000);
    let (report, fitted) = build("overview", &capped, 100_000);

    let decode = |tiles: &BTreeMap<u64, Vec<u8>>| -> (Block, usize) {
        let mut over = 0;
        let block = tiles.iter().map(|(&id, gzipped)| {
            let tile = crate::compression::decompress(gzipped, Compression::Gzip).unwrap();
            let gzip = capped.compressed_tile_size_limit;
            over += usize::from(
                tile.len() > case.limit || gzip.is_some_and(|limit| gzipped.len() > limit),
            );
            let (z, x, y) = crate::pmtiles_writer::tile_id_to_zxy(id).unwrap();
            ((z, x, y), Shown::all(&tile))
        });
        (block.collect(), over)
    };
    let fills = fills(&fitted, case.limit, capped.compressed_tile_size_limit);
    let ((whole, _), (fitted, over)) = (decode(&whole), decode(&fitted));
    prop_assert_eq!(over, report.over_limit_tiles);
    // All but the outlines of lines, which none of them may lose, can go.
    prop_assert!(over == 0 || case.kind == 1 && !case.drop);

    let ids = |shown: &[Shown]| shown.iter().map(|f| f.id.unwrap()).collect::<BTreeSet<_>>();
    let lost = report.merged_features + report.valve_dropped_features;
    // Of a clip's slivers the grid shows nothing, but they join too.
    prop_assert_eq!(
        report.total_tile_features + lost + report.encode_quantized_features,
        all.total_tile_features + all.encode_quantized_features
    );
    prop_assert!(whole.keys().eq(fitted.keys()), "a tile is gone");
    let points = case.kind == 0;
    prop_assert!(case.drop || points || report.valve_dropped_features == 0);
    for (at, before) in &whole {
        let after = &fitted[at];
        let (was, is) = (ids(before), ids(after));
        prop_assert_eq!(is.len(), after.len(), "one is drawn twice in {:?}", at);
        prop_assert!(is.is_subset(&was), "{:?}", at);
        // Without a limit nothing that shows goes when one zooms in.
        if at.0 == BLOCK.2 {
            let children =
                (0..4).filter_map(|i| whole.get(&(at.0 + 1, at.1 * 2 + i % 2, at.2 * 2 + i / 2)));
            let below: BTreeSet<_> = children.flat_map(|child| ids(child)).collect();
            let inside = |f: &&Shown| {
                let on = 1..f.extent as i32;
                let corners = decode_coords(&f.geometry);
                corners
                    .iter()
                    .any(|(x, y)| on.contains(x) && on.contains(y))
            };
            let mut shows = before.iter().filter(inside).map(|f| f.id.unwrap());
            prop_assert!(
                shows.all(|id| below.contains(&id)),
                "{:?} shows more than its children",
                at
            );
        }
        // No patch of the tile, an eighth of it a side, goes blank.
        let patches = |shown: &[Shown]| {
            let mut patches = [0usize; 64];
            for f in shown {
                let corners = decode_coords(&f.geometry);
                let (x, y) = corners[0];
                let of = |v: i32| (v * 8).div_euclid(f.extent as i32);
                if (0..8).contains(&of(x)) && (0..8).contains(&of(y)) {
                    patches[(of(y) * 8 + of(x)) as usize] += 1;
                }
            }
            patches
        };
        if case.kind == 2 && !case.drop {
            prop_assert!(
                within(&pixels(before.iter()), &pixels(after.iter()), 4),
                "{:?} has a hole",
                at
            );
        } else {
            let share = after.len() as f64 / before.len() as f64;
            // Dropping keeps one of every `2 / share` rows of the input, and a
            // patch is of 12 runs of rows.
            // Like lines go from the last of their sixteenth of the tile on, so
            // a patch that holds none whole may lose what it has.
            let full = (12 >> (at.0 - BLOCK.2)) * (12 >> (at.0 - BLOCK.2));
            for (was, is) in patches(before).into_iter().zip(patches(after)) {
                prop_assert!(
                    is > 0 || was as f64 * share < 24.0 || case.kind == 1 && was < full / 2,
                    "{:?}: none of {} is left, but {} of the tile",
                    at,
                    was,
                    share
                );
            }
        }
    }

    // Of points, a tile is thinned at most so much harder than the one beside
    // it. One predicted to nearly fit sets no floor, and its own valve fills it
    // again. A sample prices a tile, so allow a tenth. Lines and polygons have
    // no floor that shows (#768).
    let unforeseen = 1.0 / (valve_predict::PREDICT_BELOW_FIT * valve::FULL);
    let most = match (case.kind, case.scope) {
        (0, ValveScope::Smooth) => 1.1 * case.step.max(unforeseen),
        (0, ValveScope::Zoom) => 1.1 * unforeseen,
        _ => f64::INFINITY,
    };
    let parts = |shown: &[Shown]| -> f64 {
        let parts = |f: &Shown| crate::mvt::parts(&f.geometry).len() as f64;
        shown.iter().map(parts).sum()
    };
    let thinned = |at: &(u8, u32, u32)| {
        let before = whole.get(at).filter(|before| before.len() >= 200)?;
        // One piece or four is chance.
        Some(parts(before) / parts(&fitted[at]).max(4.0))
    };
    let mut uneven = false;
    for at in whole.keys() {
        for beside in [(at.0, at.1 + 1, at.2), (at.0, at.1, at.2 + 1)] {
            if let (Some(a), Some(b)) = (thinned(at), thinned(&beside)) {
                uneven |= a != b;
                prop_assert!(
                    a.max(b) <= most * a.min(b),
                    "{:?} is thinned {} times, {:?} {} times",
                    at,
                    a,
                    beside,
                    b
                );
            }
        }
    }

    // Nothing but its own size holds back the tile thinned most, so of polygons
    // it is well filled.
    for z in [BLOCK.2, BLOCK.2 + 1] {
        let at = whole.keys().filter(|at| at.0 == z);
        let of = |at| thinned(at).map(|by| (by, at));
        let Some((by, at)) = at.filter_map(of).max_by(|a, b| a.0.total_cmp(&b.0)) else {
            continue;
        };
        let fill = fills[at];
        prop_assert!(
            by == 1.0 || case.kind != 2 || fill >= 0.7,
            "{:?} is thinned {} times and fills {} of its limit",
            at,
            by,
            fill
        );
    }

    // Neither rows in a group nor shards show.
    convert("grouped", case.split.0);
    let (_, again) = build("grouped", &capped, case.split.1);
    prop_assert!(decode(&again).0 == fitted, "the row groups show");
    if case.scope != ValveScope::Zoom {
        let base = crate::tile::hilbert_zoom_base(BLOCK.2);
        let cut = whole.keys().filter(|at| at.0 == BLOCK.2).count() as u64;
        let of_block = tiles(&at("out")).into_keys().take(cut as usize);
        let cut = of_block.collect::<Vec<_>>()[(case.split.2 % cut) as usize];
        let last = crate::tile::hilbert_zoom_base(BLOCK.2 + 1) - 1;
        let mut shards = BTreeMap::new();
        for (lo, hi) in [(base, cut), (cut + 1, last)] {
            let shard = ExportOptions {
                tile_range: Some(crate::shard::TileRange::new(BLOCK.2, lo, hi).unwrap()),
                ..capped.clone()
            };
            shards.extend(build("grouped", &shard, case.split.1).1);
        }
        prop_assert!(decode(&shards).0 == fitted, "the shards show");
    }
    let came = [
        report.merged_features > 0,
        report.valve_dropped_features > 0,
        uneven,
    ];
    reached
        .iter()
        .zip(came)
        .for_each(|(counter, came)| note(counter, came));
    Ok(())
}

/// Whatever the shape of the towns they share, tiles fit, fill their limit,
/// blank nothing and tell what they lost, however the rows are split. Tiles of
/// points beside each other are thinned about alike too.
#[test]
fn any_block_of_tiles_holds_what_the_valve_promises() {
    let config = ProptestConfig {
        source_file: Some(file!()),
        ..super::super::super::pass2_tests::cases(1)
    };
    let reached = Default::default();
    // Two tiles, one just over its limit, which the scan takes to fit; and rows
    // that all lose the same three cells at the rim of a tile.
    for (town, kind, drop, scope, limit) in [
        ((88, 94, 104, 81), 0, false, ValveScope::Zoom, 128_495),
        ((103, 80, 80, 72), 2, true, ValveScope::Smooth, 105_507),
    ] {
        let town = Towns {
            towns: vec![town],
            kind,
            region: 8,
            jagged: 96,
            drop,
            scope,
            step: 1.25,
            limit,
            gzip: false,
            split: (100, 200, 1),
        };
        check_towns(&town, &reached).unwrap();
    }
    // One town over four tiles, most of it in one.
    for (kind, drop) in [(0, false), (1, true), (2, false)] {
        let town = Towns {
            towns: vec![(84, 84, 110, 110)],
            kind,
            region: 32,
            jagged: if kind == 2 { 48 } else { 96 },
            drop,
            scope: ValveScope::Smooth,
            step: 1.25,
            limit: 24_000,
            gzip: false,
            split: (700, 900, 4),
        };
        check_towns(&town, &reached).unwrap();
    }
    let ran = TestRunner::new(config).run(&towns(), |case| check_towns(&case, &reached));
    ran.unwrap_or_else(|e| panic!("{e}"));
    assert!(reached.iter().all(|came| came.get() > 0), "{reached:?}");
}
