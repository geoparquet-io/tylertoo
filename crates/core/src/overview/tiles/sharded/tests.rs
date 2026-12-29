use super::*;
use crate::overview::cells::CellSystem;
use crate::overview::layer_column::shard_tests::write_world;
use crate::overview::once_shard_tests::{assert_same_declared, assert_tilestats, tiles};
use crate::overview::pass2_tests::zooms;
use crate::overview::tiles::convert_to_pmtiles;
use crate::MemoryProfile;

const SHARDS: usize = 3;

/// One input, and a build of it.
struct Run {
    dir: tempfile::TempDir,
    options: TilesOptions,
}

impl Run {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        write_world(&dir.path().join("in.parquet"));
        let options = TilesOptions {
            convert: zooms(0, 7),
            ..Default::default()
        };
        Self { dir, options }
    }

    fn at(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn input(&self) -> TilesInput {
        TilesInput::Path(self.at("in.parquet"))
    }

    fn prepare(&self) -> Result<Prepared, TilesError> {
        let sharded = ShardedOptions {
            shards: SHARDS,
            pivot_zoom: 6,
            dir: None,
        };
        prepare(&self.input(), &self.at("out"), &self.options, &sharded)
    }

    fn job(&self, job: Job) -> Result<JobOutcome, TilesError> {
        Prepared::open(&self.at("out.build"))?.run_job(job, JobResources::default())
    }

    /// Every job, as a cluster runs them, against the unsharded archive.
    fn assert_parity(&self) {
        self.prepare().unwrap();
        self.job(Job::Coarse).unwrap();
        for i in (0..SHARDS).rev() {
            self.job(Job::Shard(i)).unwrap();
        }
        let JobOutcome::Merged(merged, output) = self.job(Job::Merge).unwrap() else {
            panic!("the merge merges");
        };
        assert_eq!(output, self.at("out"));
        convert_to_pmtiles(&self.input(), &self.at("whole"), &self.options).unwrap();
        let whole = tiles(&self.at("whole"));
        let sharded = tiles(&output);
        let ids: BTreeSet<_> = whole.keys().chain(sharded.keys()).collect();
        let differ: Vec<_> = (ids.into_iter())
            .filter(|id| whole.get(id) != sharded.get(id))
            .map(|&id| crate::pmtiles_writer::tile_id_to_zxy(id).unwrap())
            .collect();
        assert!(
            differ.is_empty(),
            "{} of {}: {differ:?}",
            differ.len(),
            whole.len()
        );
        assert_same_declared(&self.at("whole"), &output);
        if !whole.is_empty() {
            assert_tilestats(&output);
        }
        assert_eq!(merged.tiles_total, whole.len() as u64);
        assert!(!self.at("out.build").exists());
    }
}

fn directory_refusal(result: Result<impl std::fmt::Debug, TilesError>) -> String {
    match result.unwrap_err() {
        TilesError::Sharded(ShardedError::Directory { what, .. }) => what,
        e => panic!("{e}"),
    }
}

/// A `tylertoo` whose shards run `text`.
fn script(text: &str) -> Vec<OsString> {
    let version = env!("CARGO_PKG_VERSION");
    let text = format!("[ $0 = --version ] && echo tylertoo {version} && exit; {text}");
    ["sh", "-c", &text].map(OsString::from).to_vec()
}

#[test]
fn the_jobs_build_the_unsharded_archive() {
    Run::new().assert_parity();
}

#[test]
fn the_jobs_build_the_unsharded_layered_archive() {
    let mut run = Run::new();
    run.options.layer_column = Some("crop".into());
    run.assert_parity();
    // Joined tiles over the cap.
    run.options.export.tile_size_limit = Some(300);
    run.assert_parity();
}

