//! Integration test for the `tiles` facade: one-shot GeoParquet → PMTiles
//! via overview convert → export-pmtiles through a temporary file.

use std::path::Path;
use std::process::Command;

use crate::fixture;

/// PMTiles v3 archives start with the 7-byte magic "PMTiles" followed by the
/// spec version byte 3.
const PMTILES_MAGIC: &[u8] = b"PMTiles\x03";

fn tylertoo_bin() -> &'static str {
    env!("CARGO_BIN_EXE_tylertoo")
}

#[test]
fn tiles_facade_produces_valid_pmtiles() {
    let Some(fixture) = fixture::realdata("open-buildings.parquet") else {
        return;
    };

    let dir = tempfile::tempdir().expect("tempdir");
    let output = dir.path().join("out.pmtiles");

    let run = Command::new(tylertoo_bin())
        .args([
            "tiles",
            fixture.to_str().unwrap(),
            output.to_str().unwrap(),
            "--min-zoom",
            "0",
            "--max-zoom",
            "7",
        ])
        .output()
        .expect("run tylertoo tiles");
    assert!(
        run.status.success(),
        "tiles facade exited with {}: {}",
        run.status,
        String::from_utf8_lossy(&run.stderr)
    );
    // The buildings hold 1.5 placeholders of area at z6, spread too thin.
    let stdout = String::from_utf8_lossy(&run.stdout);
    assert!(
        stdout.contains(
            "z0, z1, z2, z3, z4, z5, z6 declared but empty: too little polygon area in any \
             one spot to draw a placeholder there"
        ),
        "{stdout}"
    );

    let bytes = std::fs::read(&output).expect("read output pmtiles");
    assert!(
        bytes.len() > PMTILES_MAGIC.len(),
        "output PMTiles is suspiciously small ({} bytes)",
        bytes.len()
    );
    assert_eq!(
        &bytes[..PMTILES_MAGIC.len()],
        PMTILES_MAGIC,
        "output does not start with the PMTiles v3 magic"
    );

    // The intermediate overview file must not be left behind next to the
    // output (NamedTempFile drop guard).
    let leftovers: Vec<_> = std::fs::read_dir(dir.path())
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_string_lossy().contains("overview"))
        .collect();
    assert!(
        leftovers.is_empty(),
        "temporary overview file leaked: {leftovers:?}"
    );
}

/// #444: `--max-zoom auto` estimates the finest zoom from the input's
/// feature extents/spacing instead of taking a literal number, builds the
/// archive to exactly that zoom, and logs the evidence that drove the pick.
#[test]
fn tiles_facade_accepts_max_zoom_auto() {
    let Some(fixture) = fixture::realdata("open-buildings.parquet") else {
        return;
    };

    let dir = tempfile::tempdir().expect("tempdir");
    let output = dir.path().join("auto.pmtiles");

    let result = Command::new(tylertoo_bin())
        .args([
            "tiles",
            fixture.to_str().unwrap(),
            output.to_str().unwrap(),
            "--min-zoom",
            "0",
            "--max-zoom",
            "auto",
        ])
        .output()
        .expect("run tylertoo tiles --max-zoom auto");
    assert!(
        result.status.success(),
        "tiles --max-zoom auto exited with {}: {}",
        result.status,
        String::from_utf8_lossy(&result.stderr)
    );

    let bytes = std::fs::read(&output).expect("read output pmtiles");
    assert_eq!(&bytes[..PMTILES_MAGIC.len()], PMTILES_MAGIC);

    // PMTiles v3 header: byte 101 is the archive's max zoom. open-buildings
    // (~30m buildings, ~23m apart) pins to z14 (see the core
    // `real_fixtures_choose_pinned_zooms` characterization).
    assert_eq!(bytes[101], 14, "auto-chosen max zoom in the archive header");

    let stderr = String::from_utf8_lossy(&result.stderr);
    assert!(
        stderr.contains("--max-zoom auto: chose z14"),
        "expected the auto-zoom evidence to be logged, got: {stderr}"
    );
}

