//! What opening an overview file can fail with. The reader is
//! [`super::levels::reader`].

/// Errors produced when opening or reading an overview file.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum ReaderError {
    /// I/O error opening the backing file.
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    /// Underlying parquet error (footer parse, row-group read).
    #[error("parquet error: {}", crate::input::parquet_error_detail(.0))]
    // #437: hidden, so the third-party payload type is not stable API.
    #[doc(hidden)]
    Parquet(#[source] tylertoo_io::ParquetError),
    /// The overview file could not be opened (#452: the bare [`Self::Io`]
    /// named no file). Not a `#[source]`, so `Caused by:` chains do not
    /// repeat the reason.
    #[error("cannot open {path}: {error}")]
    #[non_exhaustive]
    Open {
        /// The file as given.
        path: String,
        /// The underlying I/O error.
        error: std::io::Error,
    },
    /// The overview file's Parquet footer could not be read (#452).
    #[error(
        "cannot read the Parquet footer of {path}: {}",
        crate::input::parquet_error_detail(.error)
    )]
    #[non_exhaustive]
    Footer {
        /// The file as given.
        path: String,
        /// The underlying Parquet error.
        #[doc(hidden)]
        error: tylertoo_io::ParquetError,
    },
    /// The `geo:overviews` footer key is absent — not an overview file.
    #[error(
        "{path} has no 'geo:overviews' footer key: not an overview file (make one with \
         `tylertoo overview`)"
    )]
    #[non_exhaustive]
    MissingOverviewsKey {
        /// The file as given.
        path: String,
    },
    /// The file is of an older format, or its footer contradicts itself.
    #[error("invalid overview file: {0}")]
    Conformance(String),
}

/// Fuzz hook (#633): treat `bytes` as an overview file handed to `tylertoo
/// export` or `validate`, and run what each reads: [`super::check::validate_file`],
/// then the reader's open and every level's selection, statistics and rows.
/// The file goes through a temp file because both open a path. Returns the
/// rows read. Only the `fuzz/` crate calls this; the `fuzzing` feature is
/// never on in a normal build.
#[cfg(feature = "fuzzing")]
#[doc(hidden)]
pub fn fuzz_overview_file(bytes: &[u8]) -> Result<usize, Box<dyn std::error::Error + Send + Sync>> {
    use std::io::Write as _;
    let mut file = tempfile::NamedTempFile::new()?;
    file.write_all(bytes)?;
    file.flush()?;

    let _ = super::check::validate_file(file.path());
    Ok(super::levels::reader::LevelsReader::open(file.path())?.fuzz_read()?)
}

/// Fuzz hook: parse and check a `geo:overviews` object, as every open does.
/// Returns its levels. Only the `fuzz/` crate calls this.
#[cfg(feature = "fuzzing")]
#[doc(hidden)]
pub fn fuzz_footer_json(json: &str) -> Result<usize, impl std::error::Error> {
    super::levels::LevelsMeta::from_json(json).map(|meta| meta.levels.len())
}