/// What the plan keeps of single rows, tiny polygons merged into one square and
/// points merged into one, still names them in a shard that leaves rows out.
#[test]
fn merged_rows_stay_with_their_rows_in_a_shard() {
    use crate::overview::simplify::CollapseMode;
    for points in [false, true] {
        let mut run = Run::new();
        // Clumps of eight all over the world, a row group each.
        let geoms: Vec<_> = (0..320_u32)
            .map(|i| {
                let clump = f64::from(i / 8);
                let (x, y) = (clump * 8.0 - 156.0 + f64::from(i % 8) * 0.003, 41.0);
                Some(if points {
                    geo::Point::new(x, y).into()
                } else {
                    crate::overview::pass2_tests::square(x, y, 0.001).into()
                })
            })
            .collect();
        let crops = (0..320).map(|i| Some(format!("crop {i}")));
        let crops = std::sync::Arc::new(crops.collect::<arrow_array::StringArray>());
        let input = run.at("in.parquet");
        crate::overview::testutil::write_input_with_column(&input, &geoms, "crop", crops, Some(8));
        run.options.convert.simplify.collapse = CollapseMode::Point;
        run.options.convert.cluster = points;
        run.assert_parity();
    }
}

/// The bounds hold a layer's rows in the shards that draw none of them.
#[test]
fn a_layer_undrawn_in_a_shard_leaves_the_bounds() {
    use crate::overview::pass2_tests::square;
    let mut run = Run::new();
    let squares: Vec<_> = (0..40_u32)
        .map(|i| {
            let half = if i == 0 { 0.001 } else { 1e-6 };
            Some(square(f64::from(i) * 8.0 - 156.0, -30.0, half).into())
        })
        .collect();
    let crops = std::sync::Arc::new(arrow_array::StringArray::from(vec!["corn"; 40]));
    let input = run.at("in.parquet");
    crate::overview::testutil::write_input_with_column(&input, &squares, "crop", crops, Some(10));
    run.options.convert = zooms(5, 8);
    run.options.convert.simplify.collapse = crate::overview::simplify::CollapseMode::Drop;
    run.options.layer_column = Some("crop".into());
    run.assert_parity();
}

/// A build that draws nothing at all declares its layer and columns.
#[test]
fn jobs_without_tiles_declare_the_layer() {
    let mut run = Run::new();
    let squares: Vec<_> = (0..20_u32)
        .map(|i| Some(crate::overview::pass2_tests::square(f64::from(i) * 5.0, 41.0, 1e-6).into()))
        .collect();
    let crops = std::sync::Arc::new(arrow_array::StringArray::from(vec!["corn"; 20]));
    let input = run.at("in.parquet");
    crate::overview::testutil::write_input_with_column(&input, &squares, "crop", crops, Some(10));
    run.options.convert.simplify.collapse = crate::overview::simplify::CollapseMode::Drop;
    run.assert_parity();
}

/// The last zoom it declares has a tile: past that, a viewer asks for tiles that
/// are not there and draws nothing.
#[test]
fn a_last_zoom_without_tiles_is_not_declared() {
    let mut run = Run::new();
    // The coarse zooms draw them as points, the last as they are: not at all.
    let specks: Vec<_> = (0..60_u32)
        .map(|i| {
            let x = f64::from(i) * 5.0 - 150.0;
            Some(crate::overview::pass2_tests::square(x + 0.001, 41.0, 1e-7).into())
        })
        .collect();
    crate::overview::testutil::write_input(&run.at("in.parquet"), &specks, false, None);
    run.options.convert = zooms(0, 7);
    run.options.convert.simplify.collapse = crate::overview::simplify::CollapseMode::Point;
    run.options.convert.assign.polygon_visibility = 0.0;
    run.assert_parity();
    let archive = crate::archive_index::ArchiveIndex::open(&run.at("out")).unwrap();
    assert_eq!(
        archive.metadata_json().unwrap()["vector_layers"][0]["maxzoom"],
        6
    );
}

/// The build declares the zooms it was asked for, though its coarse job, or a
/// layer of it, draws nothing.
#[test]
fn a_coarse_job_without_tiles_leaves_the_declared_zooms() {
    use crate::overview::testutil::write_input_with_column;
    for layered in [false, true] {
        let mut run = Run::new();
        let squares: Vec<_> = (0..60_u32)
            .map(|i| {
                let half = if layered && i % 2 == 0 { 2.0 } else { 0.000_25 };
                let x = f64::from(i) * 5.0 - 150.0;
                Some(crate::overview::pass2_tests::square(x, 41.0, half).into())
            })
            .collect();
        let crops = (0..60).map(|i| Some(["wide", "specks"][i % 2]));
        let crops = std::sync::Arc::new(crops.collect::<arrow_array::StringArray>());
        write_input_with_column(&run.at("in.parquet"), &squares, "crop", crops, Some(10));
        run.options.convert = zooms(0, 12);
        run.options.convert.simplify.collapse = crate::overview::simplify::CollapseMode::Drop;
        run.options.layer_column = layered.then(|| "crop".into());
        run.assert_parity();
    }
}