/// #444 review: a `--min-zoom` above auto's z16 ceiling is a clean error
/// before any input is read, not a `clamp` panic.
#[test]
fn tiles_facade_max_zoom_auto_rejects_min_zoom_above_ceiling() {
    let Some(fixture) = fixture::realdata("open-buildings.parquet") else {
        return;
    };
    let dir = tempfile::tempdir().expect("tempdir");
    let output = dir.path().join("auto.pmtiles");
    let result = Command::new(tylertoo_bin())
        .args([
            "tiles",
            fixture.to_str().unwrap(),
            output.to_str().unwrap(),
            "--min-zoom",
            "17",
            "--max-zoom",
            "auto",
        ])
        .output()
        .expect("run tylertoo tiles");
    assert!(!result.status.success());
    let stderr = String::from_utf8_lossy(&result.stderr);
    assert!(
        stderr.contains("--min-zoom 17") && !stderr.contains("panicked"),
        "expected a clean min-zoom error, got: {stderr}"
    );
}

/// An out-of-range or garbled `--max-zoom` value that isn't `auto` still
/// fails clap parsing immediately, before any input is touched.
#[test]
fn tiles_facade_rejects_garbled_max_zoom() {
    let dir = tempfile::tempdir().expect("tempdir");
    let output = dir.path().join("out.pmtiles");

    let result = Command::new(tylertoo_bin())
        .args([
            "tiles",
            "/nonexistent/input.parquet",
            output.to_str().unwrap(),
            "--max-zoom",
            "not-a-number",
        ])
        .output()
        .expect("run tylertoo tiles");
    assert!(!result.status.success());
    let stderr = String::from_utf8_lossy(&result.stderr);
    assert!(
        stderr.contains("--max-zoom") && stderr.contains("auto"),
        "error should mention --max-zoom and the auto option, got: {stderr}"
    );
}

#[test]
fn bare_invocation_rewrites_to_tiles() {
    let Some(fixture) = fixture::realdata("road-detections.parquet") else {
        return;
    };

    let dir = tempfile::tempdir().expect("tempdir");
    let output = dir.path().join("bare.pmtiles");

    // No `tiles` subcommand: the backward-compatible bare form.
    let status = Command::new(tylertoo_bin())
        .args([
            fixture.to_str().unwrap(),
            output.to_str().unwrap(),
            "--max-zoom",
            "5",
        ])
        .status()
        .expect("run tylertoo (bare)");
    assert!(status.success(), "bare invocation exited with {status}");

    let bytes = std::fs::read(&output).expect("read output pmtiles");
    assert_eq!(&bytes[..PMTILES_MAGIC.len()], PMTILES_MAGIC);
}

