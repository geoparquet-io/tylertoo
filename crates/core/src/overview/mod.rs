//! GeoParquet multi-resolution overviews (COG-style vector overviews) —
//! the product pipeline of this crate.
//!
//! This subtree implements the overview generalization pipeline defined in
//! `context/OVERVIEWS_SPEC.md`: read gpio-sorted GeoParquet → per-level
//! grid cell-winner thinning (`assign`) → per-level **world-space**
//! geometry simplification with tolerance derived from level GSD, not
//! tile pixels (`simplify`) → level-banded GeoParquet writer (`writer`),
//! with the shared metadata model in `level`. The conversion itself does
//! no tile clipping, no MVT, no PMTiles; `export` then turns an overview
//! file into a PMTiles archive (one zoom per level), and `check` validates
//! files against the spec (§6.2).

pub mod accumulate;
pub mod assign;
mod assign_stream;
pub mod auto_zoom;
pub(crate) mod cells;
pub mod check;
pub mod cluster;
pub mod coalesce;
pub mod config;
pub mod convert;
mod disk;
#[cfg_attr(not(test), expect(dead_code, reason = "#870 S7 wires it into pass 2"))]
mod entry;
pub mod export;
pub mod filter;
#[cfg(test)]
mod hostile;
mod junction;
pub mod ladder;
pub mod layer_column;
pub mod level;
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "#840 S7 wires it into convert and export")
)]
pub(crate) mod levels;
#[cfg(test)]
#[path = "../../tests/levels_support/mod.rs"]
mod levels_support;
pub mod mask;
mod memory;
mod memory_limit;
#[cfg(test)]
mod once_shard_tests;
mod pass2;
#[cfg(test)]
mod pass2_tests;
mod pipe;
mod plan_state;
mod read;
#[cfg(feature = "fuzzing")]
#[doc(hidden)]
pub use plan_state::fuzz_convert_plan;
mod procmem;
mod procstat;
pub mod properties;
pub mod reader;
pub mod simplify;
mod source;
mod stream;
#[cfg(test)]
pub(crate) mod testutil;
pub mod tiles;
pub mod writer;
