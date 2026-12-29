//! Fuzz the footer's `geo:overviews` JSON (untrusted-bytes surface: this
//! string comes verbatim from any file a user opens): its parse and the
//! rules every open checks.
#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    if let Ok(json) = std::str::from_utf8(data) {
        let _ = tylertoo_core::internal::overview::reader::fuzz_footer_json(json);
    }
});