/// #314: `tiles --keep-overview PATH` retains the intermediate overview at
/// PATH, logs its path + size, and produces a PMTiles archive byte-identical
/// to running the two-step `overview` → `export-pmtiles` chain by hand.
#[test]
fn tiles_keep_overview_retains_and_matches_two_step() {
    let Some(fixture) = fixture::realdata("open-buildings.parquet") else {
        return;
    };

    let dir = tempfile::tempdir().expect("tempdir");
    let one_step_out = dir.path().join("one-step.pmtiles");
    let kept_overview = dir.path().join("kept-overview.parquet");

    // One-shot with --keep-overview (fixed layer name so both runs match).
    let output = Command::new(tylertoo_bin())
        .args([
            "tiles",
            fixture.to_str().unwrap(),
            one_step_out.to_str().unwrap(),
            "--max-zoom",
            "5",
            "--layer-name",
            "parity",
            "--keep-overview",
            kept_overview.to_str().unwrap(),
        ])
        .output()
        .expect("run tylertoo tiles --keep-overview");
    assert!(
        output.status.success(),
        "tiles --keep-overview exited with {}: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );

    // The intermediate is retained and is a parquet file.
    let overview_bytes = std::fs::read(&kept_overview).expect("kept overview must exist");
    assert_eq!(&overview_bytes[..4], b"PAR1", "kept overview is parquet");

    // The disk cost is not silent: path + size are logged.
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("intermediate overview:")
            && stdout.contains("kept-overview.parquet")
            && stdout.contains("retained"),
        "stdout should name the intermediate's path, size, and fate: {stdout}"
    );

    // Two-step by hand: overview (same zooms) → export-pmtiles.
    let two_step_overview = dir.path().join("two-step-overview.parquet");
    let two_step_out = dir.path().join("two-step.pmtiles");
    let status = Command::new(tylertoo_bin())
        .args([
            "overview",
            fixture.to_str().unwrap(),
            two_step_overview.to_str().unwrap(),
            "--max-zoom",
            "5",
        ])
        .status()
        .expect("run tylertoo overview");
    assert!(status.success(), "overview exited with {status}");
    // #380: `tiles` declares the requested zoom range in the archive header
    // even when the coarsest levels generalized to nothing and were omitted
    // from the overview; the two-step chain has to be told that minimum,
    // since the overview file does not remember what was requested.
    let status = Command::new(tylertoo_bin())
        .args([
            "export-pmtiles",
            two_step_overview.to_str().unwrap(),
            two_step_out.to_str().unwrap(),
            "--layer-name",
            "parity",
            "--min-zoom",
            "0",
        ])
        .status()
        .expect("run tylertoo export-pmtiles");
    assert!(status.success(), "export-pmtiles exited with {status}");

    // PMTiles export is byte-deterministic, so the acceptance bar is exact
    // byte identity between the one-step and two-step outputs.
    let one_step = std::fs::read(&one_step_out).expect("read one-step pmtiles");
    let two_step = std::fs::read(&two_step_out).expect("read two-step pmtiles");
    assert_eq!(&one_step[..8], PMTILES_MAGIC);
    assert_eq!(
        one_step, two_step,
        "one-step --keep-overview PMTiles must be byte-identical to the two-step chain"
    );
}

/// `tiles`, `tiles --keep-overview` and `overview` then `export-pmtiles` read
/// three different files (one in input order, two grouped by zoom) and make
/// the same archive: merged polygons, lines, and clustered points.
#[test]
fn the_three_ways_to_make_tiles_agree() {
    type Case = (Option<std::path::PathBuf>, u8, &'static [&'static str]);
    let cases: [Case; 3] = [
        (fixture::realdata("ftw-moldova-z10.parquet"), 6, &[]),
        (
            fixture::realdata("road-detections.parquet"),
            10,
            &["--profile", "bounded"],
        ),
        // 9,598 points, 2 clusters at z0; committed, like the golden files.
        (
            Some(fixture::golden("../variable-depth/points.parquet")),
            6,
            &["--cluster"],
        ),
    ];
    for (input, max_zoom, flags) in cases {
        let Some(input) = input else {
            continue;
        };
        let dir = tempfile::tempdir().expect("tempdir");
        let path = |name: &str| dir.path().join(name).to_str().unwrap().to_owned();
        let zoom = max_zoom.to_string();
        let run = |args: &[&str]| {
            let output = Command::new(tylertoo_bin())
                .args(args)
                .output()
                .expect("run tylertoo");
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(output.status.success(), "{args:?}: {stderr}");
        };
        let input = input.to_str().unwrap();
        let convert = [&["--min-zoom", "0", "--max-zoom", &zoom], flags].concat();
        let layer = ["--layer-name", "x"];
        let (plain, kept, two_step) = (path("plain"), path("kept"), path("two-step"));
        run(&[&["tiles", input, &plain], &convert[..], &layer].concat());
        let keep = path("kept.parquet");
        let keep = ["--keep-overview", &keep];
        run(&[&["tiles", input, &kept], &convert[..], &layer, &keep].concat());
        let overview = path("overview.parquet");
        run(&[&["overview", input, &overview], &convert[..]].concat());
        run(&[
            &["export-pmtiles", &overview, &two_step],
            &layer[..],
            &["--min-zoom", "0"],
        ]
        .concat());
        let read = |path: &str| std::fs::read(path).expect("read the archive");
        let expected = read(&plain);
        assert!(
            read(&kept) == expected,
            "{input} {flags:?}: --keep-overview"
        );
        assert!(read(&two_step) == expected, "{input} {flags:?}: two steps");
    }
}