#[test]
fn the_jobs_build_the_unsharded_archive_with_cell_zooms() {
    // The second leaves the coarse job no zoom but the cells'.
    for coarsest in [4, 6] {
        let mut run = Run::new();
        run.options.convert = zooms(coarsest, 7);
        run.options.cell_bands = vec![CellBand::new(0, coarsest - 1, CellSystem::Grid)];
        run.assert_parity();
    }
}

/// What only the plan's scan finds is said once, also by a coarse job that
/// builds no feature zoom.
#[test]
fn the_jobs_report_what_the_plan_found() {
    use crate::overview::testutil::write_input_with_column;
    for coarsest in [4, 6] {
        let mut run = Run::new();
        let mut geoms: Vec<Option<geo::Geometry<f64>>> = (0..40)
            .map(|i| Some(geo::Point::new(f64::from(i) * 8.0 - 160.0, 10.0).into()))
            .collect();
        geoms.push(Some(geo::Point::new(500.0, 10.0).into()));
        geoms.push(Some(geo::Point::new(f64::NAN, 10.0).into()));
        let ids: Vec<_> = (0..42).collect();
        let ids = std::sync::Arc::new(arrow_array::Int64Array::from(ids));
        write_input_with_column(&run.at("in.parquet"), &geoms, "n", ids, None);
        run.options.convert = zooms(coarsest, 7);
        run.options.cell_bands = vec![CellBand::new(0, coarsest - 1, CellSystem::Grid)];
        let found = |all: &[Diagnostic]| -> BTreeSet<String> {
            let memory = |d: &&Diagnostic| !matches!(d, Diagnostic::MemoryBudget { .. });
            all.iter()
                .filter(memory)
                .map(|d| format!("{d:?}"))
                .collect()
        };
        let whole = convert_to_pmtiles(&run.input(), &run.at("whole"), &run.options).unwrap();
        let TilesOutcome::Converted(whole) = whole else {
            panic!("it has tiles");
        };
        let mut said = whole.convert.diagnostics;
        said.extend(whole.export.diagnostics);
        run.prepare().unwrap();
        let mut reports = Vec::new();
        for job in std::iter::once(Job::Coarse).chain((0..SHARDS).map(Job::Shard)) {
            let JobOutcome::Tiled(report) = run.job(job).unwrap() else {
                panic!("{job} tiles");
            };
            reports.push(report);
        }
        // Added up as the jobs are: the cells and the plan each count a row.
        let whole = JobReport {
            job: "whole".into(),
            tiles: 0,
            duration_secs: 0.0,
            diagnostics: said,
            last_zooms: Default::default(),
        };
        let said = found(&added_up(&[whole]));
        assert!(said.iter().any(|d| d.starts_with("Wrapped")), "{said:?}");
        assert_eq!(found(&added_up(&reports)), said, "from z{coarsest}");
        // The plan counts each row once, whatever the cells found.
        let once = Diagnostic::NonFiniteGeometry { count: 1 };
        assert!(reports[1..].iter().all(|r| r.diagnostics.iter().any(
            |d| matches!(d, Diagnostic::SavedPlan { diagnostics, .. } if diagnostics.contains(&once))
        )));
    }
}

#[test]
fn an_impossible_cut_is_refused_before_the_input_is_read() {
    let run = Run::new();
    let missing = TilesInput::Path(run.at("missing.parquet"));
    for (shards, pivot_zoom) in [(0, 6), (2, 0), (5, 1)] {
        let cut = ShardedOptions {
            shards,
            pivot_zoom,
            dir: None,
        };
        let e = prepare(&missing, &run.at("out"), &run.options, &cut).unwrap_err();
        assert!(matches!(e, TilesError::Shard(_)), "{e}");
    }
}

