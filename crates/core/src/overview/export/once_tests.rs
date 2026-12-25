//! An archive is the same, byte for byte, whichever layout its overview has
//! (#840).

use std::path::{Path, PathBuf};

use geo::{Geometry, LineString, Point};
use proptest::prelude::*;

use super::super::convert::{convert_to_overviews_shape, ConvertOptions};
use super::super::levels::writer::Layout;
use super::super::pass2_tests::{clustered, fixture, shape, square, write, zooms};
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
        ("fill", &base, export(&|o| o.coverage_fill = true)),
        ("depth", &base, export(&|o| o.variable_depth = true)),
    ];
    let mut merged = 0;
    for (name, overviews, options) in cases {
        println!("{name}");
        let report = overviews.check(&options, 300).unwrap();
        assert!(report.total_tiles > 10, "{name}");
        merged += report.merged_features;
    }
    assert!(merged > 500, "the valve never ran");
}

proptest! {
    // Two converts and exports a case.
    #![proptest_config(ProptestConfig::with_cases(8))]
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
        let options = ExportOptions {
            layer_name: "l".into(),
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
        let _: Result<_, _> = Overviews::new(&input, &convert, options.extent).check(&options, target);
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

/// The coarse levels read at once are those that fit, and are granted what
/// they are priced at, not the most they may take.
#[test]
fn coarse_levels_stop_at_the_limit_and_the_finest() {
    let member = MemberPrice {
        held: 1 << 20,
        encode: 0,
    };
    let plans = |members: &[usize]| -> Vec<LevelPlan> {
        let level = |&members: &usize| LevelPlan {
            zoom: 0,
            partitions: vec![Partition {
                key_lo: 0,
                key_hi: 0,
                bbox: PruneRegion::of(TileBounds::empty()),
                members,
            }],
            wave_starts: Vec::new(),
            narrowed: false,
        };
        members.iter().map(level).collect()
    };
    let coarse = |members: &[usize]| coarse_levels(&plans(members), member, 100);
    assert_eq!(coarse(&[1, 2, 3, 4]), (3, 6));
    assert_eq!(coarse(&[1, 2, 100, 4]), (2, 3));
    assert_eq!(coarse(&[1, 100, 3]), (0, 0), "one level saves nothing");
    assert_eq!(coarse(&[0, 0, 5]), (0, 0));
    // A coarse shard plans no tile below its split: those levels are not read.
    assert_eq!(coarse(&[1, 2, 3, 0, 0, 0]), (3, 6));
    assert_eq!(coarse(&[1, 0, 2, 0, 0]), (3, 3));
    assert_eq!(coarse(&[]), (0, 0));
}

proptest! {
    /// What the coarse levels' store keeps resident and the members the
    /// levels hold while they drain it fit the budget together: with a 1 GiB
    /// limit, each alone was priced at the whole of it.
    #[test]
    fn a_coarse_store_leaves_room_for_its_drain(
        limit_mib in 64u64..8_192,
        members_mib in 2usize..=COARSE_MEMBERS_MIB,
        drain in 0usize..4_000_000,
        encoding in 0usize..400_000,
        (held, encode) in (100u64..4_000, 0u64..4_000),
        profile in prop::sample::select(vec![MemoryProfile::Auto, MemoryProfile::Bounded]),
    ) {
        let member = MemberPrice { held, encode };
        let mut budget = MemoryBudget::with_available(Some(limit_mib << 20));
        let read = LevelRead {
            forced: None,
            ram_budget: 7,
            member: Some(member),
            encoding,
            profile,
        };
        let left = budget.remaining();
        let (backing, grant) =
            coarse_read_backing(read, member, members_mib, drain, &mut budget);
        prop_assert_eq!(backing.resident as u64, grant.bytes());
        prop_assert!(backing.resident <= members_mib << 20);
        prop_assert_eq!(budget.remaining(), left.saturating_sub(grant.bytes()), "the drain's charge is returned");
        let drained = drain.min(((members_mib as u64) << 20) as usize / held as usize);
        let drained = member.mean(drained, encoding) * drained as u64;
        prop_assert!(
            grant.bytes() <= (1 << 20).max(left.saturating_sub(drained)),
            "{} resident and {drained} draining in {left}", grant.bytes()
        );
    }
}