/// #314: a nonexistent --keep-overview directory fails fast with an error
/// naming the flag, before any conversion work.
#[test]
fn tiles_keep_overview_rejects_missing_directory() {
    let dir = tempfile::tempdir().expect("tempdir");
    let input = dir.path().join("in.parquet");
    std::fs::write(&input, b"not really parquet").unwrap();

    let output = Command::new(tylertoo_bin())
        .args([
            "tiles",
            input.to_str().unwrap(),
            dir.path().join("out.pmtiles").to_str().unwrap(),
            "--keep-overview",
            "/nonexistent/tylertoo-314/ov.parquet",
        ])
        .output()
        .expect("run tylertoo tiles");
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("keep-overview") && stderr.contains("/nonexistent/tylertoo-314"),
        "error should name the flag and path, got: {stderr}"
    );
}

/// #272: `--spill-dir` parses on both convert subcommands and reaches
/// `ConvertOptions` — a nonexistent directory is rejected by core option
/// validation (which runs before any input I/O, so no fixture is needed).
#[test]
fn spill_dir_flag_reaches_convert_options() {
    let dir = tempfile::tempdir().expect("tempdir");
    let input = dir.path().join("in.parquet");
    std::fs::write(&input, b"not really parquet").unwrap();

    for subcommand in ["overview", "tiles"] {
        let out = dir.path().join(format!("{subcommand}-out"));
        let output = Command::new(tylertoo_bin())
            .args([
                subcommand,
                input.to_str().unwrap(),
                out.to_str().unwrap(),
                "--spill-dir",
                "/nonexistent/tylertoo-spill-dir-272",
            ])
            .output()
            .expect("run tylertoo");
        assert!(
            !output.status.success(),
            "{subcommand}: nonexistent --spill-dir must be rejected"
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("spill-dir") && stderr.contains("/nonexistent/tylertoo-spill-dir-272"),
            "{subcommand}: error should name the option and path, got: {stderr}"
        );
    }
}

/// #386: on `tiles` the property selection is applied at convert, so an
/// excluded column is gone from the intermediate before export gets to sort
/// on it. `export-pmtiles` rejects `--feature-order X --exclude-property X`
/// outright; `tiles` must do the same, up front, rather than run the whole
/// convert and then quietly fall back to input order. Checked before any
/// input I/O, so no fixture is needed and nothing is written.
#[test]
fn tiles_rejects_feature_order_on_an_excluded_property() {
    let dir = tempfile::tempdir().expect("tempdir");
    let input = dir.path().join("in.parquet");
    std::fs::write(&input, b"not really parquet").unwrap();
    let out = dir.path().join("out.pmtiles");

    let output = Command::new(tylertoo_bin())
        .args([
            "tiles",
            input.to_str().unwrap(),
            out.to_str().unwrap(),
            "--exclude-property",
            "id",
            "--feature-order",
            "id",
        ])
        .output()
        .expect("run tylertoo tiles");
    assert!(
        !output.status.success(),
        "--feature-order on an excluded property must be rejected"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains(
            "property \"id\" is excluded but --feature-order reads it; keep it in the \
             selection or drop the knob"
        ),
        "error should use the export wording, got: {stderr}"
    );
    assert!(!out.exists(), "no output must be written");
    let leftovers: Vec<_> = std::fs::read_dir(dir.path())
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n != "in.parquet")
        .collect();
    assert!(
        leftovers.is_empty(),
        "nothing else must be written: {leftovers:?}"
    );
}