#[test]
fn max_zoom_auto_is_settled_once() {
    let mut run = Run::new();
    run.options.convert.auto_max_zoom = true;
    let whole = convert_to_pmtiles(&run.input(), &run.at("whole"), &run.options).unwrap();
    let TilesOutcome::Converted(whole) = whole else {
        panic!("{whole:?}");
    };
    // The estimate is under the pivot, and says so before any job runs.
    if whole.export.max_zoom < 6 {
        let e = run.prepare().unwrap_err();
        assert!(e.to_string().contains("past the finest zoom"), "{e}");
        assert!(!run.at("out.build").exists());
        return;
    }
    let build = run.prepare().unwrap().build;
    assert!(!build.options().convert.auto_max_zoom);
    run.assert_parity();
}

/// The shards are processes; this one fails, says why, and is run again alone.
#[cfg(unix)]
#[test]
fn a_rerun_builds_only_the_shards_that_failed() {
    let run = Run::new();
    let failing = script("echo starting; echo boom $2 >&2; exit 3");
    let e = build(run.prepare().unwrap(), &failing, &mut ()).unwrap_err();
    let TilesError::Sharded(ShardedError::Shards { failed, shards }) = &e else {
        panic!("{e}");
    };
    assert_eq!((failed.len(), *shards), (SHARDS, SHARDS));
    assert!(e.to_string().contains("shard 1: boom 1 (log: "), "{e}");
    assert!(failed[1].log.exists());

    // Each runs once more, alone, in case its part of the memory was too small.
    let counting = script("echo $* >> $1/../calls; exit 3");
    build(run.prepare().unwrap(), &counting, &mut ()).unwrap_err();
    let calls = std::fs::read_to_string(run.at("calls")).unwrap();
    let parts = |call: &&str| call.contains("--memory-limit");
    assert_eq!(calls.lines().count(), 2 * SHARDS, "{calls}");
    assert_eq!(calls.lines().filter(parts).count(), SHARDS, "{calls}");
    assert!(!calls.lines().skip(SHARDS).any(|call| parts(&call)));

    // One that exits well without an archive has failed too.
    let e = build(run.prepare().unwrap(), &script("exit 0"), &mut ()).unwrap_err();
    assert!(
        matches!(&e, TilesError::Sharded(ShardedError::Shards { failed, .. })
        if failed.len() == SHARDS)
    );

    let missing = run.job(Job::Merge).unwrap_err();
    assert!(
        missing
            .to_string()
            .contains("shard-0000, shard-0001, shard-0002 is missing"),
        "{missing}"
    );
    run.job(Job::Shard(0)).unwrap();
    run.job(Job::Shard(2)).unwrap();
    let coarse = std::fs::metadata(run.at("out.build/coarse.pmtiles")).unwrap();
    let e = build(run.prepare().unwrap(), &failing, &mut ()).unwrap_err();
    assert!(
        matches!(&e, TilesError::Sharded(ShardedError::Shards { failed, .. })
        if failed.len() == 1 && failed[0].shard == 1)
    );
    let still = std::fs::metadata(run.at("out.build/coarse.pmtiles")).unwrap();
    assert_eq!(coarse.modified().unwrap(), still.modified().unwrap());

    run.job(Job::Shard(1)).unwrap();
    // Nothing is left to start.
    let report = build(run.prepare().unwrap(), &failing, &mut ()).unwrap();
    assert_eq!(report.jobs.len(), 1 + SHARDS);
    convert_to_pmtiles(&run.input(), &run.at("whole"), &run.options).unwrap();
    assert!(tiles(&run.at("whole")) == tiles(&run.at("out")));
}

/// An archive cut short, by a copy or a full disk, is not a finished job.
#[test]
fn a_truncated_archive_is_built_again() {
    let run = Run::new();
    run.prepare().unwrap();
    run.job(Job::Coarse).unwrap();
    let coarse = run.at("out.build/coarse.pmtiles");
    let whole = std::fs::read(&coarse).unwrap();
    for len in [0, 100, whole.len() / 2, whole.len() - 1] {
        std::fs::write(&coarse, &whole[..len]).unwrap();
        run.job(Job::Coarse).unwrap();
        assert!(std::fs::read(&coarse).unwrap() == whole, "{len}");
    }
}

