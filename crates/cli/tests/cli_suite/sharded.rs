//! `tiles --shards N` and `shard-job` (#548), and the layered fleet by hand
//! (#839), as processes.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use tylertoo_core::internal::archive_index::ArchiveIndex;

const BIN: &str = env!("CARGO_BIN_EXE_tylertoo");

fn grid() -> PathBuf {
    let grid = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures/streaming/sharding-grid.parquet");
    assert!(
        std::fs::metadata(&grid).unwrap().len() > 1000,
        "git lfs pull"
    );
    grid
}

fn tylertoo(dir: &Path, args: &str) -> (bool, String) {
    let out = Command::new(BIN)
        .current_dir(dir)
        .args(args.split_whitespace())
        .output()
        .unwrap();
    let text = [out.stdout, out.stderr].concat();
    (out.status.success(), String::from_utf8(text).unwrap())
}

fn ok(dir: &Path, args: &str) -> String {
    let (success, text) = tylertoo(dir, args);
    assert!(success, "{args}\n{text}");
    text
}

fn input() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    std::fs::copy(grid(), dir.path().join("in.parquet")).unwrap();
    dir
}

fn tiles_of(archive: &Path) -> BTreeMap<u64, Vec<u8>> {
    let index = ArchiveIndex::open(archive).unwrap();
    let refs: Vec<_> = index.tiles().map(Result::unwrap).collect();
    (refs.into_iter())
        .map(|t| (t.id, index.read_range(t.range.clone()).unwrap()))
        .collect()
}

#[test]
fn one_command_builds_the_unsharded_archive() {
    let dir = input();
    let at = |name: &str| dir.path().join(name);
    ok(dir.path(), "tiles in.parquet whole.pmtiles --max-zoom 5");
    let args = "tiles in.parquet out.pmtiles --max-zoom 5 --shards 3 --pivot 3 --report r.json";
    let said = ok(dir.path(), args);
    assert!(
        said.contains("shard-0002: ") && said.contains("Built out.pmtiles"),
        "{said}"
    );
    assert!(tiles_of(&at("whole.pmtiles")) == tiles_of(&at("out.pmtiles")));
    assert!(!at("out.pmtiles.build").exists());
    let report = std::fs::read_to_string(at("r.json")).unwrap();
    let report: serde_json::Value = serde_json::from_str(&report).unwrap();
    assert_eq!(report["jobs"].as_array().unwrap().len(), 4);
    assert_eq!(
        report["merge"]["tiles_total"],
        tiles_of(&at("whole.pmtiles")).len()
    );

    let (success, said) = tylertoo(dir.path(), args);
    assert!(!success && said.contains("--force"), "{said}");
}

/// Prepare a build of the manifest `entry` in `from`, and run its jobs elsewhere.
fn run_manifest_build(dir: &Path, entry: &Path, from: tempfile::TempDir) {
    std::fs::write(dir.join("list"), entry.to_string_lossy().into_owned()).unwrap();
    let (list, out) = (dir.join("list"), dir.join("out"));
    let prepare = format!(
        "tiles --files-from {} {} --layer-name in --max-zoom 5 --shards 2 --pivot 3 \
         --shard-prepare",
        list.to_string_lossy(),
        out.to_string_lossy()
    );
    ok(from.path(), &prepare);
    if entry.is_absolute() {
        from.close().unwrap();
    }
    let elsewhere = tempfile::tempdir().unwrap();
    for job in ["coarse", "0", "1", "merge"] {
        ok(
            elsewhere.path(),
            &format!("shard-job {}.build {job}", out.to_string_lossy()),
        );
        if job == "coarse" && entry.is_absolute() {
            // The same build, whatever the directory.
            ok(elsewhere.path(), &prepare);
        }
    }
    ok(dir, "tiles in.parquet whole.pmtiles --max-zoom 5");
    assert!(tiles_of(&dir.join("whole.pmtiles")) == tiles_of(&out));
}

#[test]
fn a_manifest_of_relative_paths_builds_from_anywhere() {
    let from = input();
    let dir = tempfile::tempdir().unwrap();
    std::fs::copy(
        from.path().join("in.parquet"),
        dir.path().join("in.parquet"),
    )
    .unwrap();
    run_manifest_build(dir.path(), Path::new("in.parquet"), from);
}

#[test]
fn a_manifest_of_absolute_paths_needs_no_directory() {
    let dir = input();
    let from = tempfile::tempdir().unwrap();
    run_manifest_build(dir.path(), &dir.path().join("in.parquet"), from);
}

