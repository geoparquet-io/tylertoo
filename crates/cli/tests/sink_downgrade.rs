//! #626: `--profile auto`'s mid-pass Ram→Spill downgrade, end to end.
//!
//! The input is built so the up-front estimate keeps the pass-2 sinks in RAM
//! and only the rows that arrive late make them too big: point geometry
//! (which is all the up-front estimate can see) with an empty `name` on the
//! first rows and a 4 KiB `name` on the rest. Under a
//! `TYLERTOO_AUTO_MEM_LIMIT_BYTES` that leaves the sinks a small allowance,
//! the run must start in RAM, notice the
//! heavy tail while it is being buffered, and downgrade to spill — and the
//! output must still be byte-identical to a `--profile bounded` run, because
//! the backing choice never touches output bytes.
//!
//! A subprocess test for the reason `profile_json_dump.rs` gives: both
//! `TYLERTOO_AUTO_MEM_LIMIT_BYTES` and `TYLERTOO_PROFILE_JSON` are process
//! globals, so they are set only in the child's environment.
#![expect(
    clippy::disallowed_methods,
    reason = "#779: trusted fixture construction"
)] // #779: test code; reads and writes its own trusted fixtures

use std::path::Path;
use std::process::Command;
use std::sync::Arc;

use arrow_array::{ArrayRef, BinaryArray, Int64Array, RecordBatch, StringArray};
use arrow_schema::{DataType, Field, Schema};
use tylertoo_io::test_support::ArrowWriter;
use tylertoo_io::test_support::{EnabledStatistics, WriterProperties};

#[path = "../../../tests/support/fixture.rs"]
mod fixture;

/// Input rows. Small enough to run in a few seconds, and read in
/// [`READ_BATCH_ROWS`]-row batches so the light head alone spans far more
/// than the 64 output batches an earlier fixed-size sample window covered.
const ROWS: usize = 40_000;
/// Leading rows with an empty `name`: light enough that the rate measured
/// over them projects the whole buffered set under the budget.
const LIGHT_HEAD_ROWS: usize = 16_000;
/// Bytes of `name` on every row after the head: the whole skewed pass
/// buffers ~81 MB, past the budget.
const HEAVY_NAME_BYTES: usize = 4_096;
/// Pass-2 read batch size, in rows.
const READ_BATCH_ROWS: &str = "256";
/// `TYLERTOO_AUTO_MEM_LIMIT_BYTES` for the `auto` run. The sinks get what
/// the run's allowance (60% of it) has left after the writer's encodes and
/// the pass-2 read-ahead and window (#716, #788, #791): ~65 MB here, between
/// what the light input projects (~22 MB) and the ~81 MB the skewed run
/// buffers once its levels share each input batch's rows and geometries
/// (#852).
/// The margins assume 4 encode threads (`min(threads, 4)` grants), so
/// `run_overview` pins `RAYON_NUM_THREADS=4`: a 3-core macOS runner would
/// otherwise grant 3 and leave the sinks too much.
const MEM_LIMIT_BYTES: &str = "150000000";

fn tylertoo_bin() -> &'static str {
    env!("CARGO_BIN_EXE_tylertoo")
}

/// A deterministic spread of points over the world, as WKB with GeoParquet
/// 1.1 `geo` metadata: an `id`, and a `name` that is empty on the first
/// `light_rows` rows and heavy on the rest.
fn write_points(path: &Path, light_rows: usize) {
    let wkb = |x: f64, y: f64| -> Vec<u8> {
        let mut out = Vec::with_capacity(21);
        out.push(1u8); // little endian
        out.extend_from_slice(&1u32.to_le_bytes()); // Point
        out.extend_from_slice(&x.to_le_bytes());
        out.extend_from_slice(&y.to_le_bytes());
        out
    };
    // A fixed LCG, so the fixture is identical on every run and platform.
    let mut state: u64 = 0x2545_f491_4f6c_dd1d;
    let mut next = || {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (state >> 11) as f64 / (1u64 << 53) as f64
    };
    let geoms: Vec<Vec<u8>> = (0..ROWS)
        .map(|_| wkb(-179.0 + 358.0 * next(), -80.0 + 160.0 * next()))
        .collect();
    let heavy = "x".repeat(HEAVY_NAME_BYTES);
    let names: Vec<&str> = (0..ROWS)
        .map(|i| if i < light_rows { "" } else { heavy.as_str() })
        .collect();

    let schema = Arc::new(Schema::new(vec![
        Field::new("id", DataType::Int64, false),
        Field::new("name", DataType::Utf8, false),
        Field::new("geometry", DataType::Binary, false),
    ]));
    let batch = RecordBatch::try_new(
        schema.clone(),
        vec![
            Arc::new(Int64Array::from_iter_values(0..ROWS as i64)) as ArrayRef,
            Arc::new(StringArray::from(names)),
            Arc::new(BinaryArray::from(
                geoms.iter().map(Vec::as_slice).collect::<Vec<_>>(),
            )),
        ],
    )
    .expect("skewed batch");
    let geo = serde_json::json!({
        "version": "1.1.0",
        "primary_column": "geometry",
        "columns": {"geometry": {
            "encoding": "WKB",
            "geometry_types": ["Point"],
            "crs": serde_json::Value::Null,
        }},
    });
    // Dictionary-encoded and without statistics, as pyarrow often writes:
    // the footers then price the repeated heavy `name` at a few bytes a
    // row, so only the sink's own measurement can see it (#852 prices the
    // up-front estimate from the footers).
    let props = WriterProperties::builder()
        .set_statistics_enabled(EnabledStatistics::None)
        .set_max_row_group_row_count(Some(4_096))
        .set_key_value_metadata(Some(vec![tylertoo_io::KeyValue::new(
            "geo".to_string(),
            geo.to_string(),
        )]))
        .build();
    let file = std::fs::File::create(path).expect("create fixture");
    let mut w = ArrowWriter::try_new(file, schema, Some(props)).expect("arrow writer");
    w.write(&batch).expect("write fixture");
    w.close().expect("close fixture");
}