#[test]
fn a_build_of_other_input_or_options_is_refused() {
    let mut run = Run::new();
    run.prepare().unwrap();
    for i in [Job::Coarse, Job::Shard(0), Job::Shard(1), Job::Shard(2)] {
        run.job(i).unwrap();
    }
    // Only the merge is left, which reads neither.
    run.options.export.extent = 2048;
    let e = directory_refusal(run.prepare());
    assert!(e.contains("options.export.extent"), "{e}");
    run.options.export.extent = 4096;

    run.options.convert.simplify.factor = Some(3.5);
    let e = directory_refusal(run.prepare());
    assert!(
        e.contains("it holds a build of other input or options"),
        "{e}"
    );
    run.options.convert.simplify = zooms(0, 7).simplify;

    // How much of the machine it uses is not part of the build.
    run.options.convert.workers = Some(3);
    run.options.convert.profile = MemoryProfile::Bounded;
    run.options.convert.in_flight_batches = 1;
    run.options.convert.read_batch_size = 7;
    run.options.temp_compression = crate::OverviewCodec::Zstd;
    run.options.export.partition_wave = 1;
    let prepared = run.prepare().unwrap();
    assert_eq!(prepared.build.options().convert.workers, Some(3));
    drop(prepared);

    let input = run.at("in.parquet");
    let later = std::time::SystemTime::now() + std::time::Duration::from_secs(60);
    let file = std::fs::File::options().write(true).open(input).unwrap();
    file.set_modified(later).unwrap();
    let e = directory_refusal(run.prepare());
    assert!(e.contains("the input has changed"), "{e}");
}

#[test]
fn a_directory_of_something_else_is_left_alone() {
    let run = Run::new();
    let dir = run.at("out.build");
    std::fs::create_dir(&dir).unwrap();
    std::fs::write(dir.join("notes.txt"), "mine").unwrap();
    let e = directory_refusal(run.prepare());
    assert!(e.contains("notes.txt"), "{e}");
    assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);

    // One that joins a build later outlives it, with the directory.
    std::fs::remove_file(dir.join("notes.txt")).unwrap();
    run.prepare().unwrap();
    std::fs::write(dir.join("notes.txt"), "mine").unwrap();
    for i in [
        Job::Coarse,
        Job::Shard(0),
        Job::Shard(1),
        Job::Shard(2),
        Job::Merge,
    ] {
        run.job(i).unwrap();
    }
    let left: Vec<_> = std::fs::read_dir(&dir).unwrap().collect();
    assert_eq!(left.len(), 1, "{left:?}");
}

#[test]
fn a_damaged_build_is_refused() {
    let run = Run::new();
    run.prepare().unwrap();
    let path = run.at("out.build/build.json");
    let good = std::fs::read_to_string(&path).unwrap();
    let of = |from: &str, to: &str| {
        let text = good.replacen(from, to, 1);
        assert_ne!(text, good, "{from}");
        std::fs::write(&path, text).unwrap();
        directory_refusal(run.job(Job::Coarse))
    };
    let version = of("\"format_version\": 1", "\"format_version\": 2");
    assert!(version.contains("another version"), "{version}");
    let field = "\"plan_format_version\": ";
    let older = of(field, &format!("{field}1"));
    assert!(older.contains("another version"), "{older}");
    assert!(directory_refusal(run.prepare()).contains("to start over"));
    assert!(of("\"output\"", "\"outputs\"").contains("damaged"));
    assert!(of("{", "[").contains("damaged"));
    let made = format!("\"tylertoo_version\": \"{}\"", env!("CARGO_PKG_VERSION"));
    let other = of(&made, "\"tylertoo_version\": \"0.0.1\"");
    assert!(other.contains("tylertoo 0.0.1 made it"), "{other}");
    std::fs::remove_file(&path).unwrap();
    assert!(directory_refusal(run.job(Job::Merge)).contains("cannot read build.json"));

    std::fs::write(&path, &good).unwrap();
    let e = run.job(Job::Shard(SHARDS)).unwrap_err();
    assert!(e.to_string().contains("0..=2"), "{e}");
}

