//! Conformance validator for GeoParquet overview files (spec §6.2).
//!
//! [`validate_file`] opens a file, parses its footer, and runs the full §6.2
//! checklist, returning a [`ValidationReport`] with one pass/fail entry per
//! check. It reports **all** failures (it is not fail-fast), so a producer can
//! see every structural problem in one pass.
//!
//! The validator checks *structure*, not cartographic quality (§6.2): whether
//! the file is a valid GeoParquet 1.1 overview file per this spec, not whether
//! its coarse levels are good renderings.

use std::fs::File;
use std::path::Path;
use std::sync::Arc;

use tylertoo_io::ParquetMetaData;

use crate::resolved_schema::ResolvedSchema;

use super::level::Generalization;

/// Result of a single conformance check.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct CheckResult {
    /// Short stable identifier for the check (e.g. `"rows_match_footer"`).
    pub name: String,
    /// Whether the check passed.
    pub passed: bool,
    /// Human-readable detail (why it passed/failed).
    pub message: String,
}

/// A collected report of every conformance check run against a file.
#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub struct ValidationReport {
    /// One entry per check, in the order they were run.
    pub checks: Vec<CheckResult>,
}

impl ValidationReport {
    pub(super) fn pass(&mut self, name: &str, message: impl Into<String>) {
        self.checks.push(CheckResult {
            name: name.to_string(),
            passed: true,
            message: message.into(),
        });
    }

    pub(super) fn fail(&mut self, name: &str, message: impl Into<String>) {
        self.checks.push(CheckResult {
            name: name.to_string(),
            passed: false,
            message: message.into(),
        });
    }

    /// `true` iff every check passed.
    pub fn is_valid(&self) -> bool {
        self.checks.iter().all(|c| c.passed)
    }

    /// Iterator over the failing checks.
    pub fn failures(&self) -> impl Iterator<Item = &CheckResult> {
        self.checks.iter().filter(|c| !c.passed)
    }

    /// Fail a file written under a zoom ceiling: it holds a part of its data.
    pub(super) fn check_complete(&mut self, generalization: Option<&Generalization>) {
        if let Some(z) = generalization.and_then(|g| g.zoom_ceiling) {
            self.fail(
                "complete_pyramid",
                format!(
                    "partial overview: built with a zoom ceiling of z{z} (the coarse job of \
                     a sharded build), so what only finer levels draw is not in it; export \
                     it only with a zoom ceiling of at most z{z}"
                ),
            );
        }
    }

    /// Whether a specific named check passed. `None` if it was not run.
    pub fn check_passed(&self, name: &str) -> Option<bool> {
        self.checks
            .iter()
            .find(|c| c.name == name)
            .map(|c| c.passed)
    }
}

/// Errors that prevent a validation run from starting at all (I/O, footer).
///
/// The messages carry no path and no "io error:" prefix: every caller
/// already says `could not open '<path>': ` in front (#452).
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum CheckError {
    /// I/O error opening the file.
    #[error("{0}")]
    Io(#[from] std::io::Error),
    /// Underlying parquet error (footer could not be parsed).
    #[error(
        "cannot read the Parquet footer: {}",
        crate::input::parquet_error_detail(.0)
    )]
    // #437: hidden, so the third-party payload type is not stable API.
    #[doc(hidden)]
    Parquet(#[source] tylertoo_io::ParquetError),
}

#[doc(hidden)]
impl From<tylertoo_io::ParquetError> for CheckError {
    fn from(e: tylertoo_io::ParquetError) -> Self {
        CheckError::Parquet(e)
    }
}

/// Validate an overview file at `path` against the §6.2 conformance checklist:
/// its footer, then every row.
///
/// # Errors
///
/// Returns a [`CheckError`] if the file cannot be opened or its Parquet footer
/// cannot be parsed. Failed conformance checks are reported in the
/// [`ValidationReport`], not as an error.
pub fn validate_file<P: AsRef<Path>>(path: P) -> Result<ValidationReport, CheckError> {
    let file = File::open(path.as_ref())?;
    let metadata = tylertoo_io::read_parquet_metadata(&file)?;
    Ok(validate(file, &metadata))
}

