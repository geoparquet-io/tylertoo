//! An archive is the same, byte for byte, whichever layout its overview has
//! (#840).

use std::path::{Path, PathBuf};

use geo::{CoordsIter, Geometry, LineString, Point};
use proptest::prelude::*;

use super::super::convert::{convert_to_overviews_shape, ConvertOptions};
use super::super::levels::writer::Layout;
use super::super::pass2_tests::{cases, clustered, fixture, input, shape, square, write, zooms};
use super::super::simplify::CollapseMode;
use super::super::stream::FileShape;
use super::*;

/// The overviews of one input: one in each layout.
struct Overviews {
    dir: tempfile::TempDir,
    files: [Result<PathBuf, String>; 2],
}

impl Overviews {
    fn new(input: &Path, options: &ConvertOptions, extent: u32) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let once = |layout| FileShape { layout, extent };
        let files = [
            ("working", once(Layout::Working)),
            ("product", once(Layout::Product)),
        ]
        .map(|(name, strategy)| {
            let path = dir.path().join(name);
            convert_to_overviews_shape(input, &path, options, strategy)
                .map(|_| path)
                .map_err(|e| e.to_string())
        });
        Self { dir, files }
    }

    /// Export both alike; the report, or the error, they share.
    fn check(&self, options: &ExportOptions, target: usize) -> Result<ExportReport, String> {
        let [working, product] = self.files.each_ref().map(|file| {
            let out = self.dir.path().join("out");
            let report = export_pmtiles_with_partition_target(
                file.as_ref().map_err(String::clone)?,
                &out,
                options,
                target,
            )
            .map_err(|e| e.to_string())?;
            Ok::<_, String>((std::fs::read(out).unwrap(), report))
        });
        let facts = |r: &ExportReport| {
            let zooms = r.zooms.iter().map(|z| (z.zoom, z.tile_count));
            (
                zooms.collect::<Vec<_>>(),
                (r.total_tiles, r.total_tile_features),
                (r.oversized_tiles, r.over_limit_tiles),
                (r.encode_dropped_features, r.encode_quantized_features),
                (r.merged_features, r.valve_dropped_features),
            )
        };
        match (&working, product) {
            (Ok((want, was)), Ok((got, is))) => {
                assert_eq!(facts(was), facts(&is));
                assert!(*want == got, "the archives differ");
            }
            (Err(want), Err(got)) => assert_eq!(*want, got),
            (want, got) => panic!("{:?}, {:?}", want.as_ref().err(), got.err()),
        }
        working.map(|(_, report)| report)
    }
}

/// [`fixture`], and enough points and lines in one place that the valve
/// predictor prices tiles by the rows it sampled.
fn crowded() -> Vec<Option<Geometry<f64>>> {
    let mut geoms = fixture();
    for i in 0..150 {
        let t = f64::from(i);
        let at = (12.0 + (t * 0.37) % 1.3, 41.0 + (t * 0.61) % 1.7);
        geoms.push(Some(Geometry::Point(Point::new(at.0, at.1))));
        geoms.push(Some(Geometry::LineString(LineString::from(vec![
            at,
            (at.0 + 0.3, at.1 + 0.2 * (t % 7.0)),
        ]))));
        geoms.push(Some(square(at.0, at.1, 0.004 * (1.0 + t % 9.0)).into()));
    }
    // Too small for the coarse levels, whose reads they make worth sharing.
    for i in 0..3000 {
        let t = f64::from(i);
        let at = (12.0 + (t * 0.37) % 1.3, 41.0 + (t * 0.61) % 1.7);
        geoms.push(Some(square(at.0, at.1, 0.0005).into()));
    }
    geoms
}

