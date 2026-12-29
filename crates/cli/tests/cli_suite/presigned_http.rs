//! #820: a presigned-style `http(s)` input (a signature in the query
//! string) tiles end to end, and the signature never leaves the request: not
//! in stdout/stderr (at debug logging), the `--report` JSON, a saved convert
//! plan, or a shard plan.

use std::path::Path;
use std::process::Command;

use proptest::prelude::*;
use tylertoo_io::test_support::{serve_bytes_over_http, serve_object};

const SIGNATURE: &str = "SIG820SECRET";

/// The sharding grid, served by a host that 403s any request whose query is
/// not `X-Amz-Signature=…&X-Amz-Expires=60`; returns the presigned URL.
fn presigned_grid() -> String {
    let grid = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures/streaming/sharding-grid.parquet");
    let query = format!("X-Amz-Signature={SIGNATURE}&X-Amz-Expires=60");
    let base = serve_bytes_over_http(std::fs::read(grid).unwrap(), Some(&query));
    format!("{base}/grid.parquet?{query}")
}

/// Run tylertoo at debug logging; `(success, stdout + stderr)`.
fn run(args: &[&str]) -> (bool, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_tylertoo"))
        .args(args)
        .env("RUST_LOG", "debug")
        .output()
        .expect("run tylertoo");
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    (out.status.success(), text)
}

fn assert_no_signature(what: &str, text: &str) {
    assert!(
        !text.contains(SIGNATURE),
        "{what} leaks the signature:\n{text}"
    );
}

#[test]
fn tiles_reads_a_presigned_url_without_leaking_it() {
    let url = presigned_grid();
    let dir = tempfile::tempdir().unwrap();
    let path = |name: &str| dir.path().join(name).to_str().unwrap().to_string();

    let (ok, out) = run(&[
        "tiles",
        &url,
        &path("out.pmtiles"),
        "--max-zoom",
        "4",
        "--report",
        &path("report.json"),
        "--save-plan",
        &path("convert.plan"),
    ]);
    assert!(ok, "tiles failed: {out}");
    assert_no_signature("tiles output", &out);
    for file in ["report.json", "convert.plan"] {
        // The plan is binary; its input paths are plain strings inside it.
        let text =
            String::from_utf8_lossy(&std::fs::read(dir.path().join(file)).unwrap()).into_owned();
        assert_no_signature(file, &text);
        assert!(
            text.contains("grid.parquet"),
            "{file} names the input: {text}"
        );
    }
}

#[test]
fn shard_plan_reads_a_presigned_url_without_leaking_it() {
    let url = presigned_grid();
    let dir = tempfile::tempdir().unwrap();
    let plan = dir.path().join("shards.json");

    let (ok, out) = run(&[
        "shard-plan",
        &url,
        "--shards",
        "2",
        "--pivot",
        "2",
        "-o",
        plan.to_str().unwrap(),
    ]);
    assert!(ok, "shard-plan failed: {out}");
    assert_no_signature("shard-plan output", &out);
    let text = std::fs::read_to_string(&plan).unwrap();
    assert_no_signature("shards.json", &text);
    assert!(text.contains("grid.parquet?<redacted>"), "{text}");
}

/// A request the host refuses fails loudly, and the error does not quote
/// the query it was sent with.
#[test]
fn a_refused_presigned_url_fails_without_echoing_it() {
    let url = presigned_grid().replace(SIGNATURE, "WRONG820SECRET");
    let dir = tempfile::tempdir().unwrap();
    let out_path = dir.path().join("out.pmtiles");

    let (ok, out) = run(&["tiles", &url, out_path.to_str().unwrap()]);
    assert!(!ok, "a refused URL must fail: {out}");
    assert!(
        out.contains("403") && out.contains("SignatureDoesNotMatch"),
        "names the refusal: {out}"
    );
    assert!(!out.contains("WRONG820SECRET"), "leaks the query: {out}");
}

/// A misused flag pair names the input without its query.
#[test]
fn a_flag_conflict_does_not_echo_a_presigned_url() {
    let dir = tempfile::tempdir().unwrap();
    let manifest = dir.path().join("inputs.txt");
    std::fs::write(&manifest, "a.parquet\n").unwrap();
    let url = format!("https://h/a.parquet?X-Amz-Signature={SIGNATURE}");
    let (ok, out) = run(&[
        "tiles",
        &url,
        "out.pmtiles",
        "--files-from",
        manifest.to_str().unwrap(),
    ]);
    assert!(!ok && out.contains("--files-from conflicts"), "{out}");
    assert_no_signature("the conflict error", &out);
}

/// `--layer-column` (#821) reads a presigned URL the way `tiles` does, and
/// neither its summary, its report, nor a refusal shows the query.
#[test]
fn layer_column_reads_a_presigned_url_without_leaking_it() {
    let url = presigned_grid();
    let dir = tempfile::tempdir().unwrap();
    let path = |name: &str| dir.path().join(name).to_str().unwrap().to_string();

    let (ok, out) = run(&[
        "tiles",
        &url,
        &path("out.pmtiles"),
        "--max-zoom",
        "4",
        "--layer-column",
        "cell_id",
        "--filter",
        "cell_id < 3",
        "--report",
        &path("report.json"),
    ]);
    assert!(ok, "tiles --layer-column failed: {out}");
    assert_no_signature("tiles --layer-column output", &out);
    assert!(out.contains("3 layers by \"cell_id\""), "{out}");
    let report = std::fs::read_to_string(dir.path().join("report.json")).unwrap();
    assert_no_signature("the layered report", &report);

    for (column, refusal) in [
        ("nope", "is not a column of the input"),
        ("cell_id", "more than 64"),
    ] {
        let (ok, out) = run(&[
            "tiles",
            &url,
            &path("refused.pmtiles"),
            "--layer-column",
            column,
        ]);
        assert!(
            !ok && out.contains(refusal),
            "--layer-column {column} should be refused: {out}"
        );
        assert_no_signature("a --layer-column refusal", &out);
    }
}

