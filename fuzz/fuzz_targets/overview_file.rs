//! Fuzz a whole overview file through `LevelsReader` and `validate`
//! (untrusted-bytes surface: the file handed to `export-pmtiles` or
//! `validate`): footer, `geo:overviews`, pruning, and a full read of every
//! level.
#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let _ = tylertoo_core::internal::overview::reader::fuzz_overview_file(data);
});
