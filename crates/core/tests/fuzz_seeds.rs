//! Replay every committed fuzz seed through its target's hook (#633).
//!
//! The nightly fuzz run (`.github/workflows/fuzz.yml`) is the only thing that
//! builds `fuzz/`, so without this a hook could stop compiling, or a seed
//! could stop reaching the code it was cut for, and nobody would hear until
//! the next night. CI's test tiers build every feature but `dhat-heap`
//! (`scripts/ci/test_features.sh`), `fuzzing` included, so this runs on
//! every PR.
//!
//! Each seed must come back without a panic. Seeds cut from real inputs must
//! also come back `Ok`: a seed the hook rejects early only fuzzes the
//! rejection. The few seeds that are hostile on purpose are listed by name.
#![cfg(feature = "fuzzing")]

use std::fmt::Debug;
use std::path::PathBuf;

/// `(file name, bytes)` of every `seed-*` in `fuzz/corpus/<target>/`.
fn seeds(target: &str) -> Vec<(String, Vec<u8>)> {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../fuzz/corpus")
        .join(target);
    let mut out: Vec<(String, Vec<u8>)> = std::fs::read_dir(&dir)
        .unwrap_or_else(|e| panic!("{}: {e}", dir.to_string_lossy()))
        .map(|e| e.unwrap().path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("seed-"))
        })
        .map(|p| {
            let name = p.file_name().unwrap().to_string_lossy().into_owned();
            (name, std::fs::read(&p).unwrap())
        })
        .collect();
    out.sort();
    assert!(!out.is_empty(), "{target} has no seeds");
    out
}

/// Run `hook` on every seed of `target`; every seed not named in `hostile`
/// must come back `Ok`.
fn replay<T: Debug, E: Debug>(
    target: &str,
    hostile: &[&str],
    hook: impl Fn(&[u8]) -> Result<T, E>,
) {
    replay_except(target, hostile, "", hook);
}

/// [`replay`], leaving out seeds whose name starts with `skip` (a non-empty
/// prefix): the caller runs those under a timeout.
fn replay_except<T: Debug, E: Debug>(
    target: &str,
    hostile: &[&str],
    skip: &str,
    hook: impl Fn(&[u8]) -> Result<T, E>,
) {
    let all = seeds(target);
    for name in hostile {
        assert!(
            all.iter().any(|(n, _)| n == name),
            "{target}: hostile seed {name} is not in the corpus"
        );
    }
    for (name, bytes) in all {
        if !skip.is_empty() && name.starts_with(skip) {
            continue;
        }
        let result = hook(&bytes);
        if !hostile.contains(&name.as_str()) {
            assert!(result.is_ok(), "{target}/{name}: {result:?}");
        }
    }
}

fn utf8(bytes: &[u8]) -> &str {
    std::str::from_utf8(bytes).expect("a string seed is UTF-8")
}

#[test]
fn geo_metadata_seeds() {
    // EPSG:32633 (UTM) is reprojected to lon/lat (#670), so every seed passes.
    replay("geo_metadata", &[], |b| {
        tylertoo_core::internal::overview::convert::fuzz_geo_metadata(utf8(b))
    });
}

#[test]
fn footer_json_seeds() {
    replay("footer_json", &[], |b| {
        tylertoo_core::internal::overview::reader::fuzz_footer_json(utf8(b))
    });
}

#[test]
fn plan_file_seeds() {
    // #684's crash input: a crafted IPC buffer offset, refused (#779); and
    // a footer block declaring a ~1 PB length, refused before arrow-ipc
    // allocates it (found re-enabling this target).
    replay(
        "plan_file",
        &[
            "seed-issue-684-ipc-buffer.arrow",
            "seed-ipc-block-length.arrow",
        ],
        tylertoo_core::internal::overview::fuzz_convert_plan,
    );
}

/// `decode_pmtiles` on `archive`, written to a temp file.
fn decode_report(archive: &[u8]) -> tylertoo_core::internal::decode::DecodeReport {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("seed.pmtiles");
    std::fs::write(&input, archive).unwrap();
    tylertoo_core::internal::decode::decode_pmtiles(
        &input,
        dir.path().join("seed.parquet"),
        &tylertoo_core::internal::decode::DecodeOptions::default(),
    )
    .unwrap()
}

#[test]
fn decode_archive_seeds() {
    replay(
        "decode_archive",
        &[],
        tylertoo_core::internal::decode::fuzz_decode_archive,
    );
    // The hook must walk the archive `decode` walks: a hook that returned
    // early would still come back `Ok` and fuzz nothing.
    for (name, bytes) in seeds("decode_archive") {
        let (tiles, features) =
            tylertoo_core::internal::decode::fuzz_decode_archive(&bytes).unwrap();
        let report = decode_report(&bytes);
        assert!(tiles > 0, "{name}");
        assert_eq!(tiles as u64, report.tiles_read, "{name}");
        assert_eq!(
            features as u64,
            report.features_written + report.features_skipped,
            "{name}"
        );
    }
}

