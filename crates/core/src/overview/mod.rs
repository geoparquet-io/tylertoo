//! GeoParquet multi-resolution overviews (COG-style vector overviews) —
//! the product pipeline of this crate.
//!
//! This subtree implements the overview generalization pipeline:
//! read gpio-sorted GeoParquet → per-level
//! grid cell-winner thinning (`assign`) → per-level **world-space**
//! geometry simplification with tolerance derived from level GSD, not
//! tile pixels (`simplify`) → level-banded GeoParquet writer (`writer`),
//! with the shared metadata model in `level`. The conversion itself does
//! no tile clipping, no MVT, no PMTiles; `export` then turns an overview
//! file into a PMTiles archive (one zoom per level), and `check` validates
//! files against the overviews spec.

pub mod accumulate;
#[cfg(test)]
mod accumulate_type_tests;
mod area;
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
mod entry;
pub mod export;
pub mod filter;
#[cfg(test)]
mod filter_property_tests;
#[cfg(test)]
mod hostile;
mod junction;
pub mod ladder;
pub mod layer_column;
pub mod level;
pub(crate) mod levels;
#[cfg(test)]
#[path = "../../tests/levels_support/mod.rs"]
mod levels_support;
pub mod mask;
mod memory;
mod memory_limit;
pub mod number;
pub use memory_limit::memory_limit_in_force;
#[cfg(test)]
mod min_zoom_tests;
#[cfg(test)]
pub(crate) mod once_shard_tests;
mod pass2;
#[cfg(test)]
pub(crate) mod pass2_tests;
mod pipe;
mod plan_state;
mod read;
#[cfg(feature = "fuzzing")]
#[doc(hidden)]
pub use mask::fuzz_mask_geojson;
#[cfg(feature = "fuzzing")]
#[doc(hidden)]
pub use plan_state::fuzz_convert_plan;
mod procmem;
mod procstat;
pub mod properties;
pub mod reader;
#[cfg(test)]
mod route_tests;
pub mod simplify;
mod source;
mod stream;
#[cfg(test)]
pub(crate) mod testutil;
pub mod tiles;
pub mod writer;
