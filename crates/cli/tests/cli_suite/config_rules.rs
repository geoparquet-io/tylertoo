//! Core's option rules fire through the CLI (#779).
//!
//! Core owns the rules (`overview::config`, `TilesOptions::validate`,
//! `PyramidOptions::validate`) and the CLI only surfaces the error. Every input
//! here is missing on purpose: a rule must fire before anything is read. The
//! Python side is `crates/python/tests/test_config.py`.
//!
//! A refused option is a usage error: exit 2, as clap's own are, and the
//! message alone, with no "... failed:" prefix naming a step that never ran.

use std::path::{Path, PathBuf};
use std::process::Command;

/// Run `tylertoo <args>` and return (exit code, stderr).
fn run_code(args: &[&str]) -> (Option<i32>, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_tylertoo"))
        .args(args)
        .output()
        .expect("run tylertoo");
    (
        out.status.code(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

/// Run `tylertoo <args>` and return (success, stderr).
fn run(args: &[&str]) -> (bool, String) {
    let (code, stderr) = run_code(args);
    (code == Some(0), stderr)
}

/// A core refusal: exit 2 and `needle`, with no step-failed prefix.
fn assert_refused(code: Option<i32>, stderr: &str, needle: &str, what: &str) {
    assert_eq!(code, Some(2), "{what}: a refused option exits 2:\n{stderr}");
    assert!(
        stderr.contains(needle),
        "{what}: expected {needle:?} in:\n{stderr}"
    );
    assert!(
        !stderr.contains("failed:"),
        "{what}: a refusal names no failed step:\n{stderr}"
    );
}

/// `tiles` with a missing input, `--max-zoom auto` (which reads the input
/// to pick a zoom) and `flags`: it must fail naming `needle` before reading
/// the input, whose absence would be the error otherwise.
fn tiles_refuses(flags: &[&str], needle: &str) {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("never-read.parquet");
    let output = dir.path().join("out.pmtiles");
    let mut argv = vec![
        "tiles",
        input.to_str().unwrap(),
        output.to_str().unwrap(),
        "--max-zoom",
        "auto",
    ];
    argv.extend_from_slice(flags);
    let (code, stderr) = run_code(&argv);
    assert_refused(code, &stderr, needle, &format!("{flags:?}"));
    assert!(
        !stderr.contains("never-read.parquet"),
        "{flags:?}: refused only after looking at the input:\n{stderr}"
    );
    assert!(!output.exists());
}

fn grid() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures/streaming/sharding-grid.parquet")
}

#[test]
fn tiles_surfaces_every_core_rule() {
    for (flags, needle) in [
        (&["--read-batch-size", "0"][..], "read-batch-size"),
        (&["--read-batch-size", "1048577"][..], "read-batch-size"),
        (
            &["--read-workers", "18446744073709551615"][..],
            "read-workers",
        ),
        // #433: the export knobs that need no file.
        (&["--tile-buffer", "257"][..], "--tile-buffer 257"),
        (&["--extent", "0"][..], "extent 0"),
        // #427: the spill directory.
        (
            &["--spill-dir", "/nonexistent/tylertoo-779"][..],
            "not an existing directory",
        ),
        (&["--point-thinning", "NaN"][..], "point-thinning"),
        (&["--simplify-factor", "NaN"][..], "simplify-factor"),
        (&["--drop-gamma", "NaN"][..], "drop-gamma"),
        // #428: a NaN class rank.
        (&["--class-rank", "c:a=nan"][..], "finite"),
        (
            &["--class-rank", "c:a=1", "--sort-key", "pop"][..],
            "mutually exclusive",
        ),
        (&["--accumulate-attribute", "pop:sum"][..], "--cluster"),
        // #827: category counts without clustering.
        (&["--cluster-categories", "kind"][..], "--cluster"),
        // #386/#443: the feature id excluded by the property selection.
        (
            &["--exclude-property", "id", "--feature-id", "id"][..],
            "--feature-id",
        ),
        // #433: the kept overview's directory.
        (
            &["--keep-overview", "/nonexistent/tylertoo-779/o.parquet"][..],
            "does not exist",
        ),
        // #803: what rule A′ cannot see.
        (
            &[
                "--generate-variable-depth-tile-pyramid",
                "--polygon-thinning",
                "0.5",
            ][..],
            "--polygon-thinning above 0",
        ),
        // #821: what a per-layer run cannot honour. The CLI reads a
        // --shard-plan before core sees it, so core's own test covers --shard.
        (
            &["--layer-column", "crop", "--keep-overview", "k.parquet"][..],
            "--layer-column cannot be combined with --keep-overview",
        ),
    ] {
        tiles_refuses(flags, needle);
    }
}

/// A column that the selection drops, or the layers route by, and another
/// option reads: refused alike whichever option it is, on both sides.
#[test]
fn a_dropped_column_that_an_option_reads_is_refused_before_the_input_is_read() {
    let readers: [&[&str]; 11] = [
        &["--sort-key", "v"],
        &["--class-rank", "v:a=1"],
        &["--magnitude-ladder", "v"],
        &["--entry-zoom", "v:1=2"],
        &["--filter", "v > 1"],
        &["--accumulate-attribute", "v:sum", "--cluster"],
        &["--cluster-categories", "v", "--cluster"],
        &["--feature-order", "v:desc"],
        &["--feature-id", "v"],
        &["--string-property", "v"],
        &["--property-min-zoom", "v:3"],
    ];
    for reader in readers {
        for selection in [["--exclude-property", "v"], ["--include-property", "w"]] {
            tiles_refuses(&[&selection[..], reader].concat(), reader[0]);
        }
        // The split runs the filter itself, before a layer drops the column.
        if reader[0] != "--filter" {
            tiles_refuses(&[&["--layer-column", "v"][..], reader].concat(), reader[0]);
        }
    }
}

/// No selection drops the geometry, so none is blamed for what it cannot do.
#[test]
fn a_selection_does_not_exclude_the_geometry() {
    let grid = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../tests/fixtures/streaming/sharding-grid.parquet"
    );
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("out");
    for (selection, filter) in [
        ("--exclude-all-properties", "geometry is null"),
        ("--exclude-property=geometry", "GEOMETRY is null"),
        ("--include-property=id", "geometry is null"),
    ] {
        let args = [
            "tiles",
            grid,
            out.to_str().unwrap(),
            selection,
            "--filter",
            filter,
        ];
        let (_, stderr) = run_code(&args);
        assert!(stderr.contains("unsupported type Binary"), "{stderr}");
    }
}

/// What one shard cannot do, or a GSD list cannot anchor.
#[test]
fn options_that_need_every_tile_or_a_zoom_are_refused_before_the_input_is_read() {
    for flags in [
        ["--preset", "tippecanoe", "--shards", "2"],
        ["--valve-scope", "zoom", "--shards", "2"],
    ] {
        tiles_refuses(
            &flags,
            "--shards cannot be combined with --valve-scope zoom",
        );
    }
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("never-read.parquet");
    let out = dir.path().join("out");
    for command in ["tiles", "overview"] {
        for ladder in [["--entry-zoom", "v:1=2"], ["--magnitude-ladder", "v"]] {
            let args = [command, missing.to_str().unwrap(), out.to_str().unwrap()];
            let args = [&args[..], &["--gsd", "5000,1000"], &ladder].concat();
            let (code, stderr) = run_code(&args);
            assert_refused(code, &stderr, ladder[0], command);
            assert!(stderr.contains("--gsd"), "{stderr}");
        }
    }
    for (zooms, named) in [
        (["--min-zoom", "3", "--max-zoom", "6"], "--pivot 3"),
        (["--min-zoom", "0", "--max-zoom", "2"], "--pivot 3"),
        (["--band", "0-3:h3", "--band", "4-6:geom"], "band 0-3:h3"),
    ] {
        let args = ["tiles", missing.to_str().unwrap(), out.to_str().unwrap()];
        let shards = ["--shards", "2", "--pivot", "3"];
        let (code, stderr) = run_code(&[&args[..], &zooms, &shards].concat());
        assert_refused(code, &stderr, named, "a pivot");
    }
}

/// #840: the options that chose the level-banded file are refused by name,
/// with a value, without one and before any input is read.
#[test]
fn overview_says_that_mode_and_cogp_compat_were_removed() {
    for (flags, option) in [
        (&["--mode", "duplicating"][..], "--mode"),
        (&["--mode=partitioning"][..], "--mode"),
        (&["--mode"][..], "--mode"),
        (&["--cogp-compat"][..], "--cogp-compat"),
        (&["--cogp-compat", "--cluster"][..], "--cogp-compat"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("never-read.parquet");
        let output = dir.path().join("o.parquet");
        let mut argv = vec![
            "overview",
            input.to_str().unwrap(),
            output.to_str().unwrap(),
        ];
        argv.extend_from_slice(flags);
        let (code, stderr) = run_code(&argv);
        let needle = format!("{option} was removed");
        assert_refused(code, &stderr, &needle, &format!("{flags:?}"));
        assert!(stderr.contains("Drop the option"), "{stderr}");
        assert!(!output.exists());
    }
    // A flag without a value takes none of the positional arguments.
    let (code, stderr) = run_code(&["overview", "--cogp-compat", "in.parquet", "o.parquet"]);
    assert_refused(code, &stderr, "--cogp-compat was removed", "before INPUT");
}

/// #767: every command that took `--coverage-fill` refuses it by name.
#[test]
fn export_commands_say_that_coverage_fill_was_removed() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("never-read.parquet");
    let output = dir.path().join("o.pmtiles");
    let (input, out) = (input.to_str().unwrap(), output.to_str().unwrap());
    let band = format!("0-2:{input}");
    for argv in [
        ["tiles", "--coverage-fill", input, out].as_slice(),
        &["tiles", input, out, "--shards", "2", "--coverage-fill"],
        &["export-pmtiles", input, out, "--coverage-fill"],
        &["pyramid", out, "--coverage-fill", "--band", &band],
    ] {
        let (code, stderr) = run_code(argv);
        assert_refused(
            code,
            &stderr,
            "--coverage-fill was removed",
            &format!("{argv:?}"),
        );
        assert!(stderr.contains("Drop the option"), "{stderr}");
        assert!(!output.exists());
    }
}

/// `export-pmtiles` and `pyramid` surface the same export rules, from the
/// one `ExportArgs` they share with `tiles`.
#[test]
fn export_and_pyramid_surface_the_export_rules() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("never-read.parquet");
    let output = dir.path().join("out.pmtiles");
    let (code, stderr) = run_code(&[
        "export-pmtiles",
        input.to_str().unwrap(),
        output.to_str().unwrap(),
        "--spill-dir",
        "/nonexistent/tylertoo-779",
    ]);
    assert_refused(code, &stderr, "not an existing directory", "export-pmtiles");

    let band = dir.path().join("band.parquet");
    std::fs::write(&band, b"never read").unwrap();
    let (code, stderr) = run_code(&[
        "pyramid",
        output.to_str().unwrap(),
        "--band",
        &format!("0-2:{}", band.to_string_lossy()),
        "--tile-buffer",
        "999",
    ]);
    assert_refused(code, &stderr, "--tile-buffer 999", "pyramid");
    assert!(!output.exists());
}

