//! The integration tests that need no process of their own, in one binary:
//! each binary links the whole library, which is what a test build waits on
//! (#950). A test that changes process-global state gets its own file in
//! `tests/`. Run one file here with `--test cli_suite <file>::`.

mod bake;
mod config_rules;
mod export_memory_guard;
mod facade_commands;
#[path = "../../../../tests/support/fixture.rs"]
mod fixture;
mod mlt_output;
mod option_pairs;
mod output_guards;
mod path_roles;
mod polygon_repair;
mod presigned_http;
mod profile_json_dump;
mod publication_metadata;
mod serve;
mod sharded;
mod stats_facade;
mod tiles_facade;

/// Cargo doesn't warn about a file no `mod` names; its tests would never run.
#[test]
fn every_file_here_is_a_module() {
    let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/cli_suite");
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