fn validate(file: File, metadata: &Arc<ParquetMetaData>) -> ValidationReport {
    let mut report = ValidationReport::default();
    let reader = match tylertoo_io::reader_metadata(Arc::clone(metadata)) {
        Ok(reader) => reader,
        Err(e) => {
            report.fail(
                "arrow_schema_decodes",
                format!("the footer's ARROW:schema cannot be decoded: {e}"),
            );
            return report;
        }
    };
    let resolved = match ResolvedSchema::from_parquet(reader.schema(), metadata) {
        Ok(resolved) => resolved,
        Err(e) => {
            report.fail("resolved_schema", e.to_string());
            return report;
        }
    };
    match super::levels::overviews_json(metadata) {
        Some(json) => super::levels::check::validate(file, &reader, json, &resolved),
        None => {
            report.fail("overviews_key_present", "'geo:overviews' footer key absent");
            report
        }
    }
}

/// Fuzz hook (#633): decode `thrift` as a Parquet footer (the bytes before
/// the trailing length and `PAR1`) and put it through every tylertoo reader
/// that works on footer metadata alone.
///
/// That is: this module's §6.2 checklist (its page reads fail: there is no
/// file), the row-group bbox readers (covering columns and native geo statistics), the
/// spill-size and batch-size heuristics, and `--filter` pushdown over the
/// footer's column statistics, with a few filters bound to the footer's own
/// columns. The footer goes through the owner's decode
/// ([`tylertoo_io::decode_footer`]: the #690 pre-check, then parquet-rs
/// inside the panic boundary), and the embedded `ARROW:schema` is left to
/// the whole-file targets. Only the `fuzz/` crate calls this; the `fuzzing`
/// feature is never on in a normal build.
#[cfg(feature = "fuzzing")]
#[doc(hidden)]
pub fn fuzz_parquet_footer(thrift: &[u8]) -> Result<ValidationReport, tylertoo_io::ParquetError> {
    use super::filter::{BoundFilter, CmpOp, FilterExpr, Literal};
    use super::level::Crs;

    // The owner's decode (#779): the #690 pre-check, then parquet-rs's
    // decode inside the panic boundary.
    let md = tylertoo_io::decode_footer(thrift)?;
    // With no file behind it, every page read fails.
    let report = validate(tempfile::tempfile()?, &Arc::new(md.clone()));

    let n = md.num_row_groups();
    let _ = crate::covering::extract_row_group_bounds_from_metadata(&md);
    let geom = crate::covering::resolve_geometry_column_name(&md);
    for crs in [Crs::Epsg4326, Crs::Epsg3857] {
        let _ = crate::covering::extract_row_group_bounds_tiered(&md, crs, geom.as_deref());
    }

    let reader = tylertoo_io::reader_metadata(Arc::new(md.clone())).ok();
    if let Some(reader) = &reader {
        // A reader's setup from the footer alone, column splits included
        // (#876); with no file bytes, any page read fails.
        let _ = tylertoo_io::open_parquet_with_metadata(bytes::Bytes::new(), reader.clone())
            .with_decode_threads(4)
            .build();
    }
    let some: Vec<usize> = (0..n).step_by(2).collect();
    for selected in [None, Some(some.as_slice())] {
        let _ = crate::input::selected_compressed_bytes(&md, selected);
        if let Some(reader) = &reader {
            let _ = tylertoo_io::read_batch_plan(
                reader,
                selected,
                None,
                8192,
                tylertoo_io::byte_array_limit(),
            );
        }
        let _ = tylertoo_io::largest_byte_array_column(&md, selected, |i| i % 2 == 0);
    }

    // Without the key-value metadata: the embedded `ARROW:schema` hint is
    // arrow-ipc's to decode (guarded by the owner since #779, #683);
    // `overview_file` and `remote_footer` reach that through the real open.
    // Here the filters only need column names and types.
    if let Ok(schema) = tylertoo_io::schema_without_metadata(&md) {
        for field in schema.fields() {
            let column = field.name().clone();
            let filters = [
                FilterExpr::IsNull {
                    column: column.clone(),
                    negated: true,
                },
                FilterExpr::Compare {
                    column: column.clone(),
                    op: CmpOp::Gt,
                    value: Literal::Number(0.0),
                },
                FilterExpr::Compare {
                    column: column.clone(),
                    op: CmpOp::Le,
                    value: Literal::String("m".into()),
                },
                FilterExpr::In {
                    column,
                    values: vec![Literal::Bool(true), Literal::Timestamp(0)],
                    negated: false,
                },
            ];
            for f in filters {
                if let Ok(bound) = BoundFilter::bind(&f, &schema, &[]) {
                    let _ = bound.select_row_groups(&md);
                }
            }
        }
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use arrow_array::{BinaryArray, Int64Array, RecordBatch};
    use arrow_schema::{DataType, Field, Schema};
    use std::sync::Arc;

    /// #452: callers prefix the path ("could not open 'x': ..."), so the
    /// error itself must not add "io error:" / "parquet error: Parquet
    /// error:" layers on top.
    #[test]
    fn open_errors_carry_no_stuttering_prefix() {
        let dir = tempfile::tempdir().unwrap();
        let msg = validate_file(dir.path().join("missing.parquet"))
            .unwrap_err()
            .to_string();
        assert!(msg.starts_with("No such file"), "{msg}");

        let corrupt = dir.path().join("corrupt.parquet");
        std::fs::write(&corrupt, b"definitely not parquet").unwrap();
        let msg = validate_file(&corrupt).unwrap_err().to_string();
        assert!(msg.contains("Corrupt footer"), "{msg}");
        assert!(!msg.to_lowercase().contains("parquet error"), "{msg}");
    }

    #[test]
    fn plain_parquet_missing_key_fails() {
        use tylertoo_io::test_support::ArrowWriter;
        let tmp = tempfile::NamedTempFile::new().unwrap();
        let schema = Arc::new(Schema::new(vec![Field::new("a", DataType::Int64, false)]));
        let batch =
            RecordBatch::try_new(schema.clone(), vec![Arc::new(Int64Array::from(vec![1i64]))])
                .unwrap();
        {
            let file = File::create(tmp.path()).unwrap();
            let mut w = ArrowWriter::try_new(file, schema, None).unwrap();
            w.write(&batch).unwrap();
            w.close().unwrap();
        }
        let report = validate_file(tmp.path()).unwrap();
        assert!(!report.is_valid());
        assert_eq!(report.check_passed("overviews_key_present"), Some(false));
    }

    /// Writes a one-row-group file with `rows` rows of `row_bytes` bytes each
    /// in a binary column, and returns its footer.
    fn wide_rows_meta(rows: usize, row_bytes: usize) -> Arc<ParquetMetaData> {
        use tylertoo_io::test_support::ArrowWriter;
        let tmp = tempfile::NamedTempFile::new().unwrap();
        let schema = Arc::new(Schema::new(vec![Field::new(
            "geometry",
            DataType::Binary,
            false,
        )]));
        let row = vec![7u8; row_bytes];
        let values: Vec<&[u8]> = (0..rows).map(|_| row.as_slice()).collect();
        let batch = RecordBatch::try_new(schema.clone(), vec![Arc::new(BinaryArray::from(values))])
            .unwrap();
        {
            let file = File::create(tmp.path()).unwrap();
            let mut w = ArrowWriter::try_new(file, schema, None).unwrap();
            w.write(&batch).unwrap();
            w.close().unwrap();
        }
        tylertoo_io::read_parquet_metadata(&File::open(tmp.path()).unwrap()).unwrap()
    }

    #[test]
    fn read_batch_plan_lowers_the_default_for_wide_rows() {
        // #607: 4 MiB rows put 1024 of them at 4 GiB, past arrow's i32
        // offsets. The owner's cap keeps a batch near 1 GiB: 256 rows.
        let md = tylertoo_io::reader_metadata(wide_rows_meta(4, 4 << 20)).unwrap();
        let rows =
            tylertoo_io::read_batch_plan(&md, None, None, 1024, tylertoo_io::byte_array_limit());
        assert!(rows < 1024, "{rows}");
        assert!((rows as u64) * (4 << 20) <= 1 << 31, "{rows}");
    }

    #[test]
    fn read_batch_plan_keeps_the_default_for_narrow_rows() {
        let md = tylertoo_io::reader_metadata(wide_rows_meta(16, 100)).unwrap();
        assert_eq!(
            tylertoo_io::read_batch_plan(&md, None, None, 1024, tylertoo_io::byte_array_limit()),
            1024
        );
    }
}
