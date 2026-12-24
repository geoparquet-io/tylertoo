//! Fuzz `world::Grid::unpack` (untrusted-bytes surface: the per-level
//! geometry columns of an overview file, #870). The first byte picks the
//! grid; what unpacks must pack and unpack to itself.
#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let _ = tylertoo_core::internal::world::fuzz_unpack(data);
});