#[test]
fn archive_index_seeds() {
    replay(
        "archive_index",
        // A nightly timeout: 305 bytes that once took over a minute.
        &["seed-timeout-directory.pmtiles"],
        tylertoo_core::internal::fuzz::fuzz_archive_index,
    );
}

#[test]
fn baked_footer_seeds() {
    replay(
        "baked_footer",
        &[],
        tylertoo_core::internal::fuzz::fuzz_baked_footer,
    );
}

#[test]
fn layer_zooms_seeds() {
    replay(
        "layer_zooms",
        &[],
        tylertoo_core::internal::pyramid::fuzz_layer_zooms,
    );
}

#[test]
fn parquet_footer_seeds() {
    // #690's crash input: a schema child count the footer pre-check
    // refuses before parquet-rs reserves memory for it (#779).
    replay(
        "parquet_footer",
        &[
            "seed-issue-690-num-children.thrift",
            "seed-issue-789-i32-children.thrift",
            "seed-issue-789-i64-typed-children.thrift",
            "seed-issue-789-oom.thrift",
            "seed-issue-789-retyped-created-by.thrift",
            "seed-issue-789-retyped-encodings.thrift",
            "seed-issue-789-set-typed-schema.thrift",
            // #894: an i64 column statistic of i64::MIN, which overflowed
            // `abs()` in `--filter` pushdown.
            "seed-issue-894-i64-min-statistic.thrift",
        ],
        tylertoo_core::internal::overview::check::fuzz_parquet_footer,
    );
    // #789: a 14-byte `num_children` varint. parquet-rs wraps it into a
    // 4.6 GB reservation; the pre-check must refuse it, not call it "confused".
    let (_, bytes) = seeds("parquet_footer")
        .into_iter()
        .find(|(n, _)| n == "seed-issue-789-oom.thrift")
        .unwrap();
    assert!(matches!(
        tylertoo_io::precheck_footer(&bytes),
        Err(tylertoo_io::Error::HostileFooter(_))
    ));
    // Not just "no crash": with overcommit, parquet-rs's 12 GB reservation
    // succeeds and the decode fails later on its own, so only the error's
    // kind proves the pre-check refused the footer first. #789's second
    // input is a `num_children` that is negative as an i64 but 1.7 billion
    // once parquet-rs truncates it to i32: a 13.8 GB reservation. The same
    // count in an i64-typed field, or in a schema typed as a set, is read by
    // parquet-rs by field id all the same. A `created_by` typed as an i32
    // hid a second row-group list of 2^31 from a walk by wire type. A
    // nightly input's `encodings` typed as a binary is a list to parquet-rs.
    for seed in [
        "seed-issue-690-num-children.thrift",
        "seed-issue-789-i32-children.thrift",
        "seed-issue-789-i64-typed-children.thrift",
        "seed-issue-789-retyped-created-by.thrift",
        "seed-issue-789-retyped-encodings.thrift",
        "seed-issue-789-set-typed-schema.thrift",
    ] {
        let (_, bytes) = seeds("parquet_footer")
            .into_iter()
            .find(|(n, _)| n == seed)
            .unwrap();
        let err =
            tylertoo_core::internal::overview::check::fuzz_parquet_footer(&bytes).unwrap_err();
        assert!(
            matches!(
                tylertoo_io::input_error(&err),
                Some(tylertoo_io::Error::HostileFooter(_))
            ),
            "{seed} must be refused by the footer pre-check: {err:?}"
        );
    }
}

#[test]
fn overview_file_seeds() {
    // #683's crash input: a crafted ARROW:schema key, refused (#779).
    replay(
        "overview_file",
        &["seed-issue-683-arrow-schema.parquet"],
        tylertoo_core::internal::overview::reader::fuzz_overview_file,
    );
}

#[cfg(feature = "remote")]
#[test]
fn remote_footer_seeds() {
    // #683's and #687's crash inputs: a crafted ARROW:schema key and a
    // crafted page's definition levels, refused (#779).
    replay_except(
        "remote_footer",
        &[
            "seed-issue-683-arrow-schema.parquet",
            "seed-issue-687-def-levels.parquet",
            "seed-issue-894-dictionary-count.parquet",
        ],
        "seed-issue-789-",
        tylertoo_core::internal::input::fuzz_remote_footer,
    );
    // #894: a dictionary page claiming 1.4 billion INT64 values in a few
    // bytes. parquet-rs sizes the dictionary (11 GB) before decoding it;
    // with overcommit that can pass here, so only the error's kind proves the
    // page guard refused the header first.
    let (_, bytes) = seeds("remote_footer")
        .into_iter()
        .find(|(n, _)| n == "seed-issue-894-dictionary-count.parquet")
        .unwrap();
    let err = tylertoo_core::internal::input::fuzz_remote_footer(&bytes).unwrap_err();
    assert!(
        matches!(
            tylertoo_io::input_error(&err),
            Some(tylertoo_io::Error::HostilePageHeader)
        ),
        "{err:?}"
    );
    // #789: nested sets of `uuid`s in a page header cost parquet-rs minutes
    // of CPU (it skips them for free at end of input). These seeds run only
    // here, on a thread, so a regression fails at 30 s instead of hanging.
    for (name, bytes) in seeds("remote_footer")
        .into_iter()
        .filter(|(n, _)| n.starts_with("seed-issue-789-"))
    {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(tylertoo_core::internal::input::fuzz_remote_footer(&bytes).map(|_| ()));
        });
        let err = rx
            .recv_timeout(std::time::Duration::from_secs(30))
            .unwrap_or_else(|_| panic!("{name} did not finish in 30 s"))
            .expect_err("a hostile page header must be refused");
        assert!(
            matches!(
                tylertoo_io::input_error(&err),
                Some(tylertoo_io::Error::HostilePageHeader)
            ),
            "{name}: {err:?}"
        );
        assert_eq!(
            tylertoo_core::internal::error::kind_of(&err),
            Some(tylertoo_core::ErrorKind::Input),
            "{name}: a hostile input is the input's problem"
        );
    }
}