#[test]
fn options_no_job_can_honour_are_refused_before_the_directory() {
    type Set = fn(&mut TilesOptions);
    let conflicts: [(&str, Set); 8] = [
        ("--save-plan", |o| o.convert.save_plan = Some("p".into())),
        ("--plan", |o| o.convert.plan = Some("p".into())),
        ("--keep-overview", |o| o.keep_overview = Some("k".into())),
        ("--generate-variable", |o| o.export.variable_depth = true),
        ("--no-simplification-of-shared-nodes", |o| {
            o.export.shared_nodes = true;
            o.export.max_zoom_simplify_factor = Some(0.25);
        }),
        ("--gsd", |o| o.convert.levels = LevelPlan::Gsds(vec![9.0])),
        ("--pivot 6 is past", |o| o.convert = zooms(0, 5)),
        ("--pivot", |o| {
            o.convert.levels = LevelPlan::ZoomRange {
                min_zoom: 6,
                max_zoom: 7,
            };
        }),
    ];
    for (flag, set) in conflicts {
        let mut run = Run::new();
        set(&mut run.options);
        let e = run.prepare().unwrap_err();
        assert!(e.to_string().contains(flag), "{flag}: {e}");
        assert_eq!(
            crate::error::Classify::kind(&e),
            crate::error::ErrorKind::Usage
        );
        assert!(!run.at("out.build").exists(), "{flag}");
    }
    let run = Run::new();
    let url = TilesInput::Path("https://example.com/a.parquet?sig=secret".into());
    let sharded = ShardedOptions {
        shards: 2,
        pivot_zoom: 6,
        dir: None,
    };
    let e = prepare(&url, &run.at("out"), &run.options, &sharded).unwrap_err();
    assert!(e.to_string().contains("--files-from") && !e.to_string().contains("secret"));
}

#[test]
fn a_build_removes_only_its_own_files() {
    let ours = [
        "build.json",
        "shards.json",
        "plan",
        "coarse.pmtiles",
        "coarse.json",
        "shard-0000.pmtiles",
        "shard-0012.pmtiles.partial",
        "coarse.pmtiles.partial.prev",
        "shard-0000.log",
        ".tylertoo-build-x",
        ".tylertoo-lock",
        ".tylertoo-merge.lock",
        ".tylertoo-work-shard-0012-0123456789abcdef",
    ];
    let not = [
        "shard-x.log",
        "shard-.txt",
        "coarse",
        "in.pmtiles",
        "plans",
        "shard-1.pmtiles",
        "shard-0001.pmtiles.bak",
        ".tylertoo-overview-x",
        ".tylertoo-work-x",
    ];
    assert!(ours.into_iter().all(is_ours));
    assert!(!not.into_iter().any(is_ours));
}

#[test]
fn one_run_at_a_time() {
    let run = Run::new();
    let prepared = run.prepare().unwrap();
    let e = directory_refusal(run.prepare());
    assert!(e.contains("another run"), "{e}");
    drop(prepared);
    run.prepare().unwrap();
}

/// Two processes of one job would write the same file.
#[test]
fn a_job_runs_once_at_a_time() {
    let run = Run::new();
    let prepared = run.prepare().unwrap();
    run.job(Job::Coarse).unwrap();
    for job in [Job::Shard(0), Job::Merge] {
        let held = prepared.hold(job).unwrap();
        let e = directory_refusal(run.job(job));
        assert!(e.contains(&format!("is running {job}")), "{e}");
        run.job(Job::Shard(1)).unwrap();
        drop(held);
    }
    run.job(Job::Shard(0)).unwrap();
}

/// `build.json` gives every number back as it was.
#[test]
fn a_build_holds_any_bbox() {
    let mut run = Run::new();
    for i in 1..200 {
        let x = -180.0 * f64::from(i) / 211.0;
        run.options.convert.bbox = Some([x, x / 3.0, -x / 7.0, -x / 9.0]);
        run.prepare().unwrap();
        std::fs::remove_dir_all(run.at("out.build")).unwrap();
    }
}

