use super::*;
use crate::overview::cells::CellSystem;
use crate::overview::layer_column::shard_tests::write_world;
use crate::overview::once_shard_tests::tiles;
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
        // The data shards draw no coverage fill.
        let zooms = if self.options.export.coverage_fill {
            0..6
        } else {
            0..32
        };
        assert!(
            !differ.iter().any(|(z, ..)| zooms.contains(z)),
            "{} of {}: {differ:?}",
            differ.len(),
            whole.len()
        );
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

fn script(text: &str) -> Vec<OsString> {
    ["sh", "-c", text].map(OsString::from).to_vec()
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
}

#[test]
fn the_jobs_build_the_unsharded_archive_with_cell_zooms() {
    let mut run = Run::new();
    run.options.convert = zooms(4, 7);
    run.options.cell_bands = vec![CellBand::new(0, 3, CellSystem::Grid)];
    run.assert_parity();
}

#[test]
fn the_jobs_build_the_unsharded_archive_with_the_coverage_fill() {
    let mut run = Run::new();
    run.options.export.coverage_fill = true;
    run.assert_parity();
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
        assert!(matches!(e, TilesError::Shard(_)), "{e}");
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
    let prepared = run.prepare().unwrap();
    let failing = script("echo starting; echo boom $2 >&2; exit 3");
    let e = build(&prepared, &failing, &mut ()).unwrap_err();
    let TilesError::Sharded(ShardedError::Shards { failed, shards }) = &e else {
        panic!("{e}");
    };
    assert_eq!((failed.len(), *shards), (SHARDS, SHARDS));
    assert!(e.to_string().contains("shard 1: boom 1 (log: "), "{e}");
    assert!(failed[1].log.exists());

    // One that exits well without an archive has failed too.
    let e = build(&prepared, &script("exit 0"), &mut ()).unwrap_err();
    drop(prepared);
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
    let e = build(&run.prepare().unwrap(), &failing, &mut ()).unwrap_err();
    assert!(
        matches!(&e, TilesError::Sharded(ShardedError::Shards { failed, .. })
        if failed.len() == 1 && failed[0].shard == 1)
    );
    let still = std::fs::metadata(run.at("out.build/coarse.pmtiles")).unwrap();
    assert_eq!(coarse.modified().unwrap(), still.modified().unwrap());

    run.job(Job::Shard(1)).unwrap();
    // Nothing is left to start.
    let report = build(&run.prepare().unwrap(), &failing, &mut ()).unwrap();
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
    let prepared = run.prepare().unwrap();
    assert_eq!(prepared.build.options().convert.workers, Some(3));

    let input = run.at("in.parquet");
    let later = std::time::SystemTime::now() + std::time::Duration::from_secs(60);
    let file = std::fs::File::options().write(true).open(input).unwrap();
    file.set_modified(later).unwrap();
    let e = directory_refusal(run.prepare());
    assert!(e.contains("mtime") || e.contains("modified"), "{e}");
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
    let conflicts: [(&str, Set); 6] = [
        ("--save-plan", |o| o.convert.save_plan = Some("p".into())),
        ("--plan", |o| o.convert.plan = Some("p".into())),
        ("--keep-overview", |o| o.keep_overview = Some("k".into())),
        ("--generate-variable", |o| o.export.variable_depth = true),
        ("--gsd", |o| o.convert.levels = LevelPlan::Gsds(vec![9.0])),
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
        "shard-0000.log",
        ".tylertoo-build-x",
        "tylertoo-spool-x.tmp",
    ];
    let not = [
        "shard-x.log",
        "shard-.txt",
        "coarse",
        "in.pmtiles",
        "plans",
        "shard-1.pmtiles.bak",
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
