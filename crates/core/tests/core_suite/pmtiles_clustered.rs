//! The `clustered` header flag must tell the truth about the bytes on disk.
//!
//! PMTiles v3's `clustered` byte promises a reader that tile data can be
//! streamed in directory order (ascending tile id) without seeking backward
//! past unread bytes, and go-pmtiles `verify` checks exactly this. Export adds
//! tiles in ascending tile-id order (#506), so the flag must be `true`, AND it
//! must match the independent, file-side re-derivation of the same predicate
//! ([`verify_clustered`]) — so the writer and a go-pmtiles-style verifier can
//! never disagree about one archive, in either direction.

use tylertoo_core::internal::pmtiles_writer::verify_clustered;

use crate::fixture;

#[test]
fn header_clustered_flag_matches_the_actual_entry_layout() {
    use tylertoo_core::internal::overview::convert::{
        convert_to_overviews, ConvertOptions, LevelPlan,
    };
    use tylertoo_core::internal::overview::export::{export_pmtiles, ExportOptions};
    use tylertoo_core::internal::pmtiles_writer::Header;

    let Some(fixture_path) = fixture::realdata("fieldmaps-madagascar-adm4.parquet") else {
        return;
    };

    let overview = tempfile::Builder::new()
        .suffix(".parquet")
        .tempfile()
        .expect("overview tempfile");
    let output = tempfile::Builder::new()
        .suffix(".pmtiles")
        .tempfile()
        .expect("output tempfile");

    convert_to_overviews(
        &fixture_path,
        overview.path(),
        &ConvertOptions::default().with_levels(LevelPlan::ZoomRange {
            min_zoom: 0,
            max_zoom: 10,
        }),
    )
    .expect("convert");
    export_pmtiles(overview.path(), output.path(), &ExportOptions::default()).expect("export");

    let bytes = std::fs::read(output.path()).expect("read exported archive");
    let header = Header::from_bytes(&bytes).expect("parse header");
    let actually_clustered =
        verify_clustered(output.path()).expect("verify_clustered on the exported archive");

    assert!(
        header.clustered,
        "export now writes tiles in ascending PMTiles tile-id order (#506); \
         a real export archive must be genuinely clustered"
    );
    assert_eq!(
        header.clustered, actually_clustered,
        "the header's `clustered` claim must match what the directory's own \
         offsets deliver — a writer bug that hardcodes the flag would slip \
         past a check that only inspects one side of this equation"
    );

    eprintln!(
        "export header.clustered={}, independently verified={}",
        header.clustered, actually_clustered
    );
}