/// #443: same reasoning as `tiles_rejects_feature_order_on_an_excluded_property`
/// above, for `--feature-id`: the column must physically survive the convert
/// step's property selection to reach the export that moves it to the MVT
/// feature id, so `tiles --exclude-property X --feature-id X` is rejected up
/// front rather than silently falling back to the tile-local index.
#[test]
fn tiles_rejects_feature_id_on_an_excluded_property() {
    let dir = tempfile::tempdir().expect("tempdir");
    let input = dir.path().join("in.parquet");
    std::fs::write(&input, b"not really parquet").unwrap();
    let out = dir.path().join("out.pmtiles");

    let output = Command::new(tylertoo_bin())
        .args([
            "tiles",
            input.to_str().unwrap(),
            out.to_str().unwrap(),
            "--exclude-property",
            "id",
            "--feature-id",
            "id",
        ])
        .output()
        .expect("run tylertoo tiles");
    assert!(
        !output.status.success(),
        "--feature-id on an excluded property must be rejected"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains(
            "property \"id\" is excluded but --feature-id reads it; keep it in the \
             selection or drop the flag"
        ),
        "error should name the flag and column, got: {stderr}"
    );
    assert!(!out.exists(), "no output must be written");
}

/// #443 (S3a): an `--accumulate-attribute` on the `--feature-id` column
/// would give each cluster a summed/averaged id -- the id of no feature --
/// so the facade rejects the pairing before running the convert.
#[test]
fn tiles_rejects_feature_id_on_an_accumulated_column() {
    let dir = tempfile::tempdir().expect("tempdir");
    let input = dir.path().join("in.parquet");
    std::fs::write(&input, b"not really parquet").unwrap();
    let out = dir.path().join("out.pmtiles");

    let output = Command::new(tylertoo_bin())
        .args([
            "tiles",
            input.to_str().unwrap(),
            out.to_str().unwrap(),
            "--cluster",
            "--accumulate-attribute",
            "id:sum",
            "--feature-id",
            "id",
        ])
        .output()
        .expect("run tylertoo tiles");
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("--feature-id column \"id\" is also --accumulate-attribute id:sum"),
        "error should name both flags, got: {stderr}"
    );
    assert!(!out.exists(), "no output must be written");
}

/// #551: `tiles` refuses to clobber an existing output unless `-f/--force`
/// is given, matching `pyramid`/`merge`/`shard-plan`.
#[test]
fn tiles_refuses_existing_output_without_force_and_overwrites_with_it() {
    let Some(fixture) = fixture::realdata("road-detections.parquet") else {
        return;
    };

    let dir = tempfile::tempdir().expect("tempdir");
    let output = dir.path().join("out.pmtiles");
    std::fs::write(&output, b"stale, not a real archive").expect("seed stale output");

    let without_force = Command::new(tylertoo_bin())
        .args([
            "tiles",
            fixture.to_str().unwrap(),
            output.to_str().unwrap(),
            "--max-zoom",
            "3",
        ])
        .output()
        .expect("run tylertoo tiles");
    assert!(
        !without_force.status.success(),
        "tiles must refuse to overwrite an existing output without --force"
    );
    let stderr = String::from_utf8_lossy(&without_force.stderr);
    assert!(
        stderr.contains("--force"),
        "error should point at --force, got: {stderr}"
    );
    assert_eq!(
        std::fs::read(&output).unwrap(),
        b"stale, not a real archive",
        "the existing output must be left untouched when the run is refused"
    );

    let with_force = Command::new(tylertoo_bin())
        .args([
            "tiles",
            fixture.to_str().unwrap(),
            output.to_str().unwrap(),
            "--max-zoom",
            "3",
            "-f",
        ])
        .status()
        .expect("run tylertoo tiles -f");
    assert!(
        with_force.success(),
        "tiles -f should overwrite existing output"
    );

    let bytes = std::fs::read(&output).expect("read output pmtiles");
    assert_eq!(&bytes[..PMTILES_MAGIC.len()], PMTILES_MAGIC);
}