#[test]
fn an_archive_does_not_depend_on_the_overviews_layout() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("in.parquet");
    write(&input, &crowded());
    let base = ConvertOptions {
        max_row_group_size: 200,
        ..zooms(0, 4)
    };
    let small = ExportOptions {
        layer_name: "l".into(),
        tile_size_limit: Some(3_000),
        ..Default::default()
    };
    let export = |change: &dyn Fn(&mut ExportOptions)| {
        let mut options = small.clone();
        change(&mut options);
        options
    };
    let one_step = ConvertOptions {
        coalesce_lines: false,
        ..base.clone()
    };
    let ceiling = ConvertOptions {
        zoom_ceiling: Some(2),
        ..base.clone()
    };
    let range = |tiles| Some(crate::shard::TileRange::parse(tiles).unwrap());
    let clustered = clustered(base.clone());
    let [base, one_step, ceiling, clustered] =
        [base, one_step, ceiling, clustered].map(|o| Overviews::new(&input, &o, 8192));
    let cases = [
        ("valve", &base, small.clone()),
        ("no valve", &base, export(&|o| o.tile_size_limit = None)),
        (
            "tile scope",
            &base,
            export(&|o| o.valve_scope = ValveScope::Tile),
        ),
        ("drop", &base, export(&|o| o.size_valve = SizeValve::Drop)),
        ("clusters", &clustered, small.clone()),
        ("no coalescing", &one_step, small.clone()),
        ("ceiling", &ceiling, export(&|o| o.zoom_ceiling = Some(2))),
        ("id", &base, export(&|o| o.feature_id = Some("id".into()))),
        (
            "order",
            &base,
            export(&|o| o.feature_order = "height:desc".parse().unwrap()),
        ),
        (
            "level",
            &base,
            export(&|o| o.feature_order = "level:desc".parse().unwrap()),
        ),
        ("extent", &base, export(&|o| o.extent = 1024)),
        ("fine", &base, export(&|o| o.extent = 8192)),
        (
            "simplified",
            &base,
            export(&|o| o.max_zoom_simplify_factor = Some(2.0)),
        ),
        (
            "bounded",
            &base,
            export(&|o| o.profile = MemoryProfile::Bounded),
        ),
        ("depth", &base, export(&|o| o.variable_depth = true)),
        ("range", &base, export(&|o| o.tile_range = range("5..20"))),
        ("part", &base, export(&|o| o.tile_range = range("5..12"))),
    ];
    let logging = crate::test_log::install();
    let mut merged = 0;
    for (name, overviews, options) in cases {
        println!("{name}");
        let _ = crate::test_log::take_thread_lines();
        let report = overviews.check(&options, 300).unwrap();
        // The working layout's, so that the product's is an oracle for it.
        let shared = crate::test_log::take_thread_lines();
        let shared = shared
            .iter()
            .filter(|l| l.contains("coarse levels read at once"));
        assert!(
            !logging || shared.count() == usize::from(!["depth", "ceiling"].contains(&name)),
            "{name}: one export shares its read"
        );
        assert!(report.total_tiles > 10, "{name}");
        merged += report.merged_features;
    }
    assert!(merged > 500, "the valve never ran");
}