#[test]
fn unreadable_input_is_a_runtime_error() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("missing.parquet");
    let output = dir.path().join("out.pmtiles");
    let (code, stderr) = run_code(&["tiles", input.to_str().unwrap(), output.to_str().unwrap()]);
    assert_eq!(code, Some(1), "{stderr}");
    assert!(stderr.contains("missing.parquet"), "{stderr}");
    assert!(!output.exists());
}

/// #849: the tippecanoe preset sets no raw cap, and variable depth must not
/// refuse that as a `--max-tile-size 0` nobody passed.
#[test]
fn tippecanoe_preset_builds_a_variable_depth_pyramid() {
    let dir = tempfile::tempdir().unwrap();
    let output = dir.path().join("out.pmtiles");
    let (ok, stderr) = run(&[
        "tiles",
        grid().to_str().unwrap(),
        output.to_str().unwrap(),
        "--max-zoom",
        "6",
        "--preset",
        "tippecanoe",
        "--generate-variable-depth-tile-pyramid",
    ]);
    assert!(ok, "{stderr}");
    assert!(output.exists());
}

/// The output preflight is one core rule for every command (#427, #551).
#[test]
fn every_writer_refuses_a_directory_output() {
    let dir = tempfile::tempdir().unwrap();
    let out_dir = dir.path().join("out");
    std::fs::create_dir(&out_dir).unwrap();
    let band = dir.path().join("band.parquet");
    std::fs::write(&band, b"never read").unwrap();
    let out = out_dir.to_str().unwrap();
    let band_spec = format!("0-2:{}", band.to_string_lossy());
    for argv in [
        vec!["tiles", "in.parquet", out],
        vec!["export-pmtiles", "in.parquet", out],
        vec!["pyramid", out, "--band", &band_spec],
        vec!["merge", out, "a.pmtiles", "b.pmtiles"],
    ] {
        let (ok, stderr) = run(&argv);
        assert!(!ok, "{argv:?}");
        assert!(
            stderr.contains("is a directory; the output must be a PMTiles file path"),
            "{argv:?}: {stderr}"
        );
    }
}