/// An existing *directory* at the output path is refused up front, even with
/// `-f`: the final rename can never replace it, so the run must not spend a
/// whole convert + export before failing (#557 review).
#[test]
fn tiles_refuses_a_directory_output_even_with_force() {
    let Some(fixture) = fixture::realdata("road-detections.parquet") else {
        return;
    };

    let dir = tempfile::tempdir().expect("tempdir");
    let output = dir.path().join("out.pmtiles");
    std::fs::create_dir(&output).expect("create directory at output path");

    let run = Command::new(tylertoo_bin())
        .args([
            "tiles",
            fixture.to_str().unwrap(),
            output.to_str().unwrap(),
            "--max-zoom",
            "3",
            "-f",
        ])
        .output()
        .expect("run tylertoo tiles -f");
    assert!(
        !run.status.success(),
        "tiles must refuse a directory output"
    );
    let stderr = String::from_utf8_lossy(&run.stderr);
    assert!(stderr.contains("is a directory"), "got: {stderr}");
    assert!(
        !stderr.contains("Generating") && !stderr.contains("Converting"),
        "should bail before any work, got: {stderr}"
    );
    assert!(output.is_dir(), "the directory must be left alone");
}

/// #452: `-q/--quiet` leaves warnings and errors only. The default run logs
/// the auto-zoom choice at INFO and prints a summary on stdout (see
/// `tiles_facade_accepts_max_zoom_auto`); with `-q` both are gone, from
/// either side of the subcommand and on the bare form. The archive is still
/// written.
#[test]
fn quiet_silences_info_logs_and_the_summary() {
    let Some(fixture) = fixture::realdata("open-buildings.parquet") else {
        return;
    };
    let dir = tempfile::tempdir().expect("tempdir");
    let fixture = fixture.to_str().unwrap();
    for (i, args) in [
        vec!["-q", "tiles"],
        vec!["tiles", "--quiet"],
        vec!["-q"], // bare form
    ]
    .into_iter()
    .enumerate()
    {
        let output = dir.path().join(format!("quiet-{i}.pmtiles"));
        let result = Command::new(tylertoo_bin())
            .args(&args)
            .args([fixture, output.to_str().unwrap(), "--max-zoom", "auto"])
            .env_remove("RUST_LOG")
            .env("TYLERTOO_DHAT", "off")
            .output()
            .expect("run tylertoo -q");
        let stderr = String::from_utf8_lossy(&result.stderr);
        assert!(result.status.success(), "{args:?}: {stderr}");
        assert!(
            output.exists(),
            "{args:?}: the archive must still be written"
        );
        assert!(
            result.stdout.is_empty(),
            "{args:?}: no summary under --quiet, got: {}",
            String::from_utf8_lossy(&result.stdout)
        );
        assert!(
            !stderr.contains("INFO"),
            "{args:?}: no INFO lines under --quiet, got: {stderr}"
        );
    }
}

/// #452: `-q` caps the level even when `RUST_LOG` asks for more.
#[test]
fn quiet_wins_over_rust_log() {
    let Some(fixture) = fixture::realdata("open-buildings.parquet") else {
        return;
    };
    let dir = tempfile::tempdir().expect("tempdir");
    let output = dir.path().join("quiet.pmtiles");
    let result = Command::new(tylertoo_bin())
        .args(["-q", fixture.to_str().unwrap(), output.to_str().unwrap()])
        .args(["--max-zoom", "auto"])
        .env("RUST_LOG", "debug")
        .env("TYLERTOO_DHAT", "off")
        .output()
        .expect("run tylertoo -q");
    let stderr = String::from_utf8_lossy(&result.stderr);
    assert!(result.status.success(), "{stderr}");
    assert!(
        !stderr.contains("INFO") && !stderr.contains("DEBUG"),
        "got: {stderr}"
    );
}