/// The build directory lies in the input's by default.
#[test]
fn the_input_can_be_the_directory_of_the_output() {
    let mut run = Run::new();
    run.options.layer_column = Some("crop".into());
    let sharded = ShardedOptions {
        shards: 1,
        pivot_zoom: 6,
        dir: None,
    };
    let input = TilesInput::Path(run.dir.path().into());
    let prepare = || prepare(&input, &run.at("out"), &run.options, &sharded);
    prepare().unwrap();
    for job in [Job::Coarse, Job::Shard(0)] {
        run.job(job).unwrap();
        prepare().unwrap();
    }
    run.job(Job::Merge).unwrap();
}

/// What the whole run has to say, not what each job has.
#[test]
fn the_reports_add_up() {
    let job = |diagnostics| JobReport {
        job: String::new(),
        tiles: 0,
        duration_secs: 0.0,
        diagnostics,
        last_zooms: Default::default(),
    };
    let fact = Diagnostic::NonFiniteGeometry { count: 2 };
    let shed = |count| Diagnostic::ValveDropped { count };
    let advice = Diagnostic::Advisory {
        count: 1,
        message: "sort it".into(),
    };
    let skipped = Diagnostic::PropertySkipped {
        count: 1,
        name: "tags".into(),
        data_type: "Map".into(),
    };
    let empty = |input_features| Diagnostic::EmptyLevels {
        count: 1,
        levels: vec![0],
        gsd_max: 1.0,
        gsd_min: 1.0,
        input_features,
        first_written_gsd: 0.5,
        first_written_zoom: Some(1),
    };
    let shard = |count| {
        let plan = Diagnostic::SavedPlan {
            count: 1,
            diagnostics: vec![fact.clone()],
        };
        let here = [
            plan,
            shed(count),
            advice.clone(),
            skipped.clone(),
            empty(count),
        ];
        job(here.to_vec())
    };
    let coarse = vec![fact.clone(), advice.clone(), empty(9), empty(9)];
    let jobs = [job(coarse), shard(3), shard(4)];
    let all = added_up(&jobs);
    assert_eq!(all.len(), 5, "{all:?}");
    for event in [fact, shed(7), advice, skipped, empty(9)] {
        assert!(all.contains(&event), "{event:?} in {all:?}");
    }
}

/// What no job would find is said before there is a directory.
#[test]
fn missing_columns_are_refused_before_the_directory() {
    type Set = fn(&mut TilesOptions);
    let missing: [(&str, Set); 5] = [
        ("nope", |o| o.convert.sort_key = Some("nope".into())),
        ("nope", |o| o.export.feature_id = Some("nope".into())),
        ("crop", |o| o.export.feature_id = Some("crop".into())),
        ("nope", |o| o.convert.filter = Some("nope = 1".into())),
        ("nope", |o| o.layer_column = Some("nope".into())),
    ];
    for (i, (column, set)) in missing.into_iter().enumerate() {
        for layered in [false, true] {
            let mut run = Run::new();
            run.options.layer_column = layered.then(|| "crop".into());
            set(&mut run.options);
            let e = run.prepare().unwrap_err();
            assert!(e.to_string().contains(column), "{i}: {e}");
            assert!(!run.at("out.build").exists(), "{i}");
        }
    }
    let mut run = Run::new();
    run.options.convert = zooms(4, 7);
    run.options.cell_bands = vec![CellBand::new(0, 3, CellSystem::Grid)];
    run.options.convert.accumulate = vec![crate::overview::cluster::AccumulateSpec {
        column: "nope".into(),
        op: crate::overview::cluster::AccumulateOp::Sum,
    }];
    let e = run.prepare().unwrap_err();
    assert!(e.to_string().contains("nope"), "{e}");
}

/// A corrected command replaces a build that has built nothing.
#[test]
fn other_options_replace_a_build_without_archives() {
    let mut run = Run::new();
    run.options.layer_column = Some("crop".into());
    let running = run.prepare().unwrap();
    std::fs::create_dir(run.at("out.build/plan")).unwrap();
    let coarse = running.hold(Job::Coarse).unwrap();
    drop(running);
    run.options.layer_column = None;
    let e = directory_refusal(run.prepare());
    assert!(e.contains("is running coarse"), "{e}");
    drop(coarse);
    run.prepare().unwrap();
    assert!(!run.at("out.build/plan").exists());
    run.assert_parity();
}