/// Option exclusions are core's, not clap's, so the CLI and Python refuse them
/// with one message (#779).
#[test]
fn the_former_clap_exclusions_are_core_rules() {
    let dir = tempfile::tempdir().unwrap();
    let saved = dir.path().join("saved.plan");
    let reused = dir.path().join("reused.plan");
    for (flags, needle) in [
        (
            &["--magnitude-ladder", "pop", "--entry-zoom", "pop:1=2"][..],
            "--magnitude-ladder and --entry-zoom are mutually exclusive",
        ),
        (
            &["--collapse", "--no-collapse"][..],
            "--collapse, --collapse-square and --no-collapse are mutually exclusive",
        ),
        (
            &["--collapse", "--collapse-square"][..],
            "--collapse, --collapse-square and --no-collapse are mutually exclusive",
        ),
        (
            &["--collapse-square", "--no-collapse"][..],
            "--collapse, --collapse-square and --no-collapse are mutually exclusive",
        ),
        (
            &[
                "--save-plan",
                saved.to_str().unwrap(),
                "--plan",
                reused.to_str().unwrap(),
            ][..],
            "--save-plan and --plan are mutually exclusive",
        ),
    ] {
        tiles_refuses(flags, needle);
    }

    // --plan-only without --save-plan (it takes no OUTPUT).
    let (code, stderr) = run_code(&[
        "tiles",
        dir.path().join("never-read.parquet").to_str().unwrap(),
        "--plan-only",
    ]);
    assert_refused(
        code,
        &stderr,
        "--plan-only requires --save-plan",
        "--plan-only",
    );
}

