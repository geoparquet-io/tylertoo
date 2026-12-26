//! The integration tests that need no process of their own, in one binary:
//! each binary links the whole library, which is what a test build waits on
//! (#950). A test that changes process-global state gets its own file in
//! `tests/`. Run one file here with `--test core_suite <file>::`.

mod config_spec;
mod coverage_defaults;
mod coverage_fill;
mod debug_antarctica;
mod decode_errors;
mod decode_roundtrip;
mod export_geometry_column_name;
#[path = "../../../../tests/support/fixture.rs"]
mod fixture;
mod huge_polygon_clip;
mod invalid_geometry_clipping;
mod invariant_fixtures;
mod io_boundary;
mod ioverlay_real_fixtures_test;
mod leaf_directory_integration;
#[path = "../levels_support/mod.rs"]
mod levels_support;
mod line_clip_pinned;
mod mvt_support;
mod output_preflight;
mod overview_hostile;
mod overview_property_tests;
mod pmtiles_clustered;
mod properties_codecs;
mod properties_tiles_options;
mod properties_untrusted;
mod public_api_gate;
mod reader_projection;
mod resolved_schema;
mod shared_borders;
mod simplify_parity;
// Shared fixture writers, compiled straight from the crate's in-tree test
// module rather than copied: `overview::testutil` is `pub(crate)` (invisible
// to this test crate), but it depends only on std and external
// crates, so `#[path]` can include the same source here and the two can't
// drift.
#[expect(
    dead_code,
    reason = "#779: this test binary uses a subset of the shared fixture writers"
)]
#[path = "../../src/overview/testutil.rs"]
mod testutil;
mod webmercator_roundtrip;

/// Cargo doesn't warn about a file no `mod` names; its tests would never run.
#[test]
fn every_file_here_is_a_module() {
    let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/core_suite");
    for entry in std::fs::read_dir(dir).unwrap() {
        let name = entry.unwrap().file_name().into_string().unwrap();
        let Some(stem) = name.strip_suffix(".rs") else {
            continue;
        };
        assert!(
            stem == "main" || include_str!("main.rs").contains(&format!("\nmod {stem};")),
            "add `mod {stem};` to {dir}/main.rs"
        );
    }
}