/// Run `overview` on `input` under `profile`, returning the output bytes and
/// the parsed `TYLERTOO_PROFILE_JSON` line.
fn run_overview(
    dir: &Path,
    input: &Path,
    profile: &str,
    mem_limit: Option<&str>,
) -> (Vec<u8>, serde_json::Value) {
    let (bytes, value, _) = run_overview_with(dir, input, profile, mem_limit, "4");
    (bytes, value)
}

/// [`run_overview`] on `threads` threads, also returning the log.
fn run_overview_with(
    dir: &Path,
    input: &Path,
    profile: &str,
    mem_limit: Option<&str>,
    threads: &str,
) -> (Vec<u8>, serde_json::Value, String) {
    let stem = input.file_stem().unwrap().to_string_lossy();
    let limit = mem_limit.unwrap_or("none");
    let out = dir.join(format!("out-{stem}-{profile}-{limit}-{threads}.parquet"));
    let profile_json = dir.join(format!("profile-{stem}-{profile}-{limit}-{threads}.jsonl"));
    let mut cmd = Command::new(tylertoo_bin());
    cmd.args([
        "overview",
        input.to_str().unwrap(),
        out.to_str().unwrap(),
        "--min-zoom",
        "0",
        "--max-zoom",
        "7",
        "--profile",
        profile,
        "--read-batch-size",
        READ_BATCH_ROWS,
        // The row counts and memory limits here were sized at this rate, the
        // default until #882; at 2.5 the tail no longer outgrows the budget.
        "--drop-rate",
        "1.65",
        // And before the tile target (#947).
        "--drop-tile-target",
        "0",
    ])
    .env("RAYON_NUM_THREADS", threads)
    .env("RUST_LOG", "info,tylertoo_core::overview::pipeline=debug")
    .env("TYLERTOO_PROFILE_JSON", &profile_json)
    .env_remove("TYLERTOO_AUTO_MEM_LIMIT_BYTES");
    if let Some(limit) = mem_limit {
        cmd.env("TYLERTOO_AUTO_MEM_LIMIT_BYTES", limit);
    }
    let output = cmd.output().expect("run tylertoo overview");
    let log = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(
        output.status.success(),
        "overview --profile {profile} exited with {}: {log}",
        output.status,
    );
    let line = std::fs::read_to_string(&profile_json).expect("read profile JSON");
    let value = serde_json::from_str(line.lines().next().expect("one profile line"))
        .expect("valid profile JSON");
    (std::fs::read(&out).expect("read output"), value, log)
}

/// The number in `log` between the first `before` and the next `after`.
fn logged(log: &str, before: &str, after: &str) -> u64 {
    let rest = &log[log
        .find(before)
        .unwrap_or_else(|| panic!("no {before:?}:\n{log}"))
        + before.len()..];
    rest[..rest.find(after).expect(after)]
        .trim()
        .parse()
        .expect("a number")
}

