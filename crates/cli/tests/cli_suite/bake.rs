//! Integration test for `tylertoo bake` and `tylertoo tiles --bake`: a
//! PMTiles archive baked into a copy of its GeoParquet input
//! (`geo:pmtiles`), read back by `stats` and `decode`, and stripped back
//! to the original bytes.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn tylertoo(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_tylertoo"))
        .args(args)
        .output()
        .expect("run tylertoo")
}

fn ok(args: &[&str]) -> String {
    let out = tylertoo(args);
    assert!(
        out.status.success(),
        "{args:?} exited with {}: {}",
        out.status,
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn input() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures/streaming/multi-rowgroup-small.parquet")
}

fn s(p: &Path) -> &str {
    p.to_str().expect("UTF-8 path")
}

#[test]
fn tiles_bake_writes_a_copy_that_serves_the_archive_and_strips_back() {
    let dir = tempfile::tempdir().unwrap();
    let (archive, baked) = (dir.path().join("t.pmtiles"), dir.path().join("t.parquet"));
    let stdout = ok(&[
        "tiles",
        s(&input()),
        s(&archive),
        "--max-zoom",
        "8",
        "--bake",
        s(&baked),
    ]);
    assert!(stdout.contains("Baked"), "{stdout}");

    // The baked copy holds the archive: `stats` reads it the same.
    assert_eq!(
        ok(&["stats", s(&baked), "--json"]),
        ok(&["stats", s(&archive), "--json"])
    );

    // `bake --strip` gives back the input, byte for byte.
    let plain = dir.path().join("plain.parquet");
    ok(&["bake", "--strip", s(&baked), "-o", s(&plain)]);
    assert_eq!(
        std::fs::read(&plain).unwrap(),
        std::fs::read(input()).unwrap()
    );

    // And `bake` puts the same archive back.
    let again = dir.path().join("again.parquet");
    ok(&["bake", s(&plain), s(&archive), "-o", s(&again)]);
    assert_eq!(
        std::fs::read(&again).unwrap(),
        std::fs::read(&baked).unwrap()
    );
}

#[test]
fn decode_reads_a_baked_file_like_its_archive() {
    let dir = tempfile::tempdir().unwrap();
    let (archive, baked) = (dir.path().join("t.pmtiles"), dir.path().join("t.parquet"));
    ok(&["tiles", s(&input()), s(&archive), "--max-zoom", "6"]);
    ok(&["bake", s(&input()), s(&archive), "-o", s(&baked)]);
    let (a, b) = (dir.path().join("a.parquet"), dir.path().join("b.parquet"));
    ok(&["decode", s(&archive), s(&a), "--zoom", "6"]);
    ok(&["decode", s(&baked), s(&b), "--zoom", "6"]);
    assert_eq!(std::fs::read(&a).unwrap(), std::fs::read(&b).unwrap());
}

#[test]
fn bake_refuses_what_it_cannot_do_and_writes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let archive = dir.path().join("t.pmtiles");
    ok(&["tiles", s(&input()), s(&archive), "--max-zoom", "4"]);
    let out = dir.path().join("out.parquet");
    let input = input();
    let cases: [(&[&str], &str); 4] = [
        // Not a GeoParquet file to bake into.
        (
            &["bake", s(&archive), s(&archive), "-o", s(&out)],
            "not a Parquet file",
        ),
        // Nothing to strip.
        (
            &["bake", "--strip", s(&input), "-o", s(&out)],
            "holds no baked",
        ),
        // The archive is required without --strip.
        (&["bake", s(&input), "-o", s(&out)], "ARCHIVE"),
        // --bake onto the input itself.
        (
            &[
                "tiles",
                s(&input),
                s(&archive),
                "--force",
                "--bake",
                s(&input),
            ],
            "would overwrite",
        ),
    ];
    for (args, want) in cases {
        let run = tylertoo(args);
        let stderr = String::from_utf8_lossy(&run.stderr);
        assert!(!run.status.success(), "{args:?} succeeded");
        assert!(stderr.contains(want), "{args:?}: {stderr}");
    }
    assert!(!out.exists());

    // A plain GeoParquet file is not an archive, and `stats` says why.
    let run = tylertoo(&["stats", s(&input)]);
    assert!(!run.status.success());
    assert!(String::from_utf8_lossy(&run.stderr).contains("geo:pmtiles"));
}

/// Everything `--bake` cannot do is refused before the tiling, which on a
/// large input runs for hours: no archive is left behind, and no file the
/// command line names is replaced.
#[test]
fn tiles_bake_refuses_up_front() {
    let dir = tempfile::tempdir().unwrap();
    let at = |name: &str| dir.path().join(name);
    let input = input();
    ok(&["tiles", s(&input), s(&at("t.pmtiles")), "--max-zoom", "4"]);
    let baked = at("already.parquet");
    ok(&["bake", s(&input), s(&at("t.pmtiles")), "-o", s(&baked)]);

    let out = at("out.pmtiles");
    // The same file as `out`, which does not exist yet, spelled another way.
    let out_again = dir.path().join(".").join("out.pmtiles");
    let copy = at("copy.parquet");
    let plan = at("plan.arrow");
    let first = at("first.pmtiles");
    ok(&[
        "tiles",
        s(&input),
        s(&first),
        "--max-zoom",
        "4",
        "--save-plan",
        s(&plan),
    ]);
    let plan_bytes = std::fs::read(&plan).unwrap();
    let mask = at("mask.parquet");
    std::fs::copy(&input, &mask).unwrap();
    let cases: [(&Path, &[&str], &str); 7] = [
        (
            &input,
            &["--bake", s(&mask), "--mask", s(&mask), "--force"],
            "would overwrite",
        ),
        (
            &input,
            &["--bake", s(&plan), "--plan", s(&plan), "--force"],
            "would overwrite",
        ),
        (&baked, &["--bake", s(&copy)], "already holds a baked"),
        (&input, &["--bake", s(&out_again)], "would overwrite"),
        (
            &input,
            &["--bake", s(&copy), "--keep-overview", s(&copy)],
            "would overwrite",
        ),
        (
            &input,
            &["--bake", s(&copy), "--report", s(&copy)],
            "would overwrite",
        ),
        (&input, &["--bake", s(&copy), "--shards", "2"], "--bake"),
    ];
    for (input, extra, want) in cases {
        let mut args = vec!["tiles", s(input), s(&out), "--max-zoom", "4"];
        args.extend(extra);
        let run = tylertoo(&args);
        let stderr = String::from_utf8_lossy(&run.stderr);
        assert!(!run.status.success(), "{args:?} succeeded");
        assert!(stderr.contains(want), "{args:?}: {stderr}");
        assert!(!out.exists(), "{args:?} tiled before it refused");
        assert!(!copy.exists(), "{args:?} wrote the copy");
    }
    assert_eq!(std::fs::read(&plan).unwrap(), plan_bytes);
    let (kept, whole) = (std::fs::read(&mask), std::fs::read(&input));
    assert_eq!(kept.unwrap(), whole.unwrap());
}

#[cfg(unix)]
#[test]
fn bakes_into_a_device() {
    let dir = tempfile::tempdir().unwrap();
    let archive = dir.path().join("t.pmtiles");
    ok(&["tiles", s(&input()), s(&archive), "--max-zoom", "4"]);
    ok(&[
        "bake",
        s(&input()),
        s(&archive),
        "-o",
        "/dev/null",
        "--force",
    ]);
}