/// #452: `-q` and `tiles -v` contradict each other: a usage error (exit 2).
#[test]
fn quiet_and_verbose_are_a_usage_error() {
    let dir = tempfile::tempdir().expect("tempdir");
    let input = dir.path().join("in.parquet");
    let output = dir.path().join("out.pmtiles");
    let result = Command::new(tylertoo_bin())
        .args(["-q", "tiles", "-v"])
        .args([input.to_str().unwrap(), output.to_str().unwrap()])
        .output()
        .expect("run tylertoo -q -v");
    let stderr = String::from_utf8_lossy(&result.stderr);
    assert_eq!(result.status.code(), Some(2), "{stderr}");
    assert!(
        stderr.contains("--quiet") && stderr.contains("--verbose"),
        "{stderr}"
    );
    assert!(
        stderr.contains("Usage: tylertoo tiles"),
        "the usage line is the subcommand's: {stderr}"
    );
}

/// #821: `--layer-column` builds one layer per value and reports each.
#[test]
fn tiles_layer_column_reports_each_layer() {
    let Some(fixture) = fixture::realdata("open-buildings.parquet") else {
        return;
    };
    let dir = tempfile::tempdir().expect("tempdir");
    let output = dir.path().join("out.pmtiles");
    let report = dir.path().join("report.json");

    let out = Command::new(tylertoo_bin())
        .args([
            "tiles",
            fixture.to_str().unwrap(),
            output.to_str().unwrap(),
            "--max-zoom",
            "6",
            "--layer-column",
            "bf_source",
            "--report",
            report.to_str().unwrap(),
        ])
        .output()
        .expect("run tylertoo tiles");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        stdout.contains("microsoft") && stdout.contains("osm"),
        "{stdout}"
    );

    let report: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&report).unwrap()).unwrap();
    assert_eq!(report["layer_column"], "bf_source");
    let rows: Vec<(&str, u64)> = report["layers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|l| {
            (
                l["layer"].as_str().unwrap(),
                l["input_rows"].as_u64().unwrap(),
            )
        })
        .collect();
    assert_eq!(rows, [("microsoft", 961), ("osm", 39)]);
    assert!(report["layers"][0]["convert"].is_object());
    assert!(report["layers"][0]["export"].is_object());
}

/// #939: every way to make tiles says once what the size limit cost it, over
/// all layers.
#[test]
fn a_build_says_once_what_the_size_limit_cost() {
    let Some(fixture) = fixture::realdata("open-buildings.parquet") else {
        return;
    };
    let dir = tempfile::tempdir().expect("tempdir");
    let output = dir.path().join("out.pmtiles");
    let kept = dir.path().join("kept.parquet");
    let (input, output) = (fixture.to_str().unwrap(), output.to_str().unwrap());
    let kept = kept.to_str().unwrap();
    let bands = ["a", "b"].map(|layer| format!("9-10:{input}:{layer}"));
    let tiles = ["tiles", input, output, "--max-zoom", "10"];
    let layers = [&tiles[..], &["--layer-column", "bf_source"]].concat();
    let sharded = [&tiles[..], &["--shards", "2", "--pivot", "9"]].concat();
    let pyramid = vec!["pyramid", output, "--band", &bands[0], "--band", &bands[1]];
    let tiles = [&tiles[..], &["--keep-overview", kept]].concat();
    let export = vec!["export-pmtiles", kept, output];
    for argv in [tiles, export, layers, sharded, pyramid] {
        let out = Command::new(tylertoo_bin())
            .args(&argv)
            .args(["--max-compressed-tile-size", "3000", "--force"])
            .output()
            .expect("run tylertoo");
        let text = [out.stdout, out.stderr].concat();
        let text = String::from_utf8_lossy(&text);
        assert!(out.status.success(), "{text}");
        let said = text.matches("To hold the tile size limit").count();
        assert_eq!(said, 1, "{argv:?}: {text}");
    }
}