proptest! {
    // Two converts and exports a case.
    #![proptest_config(cases(8))]
    #[test]
    fn any_input_and_options_give_one_archive(
        geoms in proptest::collection::vec(shape(), 1..60),
        (min_zoom, more) in (0u8..3, 0u8..6),
        (cluster, coalesce_lines, cascade) in any::<(bool, bool, bool)>(),
        collapse in prop_oneof![
            Just(CollapseMode::Drop), Just(CollapseMode::Point), Just(CollapseMode::Square),
        ],
        (max_row_group_size, target) in (1usize..40, 1usize..40),
        limit in proptest::option::of(100usize..3000),
        (tile_scope, drop, bounded, by_id, simple) in any::<(bool, bool, bool, bool, bool)>(),
        (extent, tile_buffer) in (9u32..14, 0u32..100),
        order in prop_oneof![
            Just("input"), Just("height"), Just("height:desc"), Just("kind"), Just("level:desc"),
        ],
        range in proptest::option::of((1u8..5, any::<[prop::sample::Index; 2]>())),
    ) {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("in.parquet");
        write(&input, &geoms);
        let mut convert = ConvertOptions {
            coalesce_lines,
            max_row_group_size,
            ..zooms(min_zoom, min_zoom + more)
        };
        convert.simplify.cascade = cascade;
        convert.simplify.collapse = collapse;
        if cluster {
            convert = clustered(convert);
        }
        let tile_range = range.map(|(zoom, ends)| {
            let mut ends = ends.map(|end| end.index(1 << (2 * zoom)) as u64);
            ends.sort_unstable();
            let [lo, hi] = ends.map(|end| crate::tile::hilbert_zoom_base(zoom) + end);
            crate::shard::TileRange::new(zoom, lo, hi).unwrap()
        });
        let options = ExportOptions {
            layer_name: "l".into(),
            tile_range,
            tile_size_limit: limit,
            valve_scope: if tile_scope { ValveScope::Tile } else { ValveScope::Smooth },
            size_valve: if drop { SizeValve::Drop } else { SizeValve::Merge },
            profile: if bounded { MemoryProfile::Bounded } else { MemoryProfile::Auto },
            feature_id: by_id.then(|| "id".into()),
            max_zoom_simplify_factor: simple.then_some(1.5),
            extent: 1 << extent,
            tile_buffer,
            feature_order: order.parse().unwrap(),
            ..Default::default()
        };
        let made = Overviews::new(&input, &convert, options.extent).check(&options, target);
        if let Err(error) = made {
            let mut corners = geoms.iter().flatten().flat_map(|g| g.coords_iter());
            let refused = match error.get(..18).unwrap_or(&error) {
                // Every zoom is under the range's.
                "this export would " => range.is_some_and(|(zoom, _)| zoom > min_zoom + more),
                "no output rows pro" | "nothing left to ti" => {
                    !corners.any(|c| c.y.abs() < 85.06 && c.x.abs() <= 180.0)
                }
                _ => false,
            };
            prop_assert!(refused, "{}", error);
        }
    }
}

/// A file's grid takes every extent up to its own, and a coarse zoom's more.
#[test]
fn an_extent_finer_than_the_files_grid_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let (input, overview) = (dir.path().join("in"), dir.path().join("ov"));
    write(&input, &fixture());
    let strategy = FileShape {
        layout: Layout::Product,
        extent: 512,
    };
    convert_to_overviews_shape(&input, &overview, &zooms(0, 4), strategy).unwrap();
    let file = OverviewFile::open(&overview).unwrap();
    let plane = |extent| {
        let options = ExportOptions {
            extent,
            ..Default::default()
        };
        file.plane(4, &options).map_err(|e| e.to_string())
    };
    assert!(plane(512).is_ok() && plane(4096).is_ok());
    let error = plane(1 << 30).unwrap_err();
    assert!(error.contains("is finer than the grid"), "{error}");
}