/// The printed commands, run by an `sbatch` that runs what it is given.
#[cfg(unix)]
#[test]
fn the_printed_slurm_commands_build_the_archive() {
    use std::os::unix::fs::PermissionsExt;
    let dir = input();
    let at = |name: &str| dir.path().join(name);
    // A quote, a space, a dollar and a backquote for the shells to keep.
    let build = "it's $HOME `x`";
    let out = Command::new(BIN)
        .current_dir(dir.path())
        .args(["tiles", "in.parquet", "out.pmtiles", "--max-zoom", "5"])
        .args([
            "--shards",
            "2",
            "--pivot",
            "3",
            "--shard-prepare",
            "--shard-dir",
            build,
        ])
        .output()
        .unwrap();
    let said = String::from_utf8(out.stdout).unwrap();
    assert!(!at("out.pmtiles").exists());
    let commands: Vec<_> = said.lines().filter(|l| l.contains("sbatch -")).collect();
    assert_eq!(commands.len(), 3, "{said}");

    std::fs::create_dir(at("bin")).unwrap();
    std::os::unix::fs::symlink(BIN, at("bin/tylertoo")).unwrap();
    let sbatch = r#"#!/bin/bash
set -e
last=0
for arg; do
  case $arg in
    --array=0-*) last=${arg##*-} ;;
    --dependency=afterok:17) ;;
    --dependency=*) exit 9 ;;
  esac
done
for ((i = 0; i <= last; i++)); do SLURM_ARRAY_TASK_ID=$i sh -c "${@: -1}" >&2; done
echo 17
"#;
    std::fs::write(at("bin/sbatch"), sbatch).unwrap();
    std::fs::set_permissions(at("bin/sbatch"), PermissionsExt::from_mode(0o755)).unwrap();
    let path = format!(
        "{}:{}",
        at("bin").to_string_lossy(),
        std::env::var("PATH").unwrap()
    );
    let ran = Command::new("bash")
        .args(["-e", "-c", &commands.join("\n")])
        .env("PATH", path)
        .output()
        .unwrap();
    assert!(
        ran.status.success(),
        "{}",
        String::from_utf8_lossy(&ran.stderr)
    );
    ok(dir.path(), "tiles in.parquet whole.pmtiles --max-zoom 5");
    assert!(tiles_of(&at("whole.pmtiles")) == tiles_of(&at("out.pmtiles")));
    assert!(!at(build).exists());
}

/// #839: `--shard` reaches core with the range set, unlike a library call.
#[test]
fn a_layered_fleet_by_hand_builds_the_unsharded_archive() {
    let dir = input();
    let run = |args: &str| {
        let all = format!("{args} --max-zoom 5 --layer-column cell_id --filter weight<2");
        ok(dir.path(), &all)
    };
    run("tiles in.parquet whole.pmtiles");
    ok(
        dir.path(),
        "shard-plan in.parquet --shards 2 --pivot 3 -o cut.json",
    );
    let planned = run("tiles in.parquet --plan-only --save-plan only");
    assert!(
        planned.contains("layer \"") && planned.contains("--layer-column cell_id"),
        "{planned}"
    );
    run("tiles in.parquet c.pmtiles --shard coarse --shard-plan cut.json --save-plan plan");
    for i in 0..2 {
        run(&format!(
            "tiles in.parquet s{i}.pmtiles --shard {i}/2 --shard-plan cut.json --plan plan"
        ));
    }
    ok(
        dir.path(),
        "merge out.pmtiles c.pmtiles s0.pmtiles s1.pmtiles",
    );
    let at = |name: &str| tiles_of(&dir.path().join(name));
    assert!(at("whole.pmtiles") == at("out.pmtiles"));
}

/// A shard does not outlive the command that started it.
#[cfg(unix)]
#[test]
fn a_supervised_job_ends_with_its_supervisor() {
    let dir = input();
    let prepare = "tiles in.parquet out.pmtiles --max-zoom 5 --shards 2 --pivot 3 --shard-prepare";
    ok(dir.path(), prepare);
    ok(dir.path(), "shard-job out.pmtiles.build coarse");
    // A plan that never comes holds the shard.
    let plan = dir.path().join("out.pmtiles.build/plan");
    std::fs::remove_file(&plan).unwrap();
    assert!(Command::new("mkfifo")
        .arg(&plan)
        .status()
        .unwrap()
        .success());
    let mut shard = Command::new(BIN)
        .current_dir(dir.path())
        .args(["shard-job", "out.pmtiles.build", "0", "--supervised"])
        .stdin(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    std::thread::sleep(std::time::Duration::from_millis(500));
    assert!(shard.try_wait().unwrap().is_none());
    drop(shard.stdin.take());
    assert_eq!(shard.wait().unwrap().code(), Some(1));
}