#[test]
fn shard_plan_seeds() {
    replay(
        "shard_plan",
        &[],
        tylertoo_core::internal::fuzz::fuzz_shard_plan,
    );
}

#[test]
fn mask_geojson_seeds() {
    replay(
        "mask_geojson",
        &[
            "seed-hostile-line.geojson",
            "seed-hostile-nesting.geojson",
            "seed-hostile-short-position.geojson",
        ],
        tylertoo_core::internal::overview::fuzz_mask_geojson,
    );
}

#[test]
fn world_geometry_seeds() {
    replay(
        "world_geometry",
        &["seed-false-count.bin", "seed-nested-101.bin"],
        tylertoo_core::internal::world::fuzz_unpack,
    );
}

#[test]
fn decompress_seeds() {
    replay(
        "decompress",
        &[],
        tylertoo_core::internal::fuzz::fuzz_decompress,
    );
}

#[test]
fn cli_args_seeds() {
    // No `Result` to check: each parser either accepts the string or not.
    // Panicking is the failure, as #681's input did before its fix.
    replay("cli_args", &[], |b| {
        tylertoo_core::internal::fuzz::fuzz_cli_args(utf8(b));
        Ok::<(), ()>(())
    });
}

#[test]
fn band_archive_seeds() {
    replay(
        "band_archive",
        &[],
        tylertoo_core::internal::pyramid::fuzz_band_archive,
    );
}

#[test]
fn mutation_regression_band_archive_exact_tile_count() {
    for count in [0, 3] {
        let dir = tempfile::tempdir().unwrap();
        let archive = dir.path().join("band.pmtiles");
        let mut writer =
            tylertoo_core::internal::StreamingPmtilesWriter::new(tylertoo_core::Compression::Gzip)
                .unwrap();
        for x in 0..count {
            // Identical bodies also exercise the directory's deduplicated
            // tile addressing: count tiles, rather than distinct contents.
            writer.add_tile(2, x, 0, b"tile body").unwrap();
        }
        writer.finalize(&archive).unwrap();
        assert_eq!(
            tylertoo_core::internal::pyramid::fuzz_band_archive(&std::fs::read(archive).unwrap())
                .unwrap(),
            u64::from(count)
        );
    }
}

/// The tile coordinates `mvt_decode` gives a seed: its first byte picks
/// the zoom, and the tile is that zoom's south-east corner.
fn mvt_seed(b: &[u8]) -> (u8, u32, &[u8]) {
    let (&first, tile) = b.split_first().expect("a zoom byte");
    let z = first & 31;
    let max = if z == 0 { 0 } else { (1u32 << z) - 1 };
    (z, max, tile)
}

#[test]
fn mvt_decode_seeds() {
    replay("mvt_decode", &[], |b| {
        let (z, max, tile) = mvt_seed(b);
        tylertoo_core::internal::decode::fuzz_decode_tile(z, max, max, tile)
    });
    // The hook's counts are `decode`'s for the same tile in an archive.
    for (name, bytes) in seeds("mvt_decode") {
        let (z, max, tile) = mvt_seed(&bytes);
        let (features, with_geometry) =
            tylertoo_core::internal::decode::fuzz_decode_tile(z, max, max, tile).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let archive = dir.path().join("tile.pmtiles");
        let mut writer =
            tylertoo_core::internal::StreamingPmtilesWriter::new(tylertoo_core::Compression::None)
                .unwrap();
        writer.add_tile(z, max, max, tile).unwrap();
        writer.finalize(&archive).unwrap();
        let report = decode_report(&std::fs::read(&archive).unwrap());
        assert!(features > 0, "{name}");
        assert_eq!(with_geometry as u64, report.features_written, "{name}");
        assert_eq!(
            (features - with_geometry) as u64,
            report.features_skipped,
            "{name}"
        );
    }
}

#[test]
fn geoparquet_wkb_seeds() {
    // #632's crash inputs: rejected, not decoded.
    replay(
        "geoparquet_wkb",
        &[
            "seed-issue-632-deep-nesting",
            "seed-issue-632-multipolygon-count",
            "seed-multipoint-srid-member",
        ],
        tylertoo_core::internal::batch_processor::fuzz_geoparquet_wkb,
    );
}