/// #876: the footers price this input's dictionary-encoded `name` at a few
/// bytes a row, so under a 40 MB limit its estimate (5 MiB, 1.33x) passes
/// the allowance (4 MiB) but not the 150% `auto` admits for a footer-priced
/// estimate. It starts in RAM, the heavy tail outgrows the budget, the
/// tuner downgrades mid-pass, and the output matches `bounded` byte for byte.
#[test]
fn auto_admitted_past_the_allowance_downgrades_and_matches_bounded() {
    let dir = tempfile::tempdir().expect("tempdir");
    let input = dir.path().join("skewed.parquet");
    write_points(&input, LIGHT_HEAD_ROWS);
    let (auto_bytes, auto, log) =
        run_overview_with(dir.path(), &input, "auto", Some("40000000"), "4");
    let decision = log
        .lines()
        .find(|l| l.contains("pass2 auto + "))
        .expect("the sink decision");
    let (estimate, allowance) = (
        logged(decision, " est ", "MiB vs"),
        logged(decision, "MiB vs budget ", "MiB, RAM"),
    );
    assert!(
        allowance < estimate && 2 * estimate <= 3 * allowance && log.contains("→ Ram"),
        "the estimate must pass the allowance by at most half and start in RAM:\n{log}"
    );
    assert_eq!(auto["pass2"]["sink"]["downgraded_to_spill"], true, "{auto}");
    let (bounded_bytes, _) = run_overview(dir.path(), &input, "bounded", None);
    assert!(
        auto_bytes == bounded_bytes,
        "a mid-pass downgrade changed the output"
    );
}

/// #876: a run that downgrades mid-pass drains with its whole encode grant,
/// as one that spilled up front does, not cut to `bounded`'s 4. Under a
/// 170 MB limit on 8 threads `auto` grants this input 5 encodes, and its
/// heavier tail (from row 8,000) buffers well past the ~73 MB budget.
#[test]
fn auto_downgraded_mid_pass_drains_with_its_encode_grant() {
    let dir = tempfile::tempdir().expect("tempdir");
    let input = dir.path().join("skewed.parquet");
    write_points(&input, LIGHT_HEAD_ROWS / 2);
    let (_, auto, log) = run_overview_with(dir.path(), &input, "auto", Some("170000000"), "8");
    assert_eq!(auto["pass2"]["sink"]["downgraded_to_spill"], true, "{auto}");
    let granted = logged(&log, "writer: ", "concurrent");
    let drained = logged(&log, "pass 2 drain: ", "encode(s)");
    assert!(
        granted > 4 && drained >= granted,
        "{granted} granted, {drained} drained:\n{log}"
    );
}

/// A light head over a heavy tail: `auto` starts in RAM, the whole-pass
/// sink check sees the tail as it is buffered and downgrades to spill, and
/// the output matches `bounded` byte for byte. The same limit on an input
/// that is light throughout stays in RAM, so it is the tail that forces the
/// downgrade — not the head, and not the up-front estimate.
#[test]
fn auto_downgrades_to_spill_on_a_heavy_tail_and_matches_bounded() {
    let dir = tempfile::tempdir().expect("tempdir");

    let light = dir.path().join("light.parquet");
    write_points(&light, ROWS);
    let (_, light_auto) = run_overview(dir.path(), &light, "auto", Some(MEM_LIMIT_BYTES));
    assert_eq!(
        light_auto["pass2"]["sink"]["downgraded_to_spill"].as_bool(),
        Some(false),
        "a light input under the same limit must stay in RAM, or the skewed run below \
         proves nothing about the tail: {light_auto}"
    );

    let input = dir.path().join("skewed.parquet");
    write_points(&input, LIGHT_HEAD_ROWS);

    let (auto_bytes, auto) = run_overview(dir.path(), &input, "auto", Some(MEM_LIMIT_BYTES));
    let sink = &auto["pass2"]["sink"];
    let budget = sink["budget_bytes"].as_u64().expect("budget_bytes");
    // The sinks' budget is the run's allowance after the grants charged
    // before pass 2 (#788): set by TYLERTOO_AUTO_MEM_LIMIT_BYTES, and below
    // 60% of it, since the writer's encodes are charged first.
    let allowance = (MEM_LIMIT_BYTES.parse::<f64>().unwrap() * 0.6) as u64;
    assert!(
        budget > 0 && budget < allowance,
        "the budget must be the allowance from TYLERTOO_AUTO_MEM_LIMIT_BYTES \
         ({allowance} B) less the grants charged before pass 2: {auto}"
    );
    assert_eq!(
        sink["downgraded_to_spill"].as_bool(),
        Some(true),
        "the heavy tail must force a mid-pass Ram→Spill downgrade: {auto}"
    );
    // The downgrade was earned by the tail, not handed out up front: the
    // bytes buffered for the whole pass really are past the budget.
    let projected = sink["projected_bytes"].as_u64().expect("projected_bytes");
    assert!(
        projected > budget,
        "the whole pass buffered {projected} B, not past the {budget} B budget — the \
         fixture no longer exercises the downgrade: {auto}"
    );

    let (bounded_bytes, bounded) = run_overview(dir.path(), &input, "bounded", None);
    assert_eq!(
        bounded["pass2"]["sink"]["downgraded_to_spill"].as_bool(),
        Some(false),
        "an explicit bounded profile is never downgraded: {bounded}"
    );
    assert!(
        auto_bytes == bounded_bytes,
        "a mid-pass downgrade must not change output bytes ({} B auto vs {} B bounded)",
        auto_bytes.len(),
        bounded_bytes.len(),
    );
}