/// Only the zooms an export draws need the file's grid (#840).
#[test]
fn a_zoom_ceiling_lets_a_finer_extent_through() {
    let dir = tempfile::tempdir().unwrap();
    let path = |name: &str| dir.path().join(name);
    // Without the fixture's own shapes, which cover millions of z14 tiles.
    write(&path("in"), &crowded()[fixture().len()..]);
    let shape = FileShape {
        layout: Layout::Product,
        extent: 4096,
    };
    convert_to_overviews_shape(path("in"), path("ov"), &zooms(0, 14), shape).unwrap();
    let export = |extent, zoom_ceiling| {
        let options = ExportOptions {
            layer_name: "l".into(),
            extent,
            zoom_ceiling,
            ..Default::default()
        };
        export_pmtiles(path("ov"), path("out"), &options)
            .map(|_| std::fs::read(path("out")).unwrap())
            .map_err(|e| e.to_string())
    };
    // The file's grid takes half the extent at z14, so that is the oracle.
    let [fine, oracle] = [1 << 18, 1 << 17].map(|extent| {
        let archive = export(extent, Some(10)).unwrap();
        assert!(super::tests::archive_tiles(&archive, 11).is_empty());
        let tiles = super::tests::archive_tiles(&archive, 10).into_iter();
        tiles
            .flat_map(|t| {
                <crate::vector_tile::Tile as prost::Message>::decode(&t[..])
                    .unwrap()
                    .layers
                    .remove(0)
                    .features
            })
            .map(|f| super::tests::decode_coords(&f.geometry))
            .collect::<Vec<_>>()
    });
    assert!(oracle.len() > 1000);
    assert_eq!(fine.len(), oracle.len());
    for (fine, oracle) in fine.iter().zip(&oracle) {
        assert_eq!(fine.len(), oracle.len());
        let near = |a: i32, b: i32| (a - 2 * b).abs() <= 2;
        let mut pairs = fine.iter().zip(oracle);
        assert!(pairs.all(|(a, b)| near(a.0, b.0) && near(a.1, b.1)));
    }
    for zoom_ceiling in [None, Some(14)] {
        let error = export(1 << 18, zoom_ceiling).unwrap_err();
        assert!(error.contains("is finer than the grid"), "{error}");
    }
}

#[test]
fn a_bad_feature_id_is_named_by_its_level_and_input_row() {
    let dir = tempfile::tempdir().unwrap();
    let (input, overview) = (dir.path().join("in"), dir.path().join("ov"));
    // The finer rows draw later: row 2 is the first bad one that draws.
    let geoms = [40.0, 30.0, 0.001, 0.001].map(|half| Some(square(half / 2.0, 10.0, half).into()));
    let ids = arrow_array::Int64Array::from(vec![Some(5), Some(6), None, Some(-1)]);
    crate::overview::testutil::write_input_columns(
        &input,
        &geoms,
        true,
        vec![(
            arrow_schema::Field::new("fid", DataType::Int64, true),
            Arc::new(ids),
        )],
    );
    let mut convert = zooms(0, 14);
    convert.simplify.collapse = CollapseMode::Drop;
    for layout in [Layout::Working, Layout::Product] {
        let strategy = FileShape {
            layout,
            extent: 4096,
        };
        convert_to_overviews_shape(&input, &overview, &convert, strategy).unwrap();
        let options = ExportOptions {
            layer_name: "l".into(),
            feature_id: Some("fid".into()),
            ..Default::default()
        };
        let meta = OverviewFile::open(&overview).unwrap().meta().clone();
        match export_pmtiles(&overview, dir.path().join("out"), &options) {
            Err(ExportError::InvalidFeatureId {
                level, zoom, row, ..
            }) => {
                assert_eq!(row, 2);
                assert!(level > 0, "the small rows draw at fine levels alone");
                assert_eq!(meta.levels[level].zoom, Some(zoom));
            }
            other => panic!("{:?}", other.err()),
        }
    }
}

/// The points of an all-point file stop as deep as they did when the footer
/// named its geometry types, also where polygons would collapse to points.
#[test]
fn variable_depth_stops_the_same_tiles() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("in.parquet");
    let point = |i: u32| Point::new(f64::from(i % 30) * 9.0 - 130.0, f64::from(i / 30) * 9.0);
    let points: Vec<_> = (0..180).map(|i| Some(Geometry::Point(point(i)))).collect();
    let squares = (0..180).map(|i| Some(square(point(i).x(), point(i).y(), 0.4).into()));
    let mixed: Vec<_> = points.iter().cloned().chain(squares.clone()).collect();
    let mut stopped = Vec::new();
    for geoms in [points, squares.collect(), mixed] {
        write(&input, &geoms);
        for collapse in [CollapseMode::Drop, CollapseMode::Point] {
            let mut convert = zooms(0, 6);
            convert.density.enabled = false;
            convert.simplify.collapse = collapse;
            let options = ExportOptions {
                layer_name: "l".into(),
                variable_depth: true,
                ..Default::default()
            };
            let report = Overviews::new(&input, &convert, options.extent)
                .check(&options, 300)
                .unwrap();
            stopped.push(report.variable_depth.unwrap().stopped_tiles);
        }
    }
    assert_eq!(
        stopped,
        [1, 1, 1, 1, 1, 0],
        "only mixed kinds prove nothing"
    );
}