/// Where the object's host sends a request.
#[derive(Debug, Clone, Copy)]
enum Answer {
    Object,
    /// To another host, with a signature of its own.
    Redirect,
    Refusal,
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(24))]

    /// Whatever its URL holds and wherever its host sends the request, a run
    /// shows and stores no secret, and passes none to another host; the host
    /// gets the exact query. A password is refused before any request.
    #[test]
    fn a_url_keeps_its_secrets(
        answer in prop_oneof![
            Just(Answer::Object), Just(Answer::Redirect), Just(Answer::Refusal),
        ],
        name in prop_oneof![
            Just("X-Amz-Signature"), Just("sig"), Just("token"), Just("X-Goog-Signature"),
        ],
        value in "(%2B|[A-Za-z0-9._~-]){0,4}",
        extra in prop::option::of("[a-z]{1,4}=[a-z0-9]{0,4}"),
        user in prop::option::weighted(0.4, "[a-z]{0,4}"),
        punctuation in prop::sample::select(vec!["", "@", ":", "/", "?", "#", "%40"]),
    ) {
        let grid = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../tests/fixtures/streaming/sharding-grid.parquet");
        let grid = std::fs::read(grid).unwrap();
        let mut query = format!("{name}=QUERYSECRET{value}");
        query.extend(extra.map(|extra| format!("&{extra}")));

        let next_query = "X-Amz-Signature=NEXTSECRET";
        let next = serve_object(grid.clone(), Some(next_query), None);
        // Another host name, so another host.
        let location = format!("{}/grid.parquet?{next_query}", next.base)
            .replace("127.0.0.1", "localhost");
        let origin = match answer {
            Answer::Object => serve_object(grid, Some(&query), None),
            Answer::Redirect => serve_object(grid, Some(&query), Some(location)),
            Answer::Refusal => serve_object(grid, Some("nothing"), None),
        };
        let user = user.map(|user| format!("{user}:PASS{punctuation}SECRET@"));
        let host = origin.base.strip_prefix("http://").unwrap();
        let url = format!("http://{}{host}/grid.parquet?{query}", user.as_deref().unwrap_or(""));

        let dir = tempfile::tempdir().unwrap();
        let path = |name: &str| dir.path().join(name).to_str().unwrap().to_string();
        let (ok, out) = run(&[
            "tiles", &url, &path("out.pmtiles"),
            "--max-zoom", "2",
            "--report", &path("report.json"),
            "--save-plan", &path("convert.plan"),
        ]);
        let mut texts = vec![("the output".to_string(), out.clone())];
        for file in std::fs::read_dir(dir.path()).unwrap() {
            let file = file.unwrap().path();
            let bytes = std::fs::read(&file).unwrap();
            texts.push((file.display().to_string(), String::from_utf8_lossy(&bytes).into()));
        }
        for (what, text) in &texts {
            for secret in ["QUERYSECRET", "PASS", "SECRET@", "NEXTSECRET"] {
                prop_assert!(!text.contains(secret), "{} holds {}:\n{}", what, secret, text);
            }
        }

        let line = format!(" /grid.parquet?{query} HTTP/1.1\r\n");
        for request in origin.requests() {
            prop_assert!(request.contains(&line), "{}", request);
        }
        for request in next.requests() {
            let host = request.replace(next_query, "");
            prop_assert!(!host.contains("SECRET"), "{}", request);
        }
        if user.is_some() {
            prop_assert!(!ok && out.contains("<redacted>@"), "{}", out);
            prop_assert!(origin.requests().is_empty());
        } else {
            prop_assert_eq!(ok, !matches!(answer, Answer::Refusal), "{}", out);
            prop_assert!(!origin.requests().is_empty());
            prop_assert_eq!(next.requests().is_empty(), !matches!(answer, Answer::Redirect));
        }
    }
}

/// A command for local files names a URL it is given without its password.
#[test]
fn a_local_command_does_not_echo_a_password() {
    let url = "http://bob:PASSSECRET@h/a.pmtiles";
    let grid = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures/streaming/sharding-grid.parquet");
    let grid = grid.to_str().unwrap();
    for args in [
        &["stats", url][..],
        &["serve", url],
        &["decode", url, "out.parquet"],
        &["validate", url],
        &["merge", "out.pmtiles", url],
        &["merge", url, "a.pmtiles"],
        &["tiles", grid, url],
        &["overview", grid, url],
        &["tiles", grid, "out.pmtiles", "--mask", url],
        &["tiles", grid, "out.pmtiles", "--plan", url],
        &["tiles", grid, "out.pmtiles", "--save-plan", url],
        &["tiles", grid, "out.pmtiles", "--keep-overview", url],
        &["tiles", grid, "out.pmtiles", "--spill-dir", url],
        &["tiles", "--files-from", url, "out.pmtiles"],
        &["pyramid", "--band", &format!("0-4={url}"), "out.pmtiles"],
    ] {
        let (ok, out) = run(args);
        assert!(!ok, "{args:?}: {out}");
        assert!(out.contains("<redacted>@h"), "{args:?}: {out}");
        assert!(!out.contains("PASSSECRET"), "{args:?}: {out}");
    }
}