/// #815: an `auto` run that spills up front keeps `auto`'s encode grant
/// and spills raw. Sized as `bounded`'s (4 encodes, LZ4), its pass 2 ran
/// 3-4 s slower on NZ parcels and Mato Grosso, and LZ4 cost 6-9 s more. Small
/// row groups make an encode cheap enough for `auto` to grant more than
/// `bounded`'s 4 under a limit its sinks do not fit.
#[test]
fn auto_spilling_up_front_keeps_its_encodes_and_spills_raw() {
    let Some(input) = fixture::realdata("fieldmaps-madagascar-adm4.parquet") else {
        return;
    };
    let dir = tempfile::tempdir().expect("tempdir");
    let run = |profile: &str, limit: Option<&str>| {
        let out = dir.path().join(format!("out-{profile}.parquet"));
        let profile_json = dir.path().join(format!("profile-{profile}.jsonl"));
        let mut cmd = Command::new(tylertoo_bin());
        cmd.args([
            "overview",
            input.to_str().unwrap(),
            out.to_str().unwrap(),
            "--profile",
            profile,
            "--row-group-size",
            "100",
        ])
        .env("RAYON_NUM_THREADS", "8")
        .env("RUST_LOG", "info")
        .env("TYLERTOO_PROFILE_JSON", &profile_json)
        .env_remove("TYLERTOO_AUTO_MEM_LIMIT_BYTES");
        if let Some(limit) = limit {
            cmd.env("TYLERTOO_AUTO_MEM_LIMIT_BYTES", limit);
        }
        let output = cmd.output().expect("run tylertoo overview");
        let log = String::from_utf8_lossy(&output.stderr).into_owned();
        assert!(
            output.status.success(),
            "overview --profile {profile}: {log}"
        );
        let line = std::fs::read_to_string(&profile_json).expect("read profile JSON");
        let value: serde_json::Value =
            serde_json::from_str(line.lines().next().expect("one profile line")).unwrap();
        let encode = value["pass2"]["budget"]["granted"]["pass-2 encode"]
            .as_u64()
            .expect("an encode grant");
        (value, encode, log)
    };
    // Small enough that the footer-priced estimate passes 150% of the
    // allowance, the most `auto` starts in RAM with (#876).
    let (auto, auto_encode, log) = run("auto", Some("100000000"));
    assert!(
        log.contains("→ Spill") && auto["pass2"]["sink"]["downgraded_to_spill"] == false,
        "the fixture must make `auto` spill up front:\n{log}"
    );
    assert_eq!(auto["pass2"]["sink"]["spill_codec"], "raw", "{auto}");
    let (bounded, bounded_encode, _) = run("bounded", None);
    assert_eq!(bounded["pass2"]["sink"]["spill_codec"], "lz4", "{bounded}");
    assert!(
        auto_encode > bounded_encode,
        "auto spilling up front granted {auto_encode} B of encodes, no more than \
         bounded's {bounded_encode} B"
    );
}

/// #938: pass 2 priced its window at a full read batch however few rows the
/// input has. These 3 rows of ~1.5 MB each cost 3.2 GB a batch of 256, which
/// left the sinks nothing and spilled them all, with a warning.
#[test]
fn an_input_smaller_than_a_read_batch_keeps_its_sinks_in_ram() {
    let Some(input) = fixture::realdata("fieldmaps-boundaries.parquet") else {
        return;
    };
    let dir = tempfile::tempdir().expect("tempdir");
    let (auto_bytes, auto) = run_overview(dir.path(), &input, "auto", Some("2000000000"));
    let sink = &auto["pass2"]["sink"];
    assert!(sink["sampled_rows"].as_u64() > Some(0), "{auto}");
    assert!(sink["budget_bytes"].as_u64() > Some(0), "{auto}");
    assert_eq!(sink["downgraded_to_spill"], false, "{auto}");
    let (bounded_bytes, _) = run_overview(dir.path(), &input, "bounded", None);
    assert!(auto_bytes == bounded_bytes, "RAM sinks changed the output");
}