/// A product's row groups interleave: one from a coarse level may span the
/// file, and must not have a sample read every group that starts before it.
#[test]
fn a_sample_reads_only_the_groups_that_may_hold_its_span() {
    let mut reach = 0;
    let rows = [(0, 1000), (0, 90), (100, 190), (200, 290), (300, 390)];
    let groups: Vec<file::GroupRows> = (rows.iter().enumerate())
        .map(|(row_group, &(first, last))| {
            reach = reach.max(last);
            file::GroupRows {
                row_group,
                first,
                last,
                reach,
            }
        })
        .collect();
    let held = |span| -> Vec<usize> {
        let held = scan::groups_in_span(&groups, span);
        held.iter().map(|g| g.row_group).collect()
    };
    assert_eq!(held((210, 220)), [0, 3]);
    assert_eq!(held((190, 200)), [0, 2, 3]);
    assert_eq!(held((1001, 1002)), [0; 0]);
}

fn plan_of_members(members: usize) -> LevelPlan {
    LevelPlan {
        zoom: 0,
        partitions: vec![Partition {
            key_lo: 0,
            key_hi: 0,
            bbox: PruneRegion::of(TileBounds::empty()),
            members,
        }],
        wave_starts: Vec::new(),
        narrowed: false,
    }
}

/// The coarse levels read at once are those that fit.
#[test]
fn coarse_levels_stop_at_the_limit_and_the_finest() {
    let member = MemberPrice {
        held: 1 << 20,
        encode: 0,
        measured: 0,
    };
    let coarse = |members: &[usize]| {
        let plans: Vec<_> = members.iter().copied().map(plan_of_members).collect();
        coarse_levels(&plans, member, 100 << 20)
    };
    assert_eq!(coarse(&[1, 2, 3, 4]), 3);
    assert_eq!(coarse(&[1, 2, 100, 4]), 2);
    assert_eq!(coarse(&[1, 100, 3]), 0, "one level saves nothing");
    assert_eq!(coarse(&[0, 0, 5]), 0);
    // A tile range draws nothing above its split.
    assert_eq!(coarse(&[0, 0, 5, 9]), 0);
    assert_eq!(coarse(&[0, 0, 5, 9, 12]), 4);
    // A coarse shard plans no tile below its split: those levels are not read.
    assert_eq!(coarse(&[1, 2, 3, 0, 0, 0]), 3);
    assert_eq!(coarse(&[1, 0, 2, 0, 0]), 3);
    assert_eq!(coarse(&[]), 0);
}

/// Where a level would read alone, `auto` shares every level but the finest,
/// however heavy. `bounded` keeps to its grant.
#[test]
fn levels_with_one_reader_share_all_but_the_finest() {
    let member = MemberPrice::flat(1 << 20);
    let plans: Vec<_> = [1, 2, 9_000_000, 4].map(plan_of_members).into();
    let coarse = |profile, one_reader| {
        let (limit, _) = coarse_backing(profile, 64 << 20, one_reader, u64::MAX);
        coarse_levels(&plans, member, limit)
    };
    assert_eq!(coarse(MemoryProfile::Auto, true), 3);
    assert_eq!(coarse(MemoryProfile::Auto, false), 2);
    assert_eq!(coarse(MemoryProfile::Bounded, true), 2);
}