/// #873: tiles the size valve leaves over the cap are listed in the report,
/// largest first and bounded. A remaining merged feature over the cap is
/// reported after extent reduction and the drop backstop.
#[test]
fn tiles_left_over_the_cap_are_listed_and_the_warning_explains_the_floor() {
    let Some(fixture) = fixture::realdata("ftw-moldova-z10.parquet") else {
        return;
    };
    let dir = tempfile::tempdir().expect("tempdir");
    let run = |valve: &str| {
        let output = dir.path().join(format!("{valve}.pmtiles"));
        let report = dir.path().join(format!("{valve}.json"));
        let out = Command::new(tylertoo_bin())
            .args([
                "tiles",
                fixture.to_str().unwrap(),
                output.to_str().unwrap(),
                "--max-zoom",
                "10",
                "--max-compressed-tile-size",
                "60",
                "--size-valve",
                valve,
                "--report",
                report.to_str().unwrap(),
            ])
            .output()
            .expect("run tylertoo tiles");
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(out.status.success(), "{text}");
        let report: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&report).unwrap()).unwrap();
        let stats = Command::new(tylertoo_bin())
            .args(["stats", "--json", "--largest", "1000"])
            .arg(&output)
            .output()
            .expect("run tylertoo stats");
        assert!(stats.status.success());
        let stats: serde_json::Value = serde_json::from_slice(&stats.stdout).unwrap();
        (text, report, stats)
    };
    for valve in ["merge", "drop"] {
        let (text, report, stats) = run(valve);
        let over = report["export"]["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .find(|d| d["kind"] == "tiles_over_limit")
            .unwrap_or_else(|| panic!("{valve}: no tiles_over_limit diagnostic"));
        // Only the compressed cap binds here, so every tile over 60 stored
        // bytes is one the valve left over it: the list is the archive's
        // largest tiles, as `stats` ranks them, cut at ten.
        let expected: Vec<&serde_json::Value> = stats["largest"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|t| t["bytes"].as_u64().unwrap() > 60)
            .collect();
        assert_eq!(over["count"].as_u64().unwrap(), expected.len() as u64);
        assert!(
            expected.len() > 10,
            "{valve}: the cap must leave >10 tiles over"
        );
        let listed: Vec<&serde_json::Value> = over["largest"].as_array().unwrap().iter().collect();
        assert_eq!(listed, expected[..10], "{valve}");
        let first = &listed[0];
        let warning = format!(
            "{} tile(s) still over the size limit, written as is; \
             largest: z{}/{}/{} ({} B compressed)",
            expected.len(),
            first["z"],
            first["x"],
            first["y"],
            first["bytes"]
        );
        assert!(
            text.contains(&warning),
            "{valve}: {warning:?} not in\n{text}"
        );
        // Every tile here holds merged features under merge, but for the one
        // field of z0, which has none to merge with. None under drop.
        let merged = over["merged_tiles"].as_u64().unwrap();
        assert_eq!(
            merged,
            if valve == "merge" {
                expected.len() as u64 - 1
            } else {
                0
            }
        );
        let hint = format!(
            "; {merged} of them hold a single merged feature over the cap at the extent floor"
        );
        assert_eq!(text.contains(&hint), valve == "merge", "{valve}: {text}");
    }
}

/// A pool's cost grows with the square of its width, so a count far past the
/// cores, from the flag or the environment, used to run for minutes.
#[test]
fn an_absurd_worker_count_finishes_with_the_same_archive() {
    let dir = tempfile::tempdir().unwrap();
    let input = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures/streaming/sharding-grid.parquet");
    let build = |name: &str, workers: &str, env: &str| {
        let out = dir.path().join(name);
        let run = Command::new(env!("CARGO_BIN_EXE_tylertoo"))
            .args(["tiles", input.to_str().unwrap(), out.to_str().unwrap()])
            .args(["--max-zoom", "4"])
            .args(workers.split_whitespace())
            .env("RAYON_NUM_THREADS", env)
            .output()
            .unwrap();
        let log = String::from_utf8_lossy(&run.stderr).into_owned();
        assert!(run.status.success(), "{log}");
        (std::fs::read(out).unwrap(), log)
    };
    let (two, log) = build("two", "--workers 2", "");
    assert!(!log.contains("workers is far more"), "{log}");
    for (name, workers, env) in [("flag", "--workers 100000", ""), ("env", "", "100000")] {
        let (many, log) = build(name, workers, env);
        assert!(two == many, "{name}");
        assert!(log.contains("100000 workers is far more"), "{name}: {log}");
    }
}
