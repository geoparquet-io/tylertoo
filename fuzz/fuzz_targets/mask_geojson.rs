//! Fuzz the GeoJSON reader behind `--mask` (untrusted-bytes surface: a
//! boundary file someone else wrote), and its projection to Web Mercator.
#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let _ = tylertoo_core::internal::overview::fuzz_mask_geojson(data);
});