/// `--tile-range` with any shard job: core's rule, which needs the shard
/// plan to know the job, so this one reads the (small) plan file.
#[test]
fn tile_range_with_a_shard_is_a_core_rule() {
    let dir = tempfile::tempdir().unwrap();
    let plan = dir.path().join("shards.json");
    let (ok, stderr) = run(&[
        "shard-plan",
        grid().to_str().unwrap(),
        "--shards",
        "2",
        "--pivot",
        "3",
        "-o",
        plan.to_str().unwrap(),
    ]);
    assert!(ok, "shard-plan failed: {stderr}");
    let output = dir.path().join("out.pmtiles");
    for role in ["0/2", "coarse"] {
        let (code, stderr) = run_code(&[
            "tiles",
            grid().to_str().unwrap(),
            output.to_str().unwrap(),
            "--shard",
            role,
            "--shard-plan",
            plan.to_str().unwrap(),
            "--tile-range",
            "5..12",
        ]);
        assert_refused(
            code,
            &stderr,
            "--tile-range cannot be combined with --shard",
            role,
        );
        assert!(!output.exists());
    }
}

/// #803: merge and pyramid refuse a variable-depth archive as a usage error,
/// since its missing tiles mean "draw the stored ancestor".
#[test]
fn merge_and_pyramid_refuse_a_variable_depth_archive() {
    let dir = tempfile::tempdir().unwrap();
    let vd = dir.path().join("vd.pmtiles");
    let vd = vd.to_str().unwrap();
    let (ok, stderr) = run(&[
        "tiles",
        grid().to_str().unwrap(),
        vd,
        "--max-zoom",
        "4",
        "--generate-variable-depth-tile-pyramid",
    ]);
    assert!(ok, "{stderr}");
    let out = dir.path().join("out.pmtiles");
    let out = out.to_str().unwrap();
    let (code, stderr) = run_code(&["merge", out, vd]);
    assert_refused(code, &stderr, "is a variable-depth archive", "merge");
    let band = format!("0-4:{vd}");
    let (code, stderr) = run_code(&["pyramid", out, "--band", &band]);
    assert_refused(code, &stderr, "is a variable-depth archive", "pyramid");
    assert!(!Path::new(out).exists());
}