/// The build removes its directory, so nothing of anyone else's can be in it.
#[test]
fn a_directory_with_other_files_or_the_output_is_refused() {
    let run = Run::new();
    let dir = run.at("scratch");
    let other = dir.join(".tylertoo-overview-x");
    std::fs::create_dir_all(&other).unwrap();
    let sharded = ShardedOptions {
        shards: SHARDS,
        pivot_zoom: 6,
        dir: Some(dir.clone()),
    };
    let e = directory_refusal(prepare(
        &run.input(),
        &run.at("out"),
        &run.options,
        &sharded,
    ));
    assert!(e.contains(".tylertoo-overview-x"), "{e}");
    std::fs::remove_dir(&other).unwrap();
    let inside = dir.join("shard-0001.pmtiles");
    let refused = |output: &Path| {
        let e = prepare(&run.input(), output, &run.options, &sharded).unwrap_err();
        assert_eq!(
            crate::error::Classify::kind(&e),
            crate::error::ErrorKind::Usage
        );
        let e = e.to_string();
        assert!(e.contains("OUTPUT") && e.contains("--shard-dir"), "{e}");
    };
    refused(&inside);
    assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);

    std::fs::remove_dir(&dir).unwrap();
    refused(&dir);
    assert!(!dir.exists());
}

/// Temporary files go to a directory that the job's next run clears.
#[test]
fn a_job_clears_what_its_last_run_left() {
    let mut run = Run::new();
    let spill = run.at("spill");
    std::fs::create_dir(&spill).unwrap();
    run.options.convert.spill_dir = Some(spill.clone());
    let prepared = run.prepare().unwrap();
    let left = prepared.work_dir(Job::Coarse, &spill).unwrap();
    std::fs::write(left.join("overview"), "half").unwrap();
    std::fs::write(spill.join("mine"), "").unwrap();
    drop(prepared);
    // A rerun knows the build's files as its own, one with other options too.
    run.options.export.extent = 2048;
    run.prepare().unwrap();
    run.job(Job::Coarse).unwrap();
    let names: Vec<_> = std::fs::read_dir(&spill)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(names, ["mine"]);
}

/// A job stopped between its archive and its report has not finished.
#[test]
fn a_job_without_its_report_runs_again() {
    let run = Run::new();
    run.prepare().unwrap();
    let JobOutcome::Tiled(first) = run.job(Job::Coarse).unwrap() else {
        panic!("the coarse job tiles");
    };
    std::fs::remove_file(run.at("out.build/coarse.json")).unwrap();
    let JobOutcome::Tiled(again) = run.job(Job::Coarse).unwrap() else {
        panic!("the coarse job tiles");
    };
    assert!(first.tiles > 0);
    assert_eq!(first.tiles, again.tiles);
}

#[test]
fn a_job_refuses_an_input_that_changed_since_the_build_was_prepared() {
    for before in [vec![], vec![Job::Coarse]] {
        let run = Run::new();
        run.prepare().unwrap();
        let next = [Job::Coarse, Job::Shard(0)][before.len()];
        for job in before {
            run.job(job).unwrap();
        }
        let input = std::fs::File::options()
            .write(true)
            .open(run.at("in.parquet"))
            .unwrap();
        input
            .set_modified(std::time::SystemTime::UNIX_EPOCH)
            .unwrap();
        let e = directory_refusal(run.job(next));
        assert!(e.contains("the input has changed since"), "{e}");
    }
}

#[cfg(unix)]
#[test]
fn a_shard_that_a_signal_ended_says_so() {
    let run = Run::new();
    let killed = script("echo all is well; kill -9 $$");
    let e = build(run.prepare().unwrap(), &killed, &mut ()).unwrap_err();
    let e = e.to_string();
    assert!(e.contains("signal: 9") && !e.contains("all is well"), "{e}");
}

#[test]
fn a_program_that_is_not_tylertoo_is_refused_first() {
    let run = Run::new();
    for program in ["true", "no-such-program"] {
        let e = directory_refusal(build(run.prepare().unwrap(), &[program.into()], &mut ()));
        assert!(e.contains("does not run tylertoo"), "{e}");
    }
    assert!(!run.at("out.build/coarse.pmtiles").exists());
}