/// Levels whose members outweigh the read they would spare read alone.
#[test]
fn shared_levels_weigh_no_more_than_the_read_they_spare() {
    let member = MemberPrice::flat(1 << 20);
    let plans: Vec<_> = [1, 2, 4, 8, 16].map(plan_of_members).into();
    let coarse = |profile, read: u64| {
        let (limit, _) = coarse_backing(profile, 64 << 20, false, read << 20);
        coarse_levels(&plans, member, limit)
    };
    for profile in [
        MemoryProfile::Bounded,
        MemoryProfile::Auto,
        MemoryProfile::Speed,
    ] {
        assert_eq!(coarse(profile, 15), 4);
        assert_eq!(coarse(profile, 14), 3);
        assert_eq!(coarse(profile, 2), 0);
    }
}

/// A tile range's levels weigh against a read of its own row groups.
#[test]
fn a_read_of_fewer_tiles_decodes_less() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("in.parquet");
    let row = |i| Some(square(-60.0 + 0.2 * f64::from(i), 10.0, 0.1).into());
    write(&input, &(0..600).map(row).collect::<Vec<_>>());
    let options = ConvertOptions {
        max_row_group_size: 200,
        ..zooms(0, 4)
    };
    let overviews = Overviews::new(&input, &options, 4096);
    let file = OverviewFile::open(overviews.files[0].as_ref().unwrap()).unwrap();
    let plane = file.plane(4, &ExportOptions::default()).unwrap();
    let read = |boxes: &[TileCoord]| {
        let boxes: Vec<_> = boxes.iter().map(|&t| tile_box(t)).collect();
        file.decoded_bytes((&boxes, plane)).unwrap()
    };
    let (whole, part) = (
        read(&[TileCoord::new(0, 0, 0)]),
        read(&[TileCoord::new(1, 1, 2)]),
    );
    assert!(0 < part && part < whole, "{part} of {whole}");
    assert_eq!(read(&[]), 0);
}

/// The coarse levels' store fits the store grant, which is all that is charged
/// for it, but under `speed`, which spills nothing.
#[test]
fn the_coarse_store_holds_no_more_than_its_grant() {
    for profile in [MemoryProfile::Bounded, MemoryProfile::Auto] {
        for store_ram in [0, 1, MEMBER_STORE_RAM_BUDGET] {
            let (_, backing) = coarse_backing(profile, store_ram, true, u64::MAX);
            assert!(matches!(backing.backing, SinkBacking::Spill));
            assert_eq!(backing.ram_budget + backing.resident, store_ram);
        }
    }
    let (_, speed) = coarse_backing(MemoryProfile::Speed, 1, true, u64::MAX);
    assert!(matches!(speed.backing, SinkBacking::Ram));
}

proptest! {
    #![proptest_config(cases(4))]
    /// #870: a wave is charged no less than its members hold, whatever they
    /// carry, with a read that levels share (the working layout) and without.
    #[test]
    fn every_wave_is_charged_what_it_holds(
        input in input(5..30),
        copies in 5usize..30,
        (max_row_group_size, target) in (20usize..400, 5usize..100),
        limit in proptest::option::of(500usize..5000),
    ) {
        let mut input = input;
        input.geoms = vec![input.geoms; copies].concat();
        let dir = tempfile::tempdir().unwrap();
        let source = input.write(dir.path());
        let convert = ConvertOptions { max_row_group_size, ..zooms(0, 4) };
        let options = ExportOptions {
            layer_name: "l".into(),
            tile_size_limit: limit,
            ..Default::default()
        };
        let knobs = Pass2Knobs {
            budget_available: Some(64 << 30),
            ..super::tests::knobs(false, None, true)
        };
        for file in Overviews::new(&source.whole, &convert, 4096).files.into_iter().flatten() {
            let run = export_pmtiles_run(file, dir.path().join("out"), &options, target, &knobs);
            let charges = run.unwrap().work.wave_charges;
            prop_assert!(!charges.is_empty());
            prop_assert!(charges.iter().all(|&(charged, held)| charged >= held), "{:?}", charges);
        }
    }
}
