//! Input-source abstraction: local files or remote objects (issue #210).
//!
//! An input is an [`InputSource`]: a local file, or an object in remote storage
//! (`s3://`, `https://`, `http://`, `gs://`) served to the *synchronous*
//! parquet reader plumbing through the [`tylertoo_io::ChunkReader`] trait:
//!
//! - the parquet footer is fetched with range requests,
//! - each column chunk of each *selected* row group is fetched as ONE byte
//!   range, the first time the sync reader touches it (the buffered
//!   range-fetch adapter: the page reader's many small header/page reads
//!   are served from the whole-chunk buffer).
//!
//! Fetches never extend past a column chunk **by design**: only chunks the
//! parquet reader actually touches are requested. This is what makes the
//! composition with `--bbox` row-group pruning (#102 / PR #207) the headline
//! feature — pruned row groups are never requested at all, so a city-scale
//! extract from a country-scale remote file moves only a fraction of the
//! object's bytes. [`InputSource::fetch_stats`] exposes request/byte
//! counters so callers (and tests) can verify that property.
//!
//! The streaming pipeline re-reads the input across several passes (assign,
//! coarse levels, finest streamed last). Each [`InputSource::open`] of a
//! remote source reuses a cached parsed footer, and fetched column chunks are
//! served from the cheapest tier that holds them:
//!
//! - **L1**, a bounded in-memory cache (insertion-order eviction) sized to the
//!   largest row group's working set (floored at
//!   `remote::CHUNK_CACHE_MAX_BYTES`), so a row group larger than the floor
//!   does not thrash — the fix for the per-page re-fetch of an oversized column
//!   chunk (issue #261);
//! - **L2**, a local on-disk spill of every chunk ever fetched, so a chunk
//!   evicted from L1 between passes is drained from local disk instead of the
//!   network — this bounds remote traffic to ≈1× the object regardless of pass
//!   or level count (issue #219; without it a full-file remote convert moved
//!   ~3× the object);
//! - **L3**, one network range request, taken only on the first touch of a
//!   chunk.
//!
//! See the `ENVIRONMENT` const in `environment.rs` for the staging controls.
//!
//! Remote support is compiled behind the `remote` cargo feature; the CLI and
//! Python bindings enable it by default. Without the feature, URL inputs
//! fail with a clear `InputError::RemoteDisabled` error.

// Environment variable names are shared with the generated reference.
pub(crate) const CONCURRENCY_VAR: &str = "TYLERTOO_STAGING_CONCURRENCY";
pub(crate) const MEM_BUDGET_VAR: &str = "TYLERTOO_STAGING_MEM_BUDGET_BYTES";
pub(crate) const COALESCE_VAR: &str = "TYLERTOO_STAGING_COALESCE_BYTES";

use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};

use bytes::Bytes;
use serde::Serialize;
use tylertoo_io::ParquetError;
use tylertoo_io::ReaderMetadata;
use tylertoo_io::{ChunkReader, Length};

use tylertoo_io::ParquetSource;

/// Schemes recognized as remote inputs (when the `remote` feature is on).
const REMOTE_SCHEMES: &[&str] = &["s3", "s3a", "http", "https", "gs"];

/// Errors from opening or reading an [`InputSource`].
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum InputError {
    /// A saved convert plan belongs to a different version of an input.
    #[error("--plan: saved plan does not match this run: input {input:?} {field} was {saved:?} when the plan was saved but is {current:?} now. Re-run without --plan (add --save-plan to write a fresh one).")]
    #[non_exhaustive]
    PlanInputChanged {
        /// Input path or URL.
        input: String,
        /// Identity field that changed.
        field: &'static str,
        /// Value stored in the plan.
        saved: String,
        /// Value observed for this run.
        current: String,
    },
    /// A checked-I/O boundary refused the input.
    #[error(transparent)]
    // #437: hidden, so the internal `tylertoo_io` type is not stable API.
    #[doc(hidden)]
    Decode(tylertoo_io::Error),
    /// Local I/O error.
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    /// Parquet error (footer parse, reader construction).
    #[error("parquet error: {}", parquet_error_detail(.0))]
    // #437: hidden, so the third-party payload type is not stable API.
    #[doc(hidden)]
    Parquet(#[source] ParquetError),
    /// An input file could not be opened (#452: the bare [`Self::Io`] named
    /// no file). Not a `#[source]`: the message already carries the reason,
    /// and a source would repeat it in every `Caused by:` chain.
    #[error("cannot open {input}: {error}")]
    #[non_exhaustive]
    Open {
        /// Display name of the input (path or URL).
        input: String,
        /// The underlying I/O error.
        error: std::io::Error,
    },
    /// An input's Parquet footer could not be read or fetched (#452: the
    /// bare [`Self::Parquet`] named no file).
    #[error("cannot read the Parquet footer of {input}: {}", parquet_error_detail(.error))]
    #[non_exhaustive]
    Footer {
        /// Display name of the input (path or URL).
        input: String,
        /// The underlying Parquet error.
        #[doc(hidden)]
        error: ParquetError,
    },
    /// The input is an overview file that is no source. Its format is older than
    /// this build reads, so its rows repeat each feature once per level, or a
    /// job of a sharded build kept it, so it holds only a part of the features.
    #[error("{input}: {reason}")]
    #[non_exhaustive]
    OldOverview {
        /// Display name of the input (path or URL).
        input: String,
        /// What is wrong with the file, and what to do.
        reason: String,
    },
    /// The input looks like a URL but uses a scheme we do not support.
    #[error(
        "unsupported input URL scheme `{scheme}://` in {url:?}: supported inputs are \
         local paths and s3://, https://, http://, gs:// URLs"
    )]
    #[non_exhaustive]
    UnsupportedScheme {
        /// The unrecognized scheme.
        scheme: String,
        /// The full input string.
        url: String,
    },
    /// A remote URL was supplied but the crate was built without `remote`.
    #[cfg(not(feature = "remote"))]
    #[error(
        "remote input {0:?} requires tylertoo-core's `remote` feature (the official \
         CLI and Python builds enable it; rebuild with `--features remote`)"
    )]
    RemoteDisabled(String),
    /// The remote object store rejected a request.
    #[cfg(feature = "remote")]
    #[error("remote input error for {url}: {source}")]
    #[non_exhaustive]
    Remote {
        /// The input URL.
        url: String,
        /// The underlying object-store error (#437: hidden, so the
        /// `object_store` type is not stable API).
        #[doc(hidden)]
        #[source]
        source: object_store::Error,
    },
    /// Remote configuration problem (bad URL, missing region, ...).
    #[cfg(feature = "remote")]
    #[error("{0}")]
    RemoteConfig(String),
    /// Arrow error surfaced while decoding record batches from a stream.
    #[error("arrow error: {0}")]
    // #437: hidden, so the third-party payload type is not stable API.
    #[doc(hidden)]
    Arrow(#[source] arrow_schema::ArrowError),
    /// A partition of a multi-file input does not match the first partition
    /// (schema shape, geometry extension metadata, or CRS).
    #[error("incompatible input partition {offender:?}: {detail} (first partition: {first:?})")]
    #[non_exhaustive]
    IncompatiblePartition {
        /// Display name of the reference (first) partition.
        first: String,
        /// Display name of the partition that failed validation.
        offender: String,
        /// What differs.
        detail: String,
    },
    /// A directory or glob input matched no `.parquet` files.
    #[error("no .parquet files found for input {input:?}")]
    #[non_exhaustive]
    NoParquetInputs {
        /// The original input string (directory path or glob pattern).
        input: String,
    },
    /// An `http(s)://` URL naming a prefix ("directory"). Generic HTTP has
    /// no listing API, so the objects must be named explicitly; `s3://` and
    /// `gs://` prefixes are listed natively.
    #[error(
        "cannot list objects under {url:?}: http(s) prefixes have no generic \
         listing API. Pass the object URLs explicitly with --files-from \
         <manifest> (one per line); s3:// and gs:// prefixes are listed \
         natively"
    )]
    #[non_exhaustive]
    RemotePrefixUnsupported {
        /// The rejected URL.
        url: String,
    },
    /// The `--files-from` manifest itself could not be read.
    #[error(
        "cannot read --files-from manifest {:?}: {source}",
        redact_path(Path::new(path))
    )]
    #[non_exhaustive]
    ManifestRead {
        /// The manifest path as supplied.
        path: String,
        /// The underlying I/O error.
        #[source]
        source: std::io::Error,
    },
    /// An explicitly listed input (a `--files-from` manifest line or a
    /// Python input-list entry) does not exist as a local file. Listed
    /// entries are single files/objects only — no directory, glob, or
    /// prefix expansion.
    #[error("{context}: input {input:?} does not exist or is not a file")]
    #[non_exhaustive]
    MissingListedInput {
        /// Where the entry came from (manifest line / list position).
        context: String,
        /// The offending entry.
        input: String,
    },
    /// A glob input string is not a valid glob pattern.
    #[error("invalid glob pattern {pattern:?}: {message}")]
    #[non_exhaustive]
    GlobPattern {
        /// The pattern as supplied.
        pattern: String,
        /// The glob crate's error message.
        message: String,
    },
}

#[doc(hidden)]
impl From<arrow_schema::ArrowError> for InputError {
    fn from(e: arrow_schema::ArrowError) -> Self {
        InputError::Arrow(e)
    }
}

impl crate::error::Classify for InputError {
    /// An input the read boundary refused as hostile is
    /// [`ErrorKind::Input`](crate::error::ErrorKind::Input); any other read
    /// failure is a failed run.
    fn kind(&self) -> crate::error::ErrorKind {
        crate::error::fallback_kind(self)
    }
}

#[doc(hidden)]
impl From<tylertoo_io::Error> for InputError {
    fn from(e: tylertoo_io::Error) -> Self {
        InputError::Decode(e)
    }
}

#[doc(hidden)]
impl From<ParquetError> for InputError {
    fn from(e: ParquetError) -> Self {
        InputError::Parquet(e)
    }
}

/// A [`ParquetError`]'s message without the `Parquet error: ` prefix its
/// `Display` adds to [`ParquetError::General`], so a message that already
/// says what failed does not say "Parquet error" twice (#452).
pub(crate) fn parquet_error_detail(error: &ParquetError) -> String {
    match error {
        ParquetError::General(message) => message.clone(),
        // The owner's typed errors (#779) travel as `External`: show them,
        // not parquet's "External: " prefix.
        ParquetError::External(inner) => inner.to_string(),
        other => other.to_string(),
    }
}

/// Byte/request counters for a remote input. `Serialize` so conversion
/// reports can carry it (benchmark tasks).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Default)]
#[non_exhaustive]
pub struct FetchStats {
    /// Number of range GET requests issued (HEAD not included).
    pub requests: u64,
    /// Total bytes fetched across all range requests.
    pub bytes_fetched: u64,
    /// Total size of the remote object in bytes.
    pub object_size: u64,
}

/// A conversion input: a local parquet file or a remote parquet object.
///
/// `Clone` is cheap: the local variant clones a path, the remote variant
/// clones `Arc` handles — clones share the fetch counters, chunk cache,
/// disk spill, and cached footer of the original.
#[derive(Debug, Clone)]
pub enum InputSource {
    /// A local filesystem path.
    Local(PathBuf),
    /// A remote object read over range requests.
    #[cfg(feature = "remote")]
    Remote(remote::RemoteSource),
}

impl InputSource {
    /// Classify a CLI-style input path. Anything shaped like `scheme://...`
    /// is treated as a URL (`file://` maps back to a local path); everything
    /// else is a local path.
    ///
    /// # Errors
    ///
    /// Returns an [`InputError`] if the path is a URL with an unsupported
    /// scheme, a remote URL in a build without the `remote` feature, or a
    /// remote URL the client cannot connect to.
    pub fn from_path(path: &Path) -> Result<Self, InputError> {
        let Some(s) = path.to_str() else {
            // Non-UTF-8 paths cannot be URLs; treat as local.
            return Ok(InputSource::Local(path.to_path_buf()));
        };
        Self::from_str_input(s)
    }

    /// [`InputSource::from_path`] for string inputs.
    ///
    /// # Errors
    ///
    /// Returns an [`InputError`] if `input` is a URL with an unsupported
    /// scheme, a remote URL in a build without the `remote` feature, or a
    /// remote URL the client cannot connect to.
    pub fn from_str_input(input: &str) -> Result<Self, InputError> {
        let Some(scheme) = url_scheme(input) else {
            return Ok(InputSource::Local(PathBuf::from(input)));
        };
        if scheme.eq_ignore_ascii_case("file") {
            let rest = &input[scheme.len() + 3..];
            return Ok(InputSource::Local(PathBuf::from(rest)));
        }
        if !REMOTE_SCHEMES
            .iter()
            .any(|s| scheme.eq_ignore_ascii_case(s))
        {
            return Err(InputError::UnsupportedScheme {
                scheme: scheme.to_string(),
                url: redact_query(input).into_owned(),
            });
        }
        #[cfg(feature = "remote")]
        {
            Ok(InputSource::Remote(remote::RemoteSource::connect(input)?))
        }
        #[cfg(not(feature = "remote"))]
        {
            Err(InputError::RemoteDisabled(redact_query(input).into_owned()))
        }
    }

    /// Whether this source is remote.
    pub fn is_remote(&self) -> bool {
        match self {
            InputSource::Local(_) => false,
            #[cfg(feature = "remote")]
            InputSource::Remote(_) => true,
        }
    }

    /// Metadata captured when the remote object was opened or listed.
    /// Local files continue to use filesystem metadata for plan binding.
    pub fn remote_meta(&self) -> Option<&tylertoo_io::RemoteObjectMeta> {
        match self {
            Self::Local(_) => None,
            #[cfg(feature = "remote")]
            Self::Remote(source) => Some(&source.object_meta),
        }
    }

    /// Human-readable name of the input (path or URL).
    pub fn display_name(&self) -> String {
        match self {
            InputSource::Local(p) => redact_path(p),
            #[cfg(feature = "remote")]
            InputSource::Remote(r) => r.url().to_string(),
        }
    }

    /// Open a parquet reader builder over this input.
    ///
    /// Local: opens the file and parses the footer (cheap, OS page cache).
    /// Remote: reuses a cached parsed footer after the first open, so the
    /// multi-pass streaming pipeline pays the footer fetch only once.
    ///
    /// Callers that open the same input REPEATEDLY — the pass-2 reader
    /// segments, above all — should use `Self::open_with_metadata` instead:
    /// a local footer parse is cheap once and quadratic in row groups times
    /// columns when paid per reader.
    ///
    /// # Errors
    ///
    /// Returns an [`InputError`] if the file cannot be opened or its Parquet
    /// footer cannot be read or fetched.
    pub fn open(&self) -> Result<ParquetSource<InputReader>, InputError> {
        match self {
            InputSource::Local(p) => {
                tylertoo_io::open_parquet(self.open_local(p)?).map_err(|error| InputError::Footer {
                    input: self.display_name(),
                    error,
                })
            }
            #[cfg(feature = "remote")]
            InputSource::Remote(r) => r.open_builder(),
        }
    }

    fn open_local(&self, path: &Path) -> Result<InputReader, InputError> {
        File::open(path)
            .map(InputReader::Local)
            .map_err(|error| InputError::Open {
                input: self.display_name(),
                error,
            })
    }

    /// Open a parquet reader builder over this input using ALREADY-PARSED
    /// footer metadata.
    ///
    /// "Cheap, OS page cache" is true of the file *read*, not of the parse:
    /// `ParquetMetaDataReader` decodes every row group's every column chunk
    /// descriptor, so a footer parse costs `O(row_groups` × columns) and the
    /// thrift decode of a many-row-group footer is measurable — 6.5-19 s for
    /// 1084 segment opens on the #494 Brazil fixture, paid once per reader
    /// opened. The caller already holds the parsed footer
    /// (`input_set::PartMeta`), so hand it over instead.
    ///
    /// Remote inputs ignore `meta` and take [`Self::open`]'s path: it already
    /// caches its `ReaderMetadata`, and opening also re-sizes the chunk
    /// cache from the footer, which is load-bearing (#261).
    pub(crate) fn open_with_metadata(
        &self,
        meta: &ReaderMetadata,
    ) -> Result<ParquetSource<InputReader>, InputError> {
        match self {
            InputSource::Local(p) => Ok(tylertoo_io::open_parquet_with_metadata(
                self.open_local(p)?,
                meta.clone(),
            )),
            #[cfg(feature = "remote")]
            InputSource::Remote(r) => r.open_builder(),
        }
    }

    /// Fetch counters for a remote source (`None` for local inputs).
    pub fn fetch_stats(&self) -> Option<FetchStats> {
        match self {
            InputSource::Local(_) => None,
            #[cfg(feature = "remote")]
            InputSource::Remote(r) => Some(r.fetch_stats()),
        }
    }

    /// The byte ranges fetched so far from a remote source (`None` for
    /// local inputs). Ordered by request time; used by tests to prove that
    /// bbox-pruned row groups are never downloaded.
    pub fn fetched_ranges(&self) -> Option<Vec<std::ops::Range<u64>>> {
        match self {
            InputSource::Local(_) => None,
            #[cfg(feature = "remote")]
            InputSource::Remote(r) => Some(r.fetched_ranges()),
        }
    }

    /// Place the remote-input disk spill (#219) in `dir` instead of the
    /// process temp dir (`$TMPDIR`) — issue #272. No-op for local inputs,
    /// which never spill. Call before reading: chunks already spilled stay
    /// in the previously created file; only the spill-file creation (lazy,
    /// on the first spilled chunk) honors the directory.
    pub fn set_spill_dir(&self, dir: Option<&Path>) {
        #[cfg(not(feature = "remote"))]
        let _ = dir;
        #[cfg(feature = "remote")]
        if let InputSource::Remote(r) = self {
            r.set_spill_dir(dir);
        }
    }

    /// Release the in-memory read cache (no-op for local files). For a
    /// remote source this clears the L1 chunk cache but KEEPS the disk
    /// spill and the cached footer, so a later touch of the same chunk is
    /// served from local disk, not the network. Called by multi-partition
    /// streams on part transitions to bound resident memory to one part's
    /// working set.
    pub fn release_read_cache(&self) {
        match self {
            InputSource::Local(_) => {}
            #[cfg(feature = "remote")]
            InputSource::Remote(r) => r.release_read_cache(),
        }
    }

    /// Drop everything a remote part's disk spill holds (#219), freeing its
    /// disk space at once (the spill file is anonymous). Later reads fetch
    /// over the network, or from whatever is staged next. No-op for a local
    /// file. Rolling staging ([`crate::input_set::ConvertSource::rolling_stage_window`])
    /// calls this once a read has finished with a part.
    pub(crate) fn release_spill(&self) {
        match self {
            InputSource::Local(_) => {}
            #[cfg(feature = "remote")]
            InputSource::Remote(r) => r.release_spill(),
        }
    }

    /// Set (or clear, with `None`) this part's rolling-staging window: see
    /// [`crate::input_set::ConvertSource::set_rolling_stage_window`]. No-op
    /// for a local file.
    #[cfg_attr(
        not(feature = "remote"),
        expect(clippy::unused_self, reason = "only a remote part stages")
    )]
    pub(crate) fn set_rolling_stage_window(&self, window: Option<u64>) {
        #[cfg(not(feature = "remote"))]
        let _ = window;
        #[cfg(feature = "remote")]
        if let InputSource::Remote(r) = self {
            r.set_rolling_stage_window(window);
        }
    }

    /// This part's rolling-staging window, `None` for a local file or when
    /// pass 0 stages the whole read up front.
    pub(crate) fn rolling_stage_window(&self) -> Option<u64> {
        match self {
            InputSource::Local(_) => None,
            #[cfg(feature = "remote")]
            InputSource::Remote(r) => r.rolling_stage_window(),
        }
    }

    /// Bytes this part's disk spill currently reserves (test seam).
    #[cfg(test)]
    pub(crate) fn spill_bytes(&self) -> u64 {
        match self {
            InputSource::Local(_) => 0,
            #[cfg(feature = "remote")]
            InputSource::Remote(r) => r.spill_bytes(),
        }
    }

    /// Drop a remote object's decoded footer (#815); a later open re-parses
    /// it, from the kept encoded tail when there is one.
    pub(crate) fn release_footer(&self) {
        match self {
            InputSource::Local(_) => {}
            #[cfg(feature = "remote")]
            InputSource::Remote(r) => r.release_footer(),
        }
    }

    /// Drop a remote object's kept encoded footer tail too, for a part the
    /// run never reads (#815); a later open re-fetches it.
    pub(crate) fn forget_footer(&self) {
        match self {
            InputSource::Local(_) => {}
            #[cfg(feature = "remote")]
            InputSource::Remote(r) => r.forget_footer(),
        }
    }

    /// Stage the selected row groups to the local disk spill up front (pass
    /// 0, #286/#287), coalescing each row group into one parallel range
    /// request so the later passes read entirely from disk. No-op for local
    /// inputs (the OS page cache already serves re-reads). `selected` (`None`
    /// = all) must match the row groups the passes will read, so pruned groups
    /// are never fetched and total traffic stays ≈1× (#219).
    ///
    /// # Errors
    ///
    /// Returns an [`InputError`] if fetching a remote row group or writing it
    /// to the spill fails.
    pub fn stage_row_groups(&self, selected: Option<&[usize]>) -> Result<(), InputError> {
        let plan = self.plan_staging(selected, None)?;
        stage_parts(&[(self, &plan)], unbudgeted_stage_admission()).map(|_| ())
    }

    /// This part's share of a pass-0 staging plan (#788): the column chunks
    /// of the `selected` row groups (`None` = all) whose root column is in
    /// `roots` (`None` = every column), as range requests. Built from the
    /// footer alone; empty for a local part, which never stages.
    ///
    /// # Errors
    ///
    /// Returns an [`InputError`] if a remote footer cannot be read or
    /// declares a column chunk outside the object (#430).
    #[cfg_attr(
        not(feature = "remote"),
        expect(
            clippy::unnecessary_wraps,
            reason = "only a remote part can fail to plan"
        )
    )]
    pub(crate) fn plan_staging(
        &self,
        selected: Option<&[usize]>,
        roots: Option<&[usize]>,
    ) -> Result<PartStaging, InputError> {
        #[cfg(not(feature = "remote"))]
        let _ = (selected, roots);
        match self {
            InputSource::Local(_) => Ok(PartStaging::default()),
            // A part the run reads nothing of stages nothing, and needs no
            // footer (#815 releases it).
            #[cfg(feature = "remote")]
            InputSource::Remote(_) if selected.is_some_and(<[usize]>::is_empty) => {
                Ok(PartStaging::default())
            }
            #[cfg(feature = "remote")]
            InputSource::Remote(r) => {
                let remote = r.plan_staging(selected, roots)?;
                Ok(PartStaging {
                    bytes_to_stage: remote.bytes_to_stage(),
                    bytes_to_fetch: remote.bytes_to_fetch(),
                    requests: remote.request_count(),
                    largest_request: remote.largest_request(),
                    remote,
                })
            }
        }
    }
}

/// Fetch every part's staging requests into its disk spill (pass 0,
/// #286/#287, #788), concurrently across parts (see
/// `remote::stage_parts`). Local parts are skipped.
///
/// # Errors
///
/// Returns an [`InputError`] if a fetch fails.
#[cfg_attr(
    not(feature = "remote"),
    expect(
        clippy::unnecessary_wraps,
        reason = "only a remote part can fail to stage"
    )
)]
pub(crate) fn stage_parts(
    parts: &[(&InputSource, &PartStaging)],
    budget: u64,
) -> Result<StagingReport, InputError> {
    #[cfg(not(feature = "remote"))]
    {
        let _ = (parts, budget);
        Ok(StagingReport::default())
    }
    #[cfg(feature = "remote")]
    {
        let remote: Vec<(&remote::RemoteSource, &remote::PartPlan)> = parts
            .iter()
            .filter_map(|&(source, plan)| match source {
                InputSource::Remote(r) => Some((r, &plan.remote)),
                InputSource::Local(_) => None,
            })
            .collect();
        remote::stage_parts(&remote, budget)
    }
}

/// Fetch the footers of `parts`' remote members, `in_flight` at a time, so
/// their parse reads them from memory instead of paying two round trips
/// each in turn (#817 R1). `landed(i)` is called once for every index of
/// `parts` as its footer is ready to parse: at once for a local part, on
/// arrival for a remote one. Best effort: a part whose prefetch fails is
/// fetched, and its error reported, by the parse.
pub(crate) fn prefetch_footers(
    parts: &[InputSource],
    in_flight: usize,
    retain_bytes: u64,
    mut landed: impl FnMut(usize),
) {
    #[cfg(feature = "remote")]
    let mut remote = Vec::new();
    for (i, source) in parts.iter().enumerate() {
        match source {
            #[cfg(feature = "remote")]
            InputSource::Remote(r) => remote.push((i, r)),
            _ => landed(i),
        }
    }
    #[cfg(feature = "remote")]
    remote::prefetch_footers(&remote, in_flight, retain_bytes, landed);
    #[cfg(not(feature = "remote"))]
    let _ = (in_flight, retain_bytes);
}

/// What one pass-0 staging did (#788): the `pass0` record of the profile
/// dump.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct StagingReport {
    /// Range requests that landed.
    pub(crate) requests: u64,
    /// Bytes those requests returned.
    pub(crate) bytes_fetched: u64,
    /// Most requests in flight at once, across every part.
    pub(crate) max_in_flight: u64,
    /// Requests that failed twice (once, then retried as their units); their
    /// chunks are read over the network when the passes touch them.
    pub(crate) failed_requests: u64,
    /// Column-chunk bytes those failed requests left unstaged.
    pub(crate) unstaged_bytes: u64,
    /// The first such failure, for the warning.
    pub(crate) first_error: Option<String>,
}

/// One part's share of a pass-0 staging plan (#788, see
/// [`InputSource::plan_staging`]). Empty for a local part.
#[derive(Debug, Default)]
pub(crate) struct PartStaging {
    bytes_to_stage: u64,
    bytes_to_fetch: u64,
    requests: usize,
    largest_request: u64,
    #[cfg(feature = "remote")]
    remote: remote::PartPlan,
}

impl PartStaging {
    /// Bytes of the requests still to make: [`Self::bytes_to_stage`] less
    /// what the spill already holds.
    pub(crate) fn bytes_to_fetch(&self) -> u64 {
        self.bytes_to_fetch
    }

    /// Compressed bytes of the column chunks this part stages: the selected
    /// row groups' projected chunks, whether or not an earlier staging
    /// already spilled some of them. It is the part's spill footprint, and
    /// with no earlier staging also the bytes the plan fetches (an excluded
    /// chunk or a pruned row group is never fetched, whatever the window).
    pub(crate) fn bytes_to_stage(&self) -> u64 {
        self.bytes_to_stage
    }

    /// Range requests the plan would make: 0 when every chunk it covers is
    /// already in the part's disk spill (or the part is local).
    pub(crate) fn request_count(&self) -> usize {
        self.requests
    }

    /// Bytes of the plan's largest request: what one request in flight
    /// holds in memory until it lands.
    pub(crate) fn largest_request(&self) -> u64 {
        self.largest_request
    }
}

/// The staging admission's resolved knobs (#290, #788), read once from the
/// `TYLERTOO_STAGING_*` environment. The run's memory budget grants pass 0
/// and the `--max-zoom auto` sample from them (`MemoryBudget::stage_requests`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct StageAdmission {
    /// Requests a run wants in flight: `TYLERTOO_STAGING_CONCURRENCY`, else
    /// the floor of [`Self::requests_for`] (8).
    pub(crate) max_concurrency: usize,
    /// Whether `TYLERTOO_STAGING_CONCURRENCY` set [`Self::max_concurrency`].
    pub(crate) concurrency_set: bool,
    /// Most requests [`Self::requests_for`] ever puts in flight.
    pub(crate) concurrency_cap: usize,
    /// Main's in-flight byte budget: `TYLERTOO_STAGING_MEM_BUDGET_BYTES`,
    /// else 256 MiB.
    pub(crate) mem_budget: u64,
    /// Whether `TYLERTOO_STAGING_MEM_BUDGET_BYTES` set [`Self::mem_budget`].
    pub(crate) mem_budget_set: bool,
}

impl StageAdmission {
    /// Remote requests to keep in flight when each holds `request_bytes`
    /// (#817 R1): what [`Self::mem_budget`] holds, never fewer than
    /// [`Self::max_concurrency`] nor more than [`Self::concurrency_cap`];
    /// exactly `TYLERTOO_STAGING_CONCURRENCY` when that is set. Remote
    /// requests are latency-bound, so a fixed count of small ones left the
    /// run waiting on round trips the byte budget could have overlapped.
    pub(crate) fn requests_for(&self, request_bytes: u64) -> usize {
        self.requests_within(request_bytes, self.max_concurrency)
    }

    /// Requests of `request_bytes` that [`Self::mem_budget`] holds, at least `floor`
    /// and at most [`Self::concurrency_cap`] (or `floor`, if larger);
    /// exactly `TYLERTOO_STAGING_CONCURRENCY` when that is set. The one
    /// in-flight count: [`Self::requests_for`] and pass 0's fetch loop,
    /// which runs a granted budget down to one request.
    pub(crate) fn requests_within(&self, request_bytes: u64, floor: usize) -> usize {
        if self.concurrency_set {
            return self.max_concurrency;
        }
        usize::try_from(self.mem_budget / request_bytes.max(1))
            .unwrap_or(usize::MAX)
            .clamp(floor, self.concurrency_cap.max(floor))
    }
}

/// The one accessor of the staging admission's knobs ([`StageAdmission`]).
pub(crate) fn stage_admission() -> StageAdmission {
    #[cfg(feature = "remote")]
    return remote::stage_admission();
    #[cfg(not(feature = "remote"))]
    StageAdmission {
        max_concurrency: 1,
        concurrency_set: false,
        concurrency_cap: 1,
        mem_budget: 0,
        mem_budget_set: false,
    }
}

/// The staging admission's byte budget for a caller that holds no run
/// memory budget: [`StageAdmission::mem_budget`]. The ONLY remaining
/// un-budgeted admission (#788): the public
/// [`crate::input_set::ConvertSource::stage_selected`] and
/// [`InputSource::stage_row_groups`] stage through it. A conversion's pass 0
/// and the `--max-zoom auto` sample are granted from the run's
/// `MemoryBudget` instead. Replacing this with a grant is a one-line change
/// here once those entry points have a budget to ask.
pub(crate) fn unbudgeted_stage_admission() -> u64 {
    stage_admission().mem_budget
}

/// Sum of the compressed byte sizes of the selected input row groups.
///
/// These are the bytes a remote convert will touch, and therefore the projected size of
/// the disk spill (#219): every touched chunk is staged locally exactly
/// once, so the spill grows to ≈ this number (issue #272 free-space
/// preflight). `None` selects every row group (a full-file read); indices
/// out of range are ignored. Single-file shape on purpose (metadata +
/// selection → bytes): a multi-partition source sums it across parts.
pub fn selected_compressed_bytes(
    metadata: &tylertoo_io::ParquetMetaData,
    selected_row_groups: Option<&[usize]>,
) -> u64 {
    selected_groups(metadata, selected_row_groups)
        .map(row_group_compressed_bytes)
        .fold(0, u64::saturating_add)
}

/// Iterate a footer selection in its supplied order, ignoring invalid indices.
/// With no selection, visit every row group. Counts and byte estimates share
/// these semantics for both single-file and multipart inputs.
pub(crate) fn selected_groups<'a>(
    metadata: &'a tylertoo_io::ParquetMetaData,
    selected: Option<&'a [usize]>,
) -> impl Iterator<Item = &'a tylertoo_io::RowGroupMetaData> {
    let groups = metadata.row_groups();
    let len = selected.map_or(groups.len(), <[usize]>::len);
    (0..len).filter_map(move |i| groups.get(selected.map_or(i, |picked| picked[i])))
}

/// A row group's compressed bytes as its footer declares them, saturating.
///
/// Not parquet-rs's `RowGroupMetaData::compressed_size`: that sums the
/// chunks' `i64` sizes unchecked, and a footer can declare any size (#686).
/// A negative chunk size counts as nothing.
pub(crate) fn row_group_compressed_bytes(rg: &tylertoo_io::RowGroupMetaData) -> u64 {
    rg.columns()
        .iter()
        .map(|col| col.compressed_size().max(0) as u64)
        .fold(0, u64::saturating_add)
}

/// Whether `scheme` is one of the recognized remote URL schemes.
#[cfg(feature = "remote")]
pub(crate) fn is_remote_scheme(scheme: &str) -> bool {
    REMOTE_SCHEMES
        .iter()
        .any(|s| scheme.eq_ignore_ascii_case(s))
}

/// Return the URL scheme of `input` if it is shaped like `scheme://rest`.
pub(crate) fn url_scheme(input: &str) -> Option<&str> {
    let (scheme, _) = input.split_once("://")?;
    if scheme.is_empty() {
        return None;
    }
    let mut chars = scheme.chars();
    let first = chars.next()?;
    if !first.is_ascii_alphabetic() {
        return None;
    }
    if chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.')) {
        Some(scheme)
    } else {
        None
    }
}

/// `input` with its URL query replaced by `?<redacted>` (#820), and its user
/// name and password by `<redacted>@`.
///
/// Every copy of an input that is displayed or persisted (logs, errors,
/// reports, plans) goes through this. A presigned S3 or Azure SAS URL
/// carries its signature in the query, and so can any other API, under any
/// parameter name, so no value is ever shown. The URL may stand behind a
/// prefix, as in a band's spec. A local path (no `://`) is returned as is:
/// `?` is a glob character there.
///
/// The result is also the input's identity in saved plans and shard plans.
/// So that a re-signed URL still matches its plan while `?file=a` and
/// `?file=b` do not, the parameters a re-signing does not change are hashed
/// into a tag, `?<redacted:1a2b3c4d>`; the signing parameters
/// (`signing_params`) are left out. A signing parameter missing from that
/// list only makes a re-signed URL fail its plan check, loudly.
pub fn redact_query(input: &str) -> std::borrow::Cow<'_, str> {
    if !input.contains(['@', '?']) || !input.contains("://") {
        return input.into();
    }
    let mut shown = String::with_capacity(input.len());
    let last_at = input.rfind('@');
    let mut remaining = input;
    while let Some((scheme, rest)) = remaining.split_once("://") {
        let last_at = last_at.and_then(|at| at.checked_sub(input.len() - rest.len()));
        let rest = append_redacted_authority(&mut shown, scheme, rest, last_at);
        let end = rest.find('#').unwrap_or(rest.len());
        let query = rest[..end].find('?').unwrap_or(end);
        let mut path = &rest[..query];
        let last_at = path.rfind('@');
        while let Some((scheme, nested)) = path.split_once("://") {
            let last_at = last_at.and_then(|at| at.checked_sub(query - nested.len()));
            path = append_redacted_authority(&mut shown, scheme, nested, last_at);
        }
        shown.push_str(path);
        shown.push_str(&redact_params(&rest[query..end]));
        remaining = &rest[end..];
    }
    shown.push_str(remaining);
    shown.into()
}

fn append_redacted_authority<'a>(
    shown: &mut String,
    scheme: &str,
    rest: &'a str,
    last_at: Option<usize>,
) -> &'a str {
    shown.push_str(scheme);
    shown.push_str("://");
    let len = userinfo_len(rest, last_at);
    if len != 0 {
        shown.push_str("<redacted>@");
    }
    &rest[len..]
}

/// `path` as a message shows it: a URL given for a local file is redacted
/// ([`redact_query`]). `clippy.toml` refuses [`Path::display`] for this.
pub fn redact_path(path: impl AsRef<Path>) -> String {
    redact_query(&path.as_ref().to_string_lossy()).into_owned()
}

/// The length of the user name and password, `@` included, that `rest`, a URL
/// past its `://`, starts with.
fn userinfo_len(rest: &str, last_at: Option<usize>) -> usize {
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..end];
    // With no `@` and no port in it, an unescaped `/`, `?` or `#` in the
    // password cut the authority short.
    let cut = !authority.contains('@')
        && !authority.starts_with('[')
        && (authority.split_once(':')).is_some_and(|(_, port)| port.parse::<u16>().is_err());
    if cut { last_at } else { authority.rfind('@') }.map_or(0, |at| at + 1)
}

/// What stands for `query`, which starts with its `?` or is empty.
fn redact_params(query: &str) -> String {
    let Some(params) = query.strip_prefix('?') else {
        return String::new();
    };
    let params: Vec<&str> = params.split('&').collect();
    let signing = signing_params(&params);
    // In URL order: an endpoint can select by order (the last `file=` wins).
    let kept: Vec<&str> = params
        .into_iter()
        .filter(|p| !p.is_empty() && !signing(&param_name(p)))
        .collect();
    let tag = if kept.is_empty() {
        String::new()
    } else {
        // 32 bits tell a plan's few inputs apart without fingerprinting a value.
        let hash = xxhash_rust::xxh3::xxh3_64(kept.join("&").as_bytes());
        format!(":{:08x}", hash >> 32)
    };
    format!("?<redacted{tag}>")
}

/// Which parameters of a query its signer set, so that re-signing changes
/// them: S3's `X-Amz-*`, GCS's `X-Goog-*`, and Azure SAS's signature,
/// validity window and signing-key fields. Each set counts only when its
/// signature is there: on an unsigned API, `st=2025` may pick the object.
fn signing_params(params: &[&str]) -> impl Fn(&str) -> bool {
    let has = |name: &str| params.iter().any(|p| param_name(p) == name);
    // Every account and service SAS carries its version, `sv`, with `sig`.
    let (s3, gcs, sas) = (
        has("x-amz-signature"),
        has("x-goog-signature"),
        has("sig") && has("sv"),
    );
    move |name: &str| {
        (s3 && name.starts_with("x-amz-"))
            || (gcs && name.starts_with("x-goog-"))
            || (sas
                && matches!(
                    name,
                    "sig" | "se" | "st" | "sv" | "skt" | "ske" | "skoid" | "sktid" | "sks" | "skv"
                ))
    }
}

/// A query parameter's name, lowercased.
fn param_name(param: &str) -> String {
    param
        .split('=')
        .next()
        .unwrap_or(param)
        .to_ascii_lowercase()
}

/// A [`ChunkReader`] over an [`InputSource`]: the type the parquet reader
/// plumbing is instantiated with.
#[derive(Debug)]
pub enum InputReader {
    /// Local file (delegates to parquet's own `File` impl).
    Local(File),
    /// Remote object; every `get_bytes` is one range request.
    #[cfg(feature = "remote")]
    Remote(remote::RemoteReader),
}

impl Length for InputReader {
    fn len(&self) -> u64 {
        match self {
            InputReader::Local(f) => f.len(),
            #[cfg(feature = "remote")]
            InputReader::Remote(r) => r.object_size(),
        }
    }
}

impl ChunkReader for InputReader {
    type T = Box<dyn Read + Send>;

    fn get_read(&self, start: u64) -> Result<Self::T, ParquetError> {
        match self {
            // Positional, not parquet's `File` reader, which seeks the
            // offset every clone of the handle shares (#876).
            InputReader::Local(f) => Ok(Box::new(std::io::BufReader::new(LocalRead {
                file: f.try_clone()?,
                pos: start,
            }))),
            #[cfg(feature = "remote")]
            InputReader::Remote(r) => Ok(Box::new(r.sequential_reader(start))),
        }
    }

    fn get_bytes(&self, start: u64, length: usize) -> Result<Bytes, ParquetError> {
        match self {
            InputReader::Local(f) => {
                let mut buf = vec![0; length];
                let mut done = 0;
                while done < length {
                    match read_at(f, &mut buf[done..], start.saturating_add(done as u64))? {
                        0 => {
                            return Err(ParquetError::EOF(format!(
                                "Expected to read {length} bytes, read only {done}"
                            )))
                        }
                        n => done += n,
                    }
                }
                Ok(buf.into())
            }
            #[cfg(feature = "remote")]
            InputReader::Remote(r) => r.get_bytes_range(start, length),
        }
    }
}

/// Every read is positional (a local file's reads share no cursor, a
/// remote one's are range requests), so column-split decode may read
/// through one [`InputReader`] from several threads.
impl tylertoo_io::ConcurrentChunkReader for InputReader {}

/// A local file read forward from `pos` without its shared offset.
struct LocalRead {
    file: File,
    pos: u64,
}

impl Read for LocalRead {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = read_at(&self.file, buf, self.pos)?;
        self.pos = self.pos.saturating_add(n as u64);
        Ok(n)
    }
}

/// One positional read of `file` at `at`, leaving any file offset alone.
fn read_at(file: &File, buf: &mut [u8], at: u64) -> std::io::Result<usize> {
    #[cfg(unix)]
    return std::os::unix::fs::FileExt::read_at(file, buf, at);
    #[cfg(windows)]
    return std::os::windows::fs::FileExt::seek_read(file, buf, at);
}

#[cfg(feature = "remote")]
mod s3_credentials;

#[cfg(feature = "remote")]
pub(crate) mod remote {
    //! Remote object-store backend (`remote` feature).

    use std::fs::File;
    use std::io::{Read, Seek, SeekFrom, Write};
    use std::ops::Range;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::Ordering;
    use std::sync::{Arc, Mutex};
    use std::time::Instant;

    use bytes::Bytes;
    use object_store::aws::{AmazonS3Builder, AmazonS3ConfigKey};
    use object_store::client::{
        HttpClient, HttpConnector, HttpError, HttpErrorKind, HttpRequest, HttpResponse, HttpService,
    };
    use object_store::gcp::{GoogleCloudStorageBuilder, GoogleConfigKey};
    use object_store::http::HttpBuilder;
    use object_store::path::Path as ObjectPath;
    // ObjectStoreExt: object_store 0.14 moved `get_range` and `head` off the
    // base trait onto an extension trait.
    use object_store::{
        ClientConfigKey, ClientOptions, GetOptions, ObjectStore, ObjectStoreExt, ObjectStoreScheme,
    };
    use tylertoo_io::ParquetError;
    use tylertoo_io::ReaderMetadata;
    use url::Url;

    use super::s3_credentials::{error_chain, not_configured, CachedCredentials};
    use super::{param_name, redact_path, redact_query, FetchStats, InputError, InputReader};

    /// Readahead for the *sequential* read path
    /// ([`tylertoo_io::ChunkReader::get_read`]). The page reader
    /// uses `get_read` only to thrift-decode page *headers* (tens of bytes;
    /// page data goes through exact-range `get_bytes`), so keep this small —
    /// and always clamp it to the surrounding column chunk (see
    /// [`SharedState::clamp_to_chunk`]) so a header read near a chunk
    /// boundary can never pull bytes from a bbox-pruned row group.
    const SEQUENTIAL_CHUNK: u64 = 8 * 1024;

    /// Shared tokio runtime driving `object_store`'s async I/O from our
    /// synchronous reader plumbing. Two worker threads: requests are issued
    /// one at a time per reader, so this only needs to run the HTTP client.
    fn runtime() -> &'static tokio::runtime::Runtime {
        #[expect(
            clippy::disallowed_types,
            reason = "#779: runtime, client and per-input caches; never diagnostic suppression"
        )]
        static RT: std::sync::OnceLock<tokio::runtime::Runtime> = std::sync::OnceLock::new();
        RT.get_or_init(|| {
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .thread_name("gpq-remote-io")
                .enable_all()
                .build()
                .expect("failed to build tokio runtime for remote input")
        })
    }

    /// State shared by all readers of one source: request/byte counters, the
    /// fetched-range log, and (once the footer is parsed) the column-chunk
    /// byte ranges used to clamp sequential readahead.
    #[derive(Debug, Default)]
    #[expect(
        clippy::disallowed_types,
        reason = "#779: per-operation caches, worker coordination and profiling; no diagnostic globals"
    )]
    struct SharedState {
        requests: std::sync::atomic::AtomicU64,
        bytes: std::sync::atomic::AtomicU64,
        ranges: Mutex<Vec<Range<u64>>>,
        /// Byte ranges of every column chunk, sorted by start; populated
        /// from the parsed footer on first open.
        chunk_ranges: std::sync::OnceLock<Vec<Range<u64>>>,
        /// The object's tail (footer + 8-byte trailer) and where it starts,
        /// fetched ahead by [`prefetch_footers`]; served to the footer parse,
        /// then dropped with the prefetch admission's permits for its bytes.
        footer_tail: Mutex<Option<(u64, Bytes, tokio::sync::OwnedSemaphorePermit)>>,
        /// A prefetched tail after its parse, kept (without permits) so the
        /// re-parse of a released footer (#815) needs no network: the encoded
        /// footer is ~1/5 of the decoded one. The re-parse drops it.
        parsed_tail: Mutex<Option<(u64, Bytes)>>,
    }

    impl SharedState {
        /// Clamp a readahead starting at `start` so it never crosses out of
        /// the column chunk containing `start` (a page-header read must not
        /// bleed into a neighboring — possibly bbox-pruned — row group).
        fn clamp_to_chunk(&self, start: u64, want_end: u64) -> u64 {
            let Some(chunks) = self.chunk_ranges.get() else {
                return want_end;
            };
            // Last chunk starting at or before `start`.
            let idx = chunks.partition_point(|r| r.start <= start);
            if idx == 0 {
                return want_end;
            }
            let chunk = &chunks[idx - 1];
            if start < chunk.end {
                want_end.min(chunk.end)
            } else {
                want_end
            }
        }
    }

    /// A remote parquet object: store handle, resolved location, object
    /// size, fetch counters, and (after the first open) the parsed footer.
    ///
    /// `Clone` shares the counters, caches, spill, and cached footer via the
    /// inner `Arc`s (a clone is a second handle to the same object).
    #[derive(Debug, Clone)]
    pub struct RemoteSource {
        url: String,
        store: Arc<dyn ObjectStore>,
        location: ObjectPath,
        pub(super) object_meta: tylertoo_io::RemoteObjectMeta,
        shared: Arc<SharedState>,
        /// The parsed footer, shared by every clone; [`Self::release_footer`]
        /// drops it for a part a run never reads (#815).
        metadata: Arc<Mutex<Option<ReaderMetadata>>>,
        cache: Arc<Mutex<ChunkCache>>,
        /// On-disk overflow for fetched column chunks (issue #219), shared by
        /// every reader clone across the pipeline's passes so a chunk fetched
        /// in one pass is drained from local disk in the next.
        spill: Arc<Mutex<DiskSpill>>,
        /// Floor for the chunk-cache eviction budget. [`Self::open_builder`]
        /// raises the live cap to the largest row group's working set but
        /// never below this. Production uses [`CHUNK_CACHE_MAX_BYTES`]; tests
        /// inject a tiny value to exercise the eviction path at small scale.
        cap_base: u64,
    }

    /// Resolve the object store + object path for `url_str`.
    ///
    /// Stores are cached per `scheme://authority` (except an http(s) URL with
    /// a query, see below), and rebuilt when the [`store_env`] that built
    /// them changes, so one convert resolves credentials ONCE per bucket: a
    /// prefix listing and its N per-part sources, or N `--files-from`
    /// manifest entries in the same bucket, all share one store instance
    /// (the AWS credential chain probe in [`build_s3`] is otherwise paid
    /// per part). Inputs that connect at once wait for the first one's store
    /// (#954); other origins are not held up.
    pub(crate) fn store_and_location(
        url_str: &str,
    ) -> Result<(Arc<dyn ObjectStore>, ObjectPath), InputError> {
        #[expect(
            clippy::disallowed_types,
            reason = "#779: runtime, client and per-input caches; never diagnostic suppression"
        )]
        static STORES: std::sync::OnceLock<Mutex<StoreCache>> = std::sync::OnceLock::new();

        let shown = redact_query(url_str);
        let url = Url::parse(url_str)
            .map_err(|e| InputError::RemoteConfig(format!("invalid URL {shown:?}: {e}")))?;
        if !url.username().is_empty() || url.password().is_some() {
            return Err(InputError::RemoteConfig(format!(
                "{shown} holds a user name or password, which tylertoo does not send: \
                 use a presigned URL, or remove them if the file is public"
            )));
        }
        let interpret_err = |e: &dyn std::fmt::Display| {
            InputError::RemoteConfig(format!("cannot interpret URL {shown:?}: {e}"))
        };
        // A signed query is the URL's own credential (a presigned S3/GCS or
        // Azure SAS URL), so it is read as the web URL it is, even on a cloud
        // host that `parse` would hand to a store signing with ambient
        // credentials. An unsigned query (`?x-id=GetObject`) keeps that store.
        let signed = url.scheme().starts_with("http") && url.query().is_some_and(query_is_signed);
        let (scheme, location) = if signed {
            let path = ObjectPath::from_url_path(url.path()).map_err(|e| interpret_err(&e))?;
            (ObjectStoreScheme::Http, path)
        } else {
            ObjectStoreScheme::parse(&url).map_err(|e| interpret_err(&e))?
        };
        // An http(s) query (a presigned/SAS signature) belongs to one object,
        // so its store is built for that URL alone and never cached: sharing
        // it would sign other objects' requests with it, and caching one per
        // URL would grow without bound in a long-lived Python process.
        let query = url
            .query()
            .filter(|_| matches!(scheme, ObjectStoreScheme::Http));
        let key = url[..url::Position::BeforePath].to_ascii_lowercase();
        let env = store_env();
        // Read before a slot is locked, because it logs: a logger (Python's)
        // could re-enter a conversion of the same origin.
        let overrides = effective_client_overrides();
        // One slot per origin, so a changed environment replaces its store
        // rather than growing the cache.
        let slot = match query {
            Some(_) => Arc::default(),
            None => Arc::clone(
                STORES
                    .get_or_init(Default::default)
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .entry(key.clone())
                    .or_default(),
            ),
        };
        let arrived = Instant::now();
        let mut slot = slot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some((_, store)) = slot.store.as_ref().filter(|(from, _)| *from == env) {
            return Ok((Arc::clone(store), location));
        }
        // Share a failure with the callers that waited through it: each would
        // sit out the same credential timeout in turn. Later ones try again.
        if let Some((_, _, message)) = slot
            .failure
            .as_ref()
            .filter(|(ended, from, _)| *ended >= arrived && *from == env)
        {
            return Err(InputError::RemoteConfig(message.clone()));
        }
        let mut warning = None;
        let store: Arc<dyn ObjectStore> = match scheme {
            ObjectStoreScheme::AmazonS3 => {
                build_s3(&url, &overrides, &mut warning).map_err(|message| {
                    slot.failure = Some((Instant::now(), env.clone(), message.clone()));
                    InputError::RemoteConfig(message)
                })?
            }
            ObjectStoreScheme::GoogleCloudStorage => Arc::new(
                overrides
                    .iter()
                    .fold(
                        GoogleCloudStorageBuilder::from_env().with_url(url_str),
                        |b, (k, v)| b.with_config(GoogleConfigKey::Client(*k), v),
                    )
                    .build()
                    .map_err(|e| store_error(url_str, e))?,
            ),
            ObjectStoreScheme::Http => {
                let origin = &url[..url::Position::BeforePath];
                let builder = HttpBuilder::new()
                    .with_url(origin)
                    .with_client_options(ClientOptions::new().with_allow_http(true));
                let builder = match query {
                    Some(q) => builder.with_http_connector(QueryConnector {
                        origin: key.clone(),
                        query: q.into(),
                    }),
                    None => builder,
                };
                Arc::new(
                    overrides
                        .iter()
                        .fold(builder, |b, (k, v)| b.with_config(*k, v))
                        .build()
                        .map_err(|e| store_error(url_str, e))?,
                )
            }
            _ => {
                return Err(InputError::UnsupportedScheme {
                    scheme: url.scheme().to_string(),
                    url: shown.into_owned(),
                })
            }
        };
        slot.store = Some((env, Arc::clone(&store)));
        drop(slot);
        if let Some(warning) = warning {
            log::warn!("{warning}");
        }
        Ok((store, location))
    }

    /// One [`StoreSlot`] per origin, locked while its store is built.
    type StoreCache = std::collections::HashMap<String, Arc<Mutex<StoreSlot>>>;

    /// An origin's store and its last failed build, each with the
    /// [`store_env`] it was built from.
    #[derive(Default)]
    struct StoreSlot {
        store: Option<(StoreEnv, Arc<dyn ObjectStore>)>,
        /// When it ended, and why.
        failure: Option<(Instant, StoreEnv, String)>,
    }

    /// The variables a store or client was built from: see [`store_env`].
    type StoreEnv = Vec<(std::ffi::OsString, std::ffi::OsString)>;

    /// Whether a query carries a presigned S3/GCS or Azure SAS signature.
    fn query_is_signed(query: &str) -> bool {
        query.split('&').any(|p| {
            matches!(
                param_name(p).as_str(),
                "x-amz-signature" | "x-goog-signature" | "sig"
            )
        })
    }

    /// Sends an http(s) input's query string (a presigned S3 or Azure SAS
    /// signature, #820) on every request its store makes.
    ///
    /// `object_store`'s `HttpStore` addresses objects by path alone, so the
    /// query is added below it, at the transport: `object_store` never holds
    /// the query, so none of its error messages (which quote the request URI)
    /// can leak it.
    ///
    /// The store is per URL, but the connection pool below it is per origin,
    /// as for an unsigned URL's cached store: a client per URL held a socket
    /// per input, and 1,500 signed URLs ran out of file descriptors.
    #[derive(Debug)]
    struct QueryConnector {
        origin: String,
        query: String,
    }

    /// Warn, once per key, that a `TYLERTOO_HTTP_*` override does not reach the
    /// signed client; returns whether this call warned.
    pub(super) fn warn_unsupported_once(key: ClientConfigKey) -> bool {
        static WARNED: Mutex<Vec<ClientConfigKey>> = Mutex::new(Vec::new());
        let mut warned = WARNED
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if warned.contains(&key) {
            return false;
        }
        warned.push(key);
        drop(warned);
        log::warn!(
            "[remote] TYLERTOO_HTTP_{} is unsupported for signed HTTP inputs; ignoring it",
            key.as_ref().to_ascii_uppercase()
        );
        true
    }

    /// Whether a valid `object_store` boolean option is on, in its syntax.
    fn config_flag(value: &str) -> bool {
        matches!(
            value.to_ascii_lowercase().as_str(),
            "1" | "true" | "on" | "yes" | "y"
        )
    }

    /// Mirror the reachable `ClientOptions` settings: `object_store`'s client
    /// builder is private and its redirect policy leaks signed queries (#843).
    fn signed_client(options: &ClientOptions) -> object_store::Result<HttpClient> {
        use ClientConfigKey::*;

        let build = || -> Result<reqwest::Client, Box<dyn std::error::Error + Send + Sync>> {
            let mut builder = reqwest::Client::builder()
                .referer(false)
                // Content-Length must describe the bytes we actually read.
                .no_gzip()
                .no_brotli()
                .no_zstd()
                .no_deflate()
                .user_agent(concat!(
                    env!("CARGO_PKG_NAME"),
                    "/",
                    env!("CARGO_PKG_VERSION")
                ));
            if let Some(headers) = options.get_default_headers() {
                builder = builder.default_headers(headers.clone());
            }
            let value = |key| options.get_config_value(&key);
            if let Some(url) = value(ProxyUrl) {
                let mut proxy = reqwest::Proxy::all(url)?;
                if let Some(pem) = value(ProxyCaCertificate) {
                    builder = builder.tls_certs_merge(std::iter::once(
                        reqwest::tls::Certificate::from_pem(pem.as_bytes())?,
                    ));
                }
                if let Some(excludes) = value(ProxyExcludes) {
                    proxy = proxy.no_proxy(reqwest::NoProxy::from_string(&excludes));
                }
                builder = builder.proxy(proxy);
            }
            // Defaults with transport effects, plus every user override. No
            // custom root certificates are set by this path, and object_store's default
            // DNS address shuffling is not reproduced (#843 review: low value here).
            let mut keys = vec![
                AllowHttp,
                NoSystemCertificates,
                Timeout,
                ConnectTimeout,
                Http1Only,
                Http2Only,
                UserAgent,
            ];
            keys.extend(effective_client_overrides().iter().map(|(key, _)| *key));
            keys.sort_by(|a, b| a.as_ref().cmp(b.as_ref()));
            keys.dedup();
            for key in keys {
                let Some(value) = value(key) else { continue };
                // Values have already been validated by client_overrides.
                let enabled = config_flag(&value);
                builder = match key {
                    AllowHttp => builder.https_only(!enabled),
                    NoSystemCertificates if enabled => builder.tls_certs_only(std::iter::empty()),
                    NoSystemCertificates => builder,
                    UserAgent => builder.user_agent(value),
                    Timeout => builder.timeout(humantime::parse_duration(&value)?),
                    ConnectTimeout => builder.connect_timeout(humantime::parse_duration(&value)?),
                    ReadTimeout => builder.read_timeout(humantime::parse_duration(&value)?),
                    PoolIdleTimeout => {
                        builder.pool_idle_timeout(humantime::parse_duration(&value)?)
                    }
                    PoolMaxIdlePerHost => builder.pool_max_idle_per_host(value.parse()?),
                    Http2KeepAliveInterval => {
                        builder.http2_keep_alive_interval(humantime::parse_duration(&value)?)
                    }
                    Http2KeepAliveTimeout => {
                        builder.http2_keep_alive_timeout(humantime::parse_duration(&value)?)
                    }
                    Http2KeepAliveWhileIdle => builder.http2_keep_alive_while_idle(enabled),
                    Http2MaxFrameSize => builder.http2_max_frame_size(Some(value.parse()?)),
                    Http1Only if enabled => builder.http1_only(),
                    Http2Only if enabled => builder.http2_prior_knowledge(),
                    Http1Only | Http2Only => builder,
                    // Applied together above, as in ClientOptions::client.
                    ProxyUrl | ProxyCaCertificate | ProxyExcludes => builder,
                    // Signed inputs always verify certificates, so
                    // AllowInvalidCertificates is ignored like any other unmapped key.
                    _ => {
                        warn_unsupported_once(key);
                        builder
                    }
                };
            }
            Ok(builder.build()?)
        };
        let client = build().map_err(|source| object_store::Error::Generic {
            store: "HTTP",
            source,
        })?;
        Ok(HttpClient::new(client))
    }

    #[expect(
        clippy::disallowed_types,
        reason = "#779: runtime, client and per-input caches; never diagnostic suppression"
    )]
    static HTTP_CLIENTS: std::sync::OnceLock<
        Mutex<std::collections::HashMap<String, (StoreEnv, HttpClient)>>,
    > = std::sync::OnceLock::new();

    impl HttpConnector for QueryConnector {
        fn connect(&self, options: &ClientOptions) -> object_store::Result<HttpClient> {
            let mut clients = HTTP_CLIENTS
                .get_or_init(Default::default)
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            // Like a cached store, a pool is reused only while the client
            // options that built it are unchanged (#804).
            let env = store_env();
            let inner = match clients
                .get(&self.origin)
                .filter(|(built_from, _)| *built_from == env)
            {
                Some((_, client)) => client.clone(),
                None => {
                    let client = signed_client(options)?;
                    #[cfg(test)]
                    CLIENTS_BUILT
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .push(self.origin.clone());
                    clients.insert(self.origin.clone(), (env, client.clone()));
                    client
                }
            };
            Ok(HttpClient::new(QueryService {
                inner,
                query: self.query.clone(),
            }))
        }
    }

    #[cfg(test)]
    static CLIENTS_BUILT: Mutex<Vec<String>> = Mutex::new(Vec::new());

    /// How many connection pools signed URLs on `origin` have built.
    #[cfg(test)]
    pub(super) fn shared_http_clients_for(origin: &str) -> usize {
        let built = CLIENTS_BUILT
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        built.iter().filter(|o| *o == origin).count()
    }

    #[derive(Debug)]
    struct QueryService {
        inner: HttpClient,
        query: String,
    }

    #[async_trait::async_trait]
    impl HttpService for QueryService {
        async fn call(&self, mut req: HttpRequest) -> Result<HttpResponse, HttpError> {
            let uri = req.uri();
            let sep = if uri.query().is_some() { '&' } else { '?' };
            *req.uri_mut() = format!("{uri}{sep}{}", self.query)
                .parse()
                .map_err(|e| HttpError::new(HttpErrorKind::Request, e))?;
            let res = self.inner.execute(req).await?;
            if res.status().is_success() {
                return Ok(res);
            }
            // object_store prints an error response's body, and a refusal can
            // quote the request: S3's SignatureDoesNotMatch echoes its
            // canonical query, security token included. Keep only the code.
            let (mut parts, body) = res.into_parts();
            let text = body.bytes().await.unwrap_or_default();
            parts.headers.remove("content-length");
            Ok(HttpResponse::from_parts(parts, error_code(&text).into()))
        }
    }

    /// The `<Code>` of an S3/GCS/Azure XML error body (`AccessDenied`,
    /// `SignatureDoesNotMatch`, ...), or empty: nothing else of it is kept.
    fn error_code(body: &[u8]) -> String {
        let text = String::from_utf8_lossy(body);
        text.split_once("<Code>")
            .and_then(|(_, rest)| rest.split_once("</Code>"))
            .map(|(code, _)| code)
            .filter(|c| c.len() <= 64 && c.chars().all(|ch| ch.is_ascii_alphanumeric()))
            .unwrap_or_default()
            .to_string()
    }

    /// List the `.parquet` objects under remote prefix `prefix`, applying
    /// the same hygiene as the local directory walk
    /// ([`crate::input_set::list_parquet_files`]): keys must end
    /// `.parquet`; zero-byte objects and any path component below the
    /// prefix starting with `.` or `_` (`_SUCCESS`, `_delta_log/…`,
    /// `.crc`) are skipped; results are sorted by key — the ordering the
    /// converter's row-order invariant keys on.
    pub(crate) fn list_parquet_under_prefix(
        store: &Arc<dyn ObjectStore>,
        prefix: &ObjectPath,
        url_str: &str,
    ) -> Result<Vec<object_store::ObjectMeta>, InputError> {
        use futures_util::TryStreamExt;
        let metas: Vec<object_store::ObjectMeta> = runtime()
            .block_on(store.list(Some(prefix)).try_collect())
            .map_err(|e| store_error(url_str, e))?;
        let prefix_depth = prefix.parts().count();
        let mut parts: Vec<object_store::ObjectMeta> = metas
            .into_iter()
            .filter(|m| {
                m.size > 0
                    && m.location.as_ref().ends_with(".parquet")
                    && m.location
                        .parts()
                        .skip(prefix_depth)
                        .all(|c| !c.as_ref().starts_with(['.', '_']))
            })
            .collect();
        parts.sort_by(|a, b| a.location.as_ref().cmp(b.location.as_ref()));
        Ok(parts)
    }

    /// Connect every listed `.parquet` object under remote prefix
    /// `url_str`, in key order. ONE store instance serves the listing and
    /// all returned sources (one credential resolution), and the object
    /// sizes come from the listing itself — no per-part HEAD requests.
    pub(crate) fn sources_under_prefix(url_str: &str) -> Result<Vec<RemoteSource>, InputError> {
        let (store, prefix) = store_and_location(url_str)?;
        let parts = list_parquet_under_prefix(&store, &prefix, url_str)?;
        Ok(parts
            .into_iter()
            .map(|p| {
                let url = part_url(url_str, &p.location);
                RemoteSource::from_store_meta(Arc::clone(&store), url, p)
            })
            .collect())
    }

    /// URL of one listed object: the prefix URL's `scheme://authority`
    /// plus the object's full key.
    fn part_url(prefix_url: &str, location: &ObjectPath) -> String {
        match Url::parse(prefix_url) {
            Ok(u) => format!("{}/{}", &u[..url::Position::BeforePath], location),
            Err(_) => format!("{prefix_url}{location}"),
        }
    }

    /// One counted range GET (see `RemoteReader::fetch`).
    async fn counted_get(
        store: &dyn ObjectStore,
        location: &ObjectPath,
        object_meta: &tylertoo_io::RemoteObjectMeta,
        shared: &SharedState,
        range: Range<u64>,
    ) -> Result<Bytes, ParquetError> {
        let bytes = object_meta
            .get_range(store, location, range.clone())
            .await
            .map_err(|e| ParquetError::External(Box::new(e)))?;
        shared.requests.fetch_add(1, Ordering::Relaxed);
        shared
            .bytes
            .fetch_add(bytes.len() as u64, Ordering::Relaxed);
        shared
            .ranges
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(range);
        Ok(bytes)
    }

    /// See [`super::prefetch_footers`].
    pub(crate) fn prefetch_footers(
        sources: &[(usize, &RemoteSource)],
        in_flight: usize,
        retain_bytes: u64,
        mut landed: impl FnMut(usize),
    ) {
        use futures_util::stream::{self, StreamExt};
        // Each fetched footer holds permits for its bytes until its parse
        // takes it (`load_footer`), so fetches wait while parses fall behind.
        let cap = u32::try_from(retain_bytes).unwrap_or(u32::MAX).max(1);
        let retain = Arc::new(tokio::sync::Semaphore::new(cap as usize));
        let retain = &retain;
        runtime().block_on(
            stream::iter(sources)
                .map(|&(i, source)| async move {
                    source.prefetch_footer(retain, cap).await;
                    i
                })
                .buffer_unordered(in_flight.max(1))
                .for_each(|i| {
                    landed(i);
                    async {}
                }),
        );
    }

    impl RemoteSource {
        /// Test-only: bytes of the prefetched footer tail still waiting for
        /// its parse.
        #[cfg(test)]
        pub(crate) fn footer_tail_len(&self) -> usize {
            self.shared
                .footer_tail
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .as_ref()
                .map_or(0, |t| t.1.len())
        }

        /// Connect to `url`, resolving the backing store from the scheme
        /// (cached per bucket, see [`store_and_location`]) and HEAD-ing the
        /// object for its size (a one-byte GET for a URL with a query).
        pub(crate) fn connect(url_str: &str) -> Result<Self, InputError> {
            let (store, location) = store_and_location(url_str)?;
            let url = redact_query(url_str).into_owned();
            if url == url_str {
                return Self::from_store(store, location, url);
            }
            // A presigned URL signs one method, GET (#820): S3 and GCS refuse
            // a HEAD on it, so its size and ETag come from a one-byte GET.
            let opts = GetOptions::default().with_range(Some(0..1));
            let meta = runtime()
                .block_on(store.get_opts(&location, opts))
                .map_err(|e| store_error(&url, e))?
                .meta;
            Ok(Self::from_store_meta(store, url, meta))
        }

        /// Build a source over an explicit store + location (also the test
        /// seam: unit tests inject [`object_store::memory::InMemory`]).
        pub fn from_store(
            store: Arc<dyn ObjectStore>,
            location: ObjectPath,
            url: String,
        ) -> Result<Self, InputError> {
            Self::from_store_with_cap_base(store, location, url, CHUNK_CACHE_MAX_BYTES)
        }

        /// [`Self::from_store`] with an explicit chunk-cache floor. Tests pass
        /// a tiny `cap_base` so a small fixture's row group exceeds it, which
        /// exercises the eviction path (and the #261 refetch pathology) at
        /// unit-test scale instead of needing a >256 MiB object.
        pub(crate) fn from_store_with_cap_base(
            store: Arc<dyn ObjectStore>,
            location: ObjectPath,
            url: String,
            cap_base: u64,
        ) -> Result<Self, InputError> {
            let head = runtime()
                .block_on(store.head(&location))
                .map_err(|e| store_error(&url, e))?;
            Ok(Self::from_store_meta_with_cap_base(
                store, url, head, cap_base,
            ))
        }

        /// [`Self::from_store`] with object metadata already known (from a
        /// prefix listing) — skips the HEAD request, so connecting N listed
        /// parts costs no network round-trips at all.
        pub(crate) fn from_store_meta(
            store: Arc<dyn ObjectStore>,
            url: String,
            meta: object_store::ObjectMeta,
        ) -> Self {
            Self::from_store_meta_with_cap_base(store, url, meta, CHUNK_CACHE_MAX_BYTES)
        }

        fn from_store_meta_with_cap_base(
            store: Arc<dyn ObjectStore>,
            url: String,
            meta: object_store::ObjectMeta,
            cap_base: u64,
        ) -> Self {
            Self {
                url,
                store,
                location: meta.location.clone(),
                object_meta: meta.into(),
                shared: Arc::new(SharedState::default()),
                metadata: Arc::default(),
                cache: Arc::new(Mutex::new(ChunkCache::new(cap_base))),
                spill: Arc::new(Mutex::new(DiskSpill::default())),
                cap_base,
            }
        }

        /// The input URL.
        pub fn url(&self) -> &str {
            &self.url
        }

        /// Open a parquet reader builder; the parsed footer is cached across
        /// opens so multi-pass pipelines fetch it once.
        pub(crate) fn open_builder(
            &self,
        ) -> Result<tylertoo_io::ParquetSource<InputReader>, InputError> {
            let reader = InputReader::Remote(self.reader());
            let metadata = self.load_footer()?;
            // Column-chunk byte ranges (sorted) for readahead clamping.
            // `load_footer` has already rejected any chunk whose range
            // overflows or runs past the object (#430), so the add cannot
            // wrap; saturate anyway rather than trust a cached footer.
            self.shared.chunk_ranges.get_or_init(|| {
                let mut ranges: Vec<Range<u64>> = metadata
                    .metadata()
                    .row_groups()
                    .iter()
                    .flat_map(|rg| {
                        rg.columns().iter().map(|col| {
                            let (start, len) = col.byte_range();
                            start..start.saturating_add(len)
                        })
                    })
                    .collect();
                ranges.sort_by_key(|r| r.start);
                ranges
            });
            // Size the chunk-cache eviction budget to the largest row group's working
            // set (#261). The arrow reader interleaves a row group's projected column
            // chunks across batches, so if their combined size exceeds the cache, a
            // chunk is evicted and re-fetched on the next batch. Memory stays O(largest
            // row group), which the whole-chunk fetch already materializes to serve a
            // range.
            let max_row_group: u64 = metadata
                .metadata()
                .row_groups()
                .iter()
                .map(crate::input::row_group_compressed_bytes)
                .max()
                .unwrap_or(0);
            {
                let mut cache = self
                    .cache
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                cache.cap = self.cap_base.max(max_row_group);
            }
            Ok(tylertoo_io::open_parquet_with_metadata(reader, metadata))
        }

        /// A cheap handle for issuing counted range requests.
        pub(crate) fn reader(&self) -> RemoteReader {
            RemoteReader {
                store: Arc::clone(&self.store),
                location: self.location.clone(),
                object_meta: self.object_meta.clone(),
                shared: Arc::clone(&self.shared),
                cache: Arc::clone(&self.cache),
                spill: Arc::clone(&self.spill),
            }
        }

        /// Place the disk spill's (anonymous) file in `dir` — issue #272,
        /// see [`InputSource::set_spill_dir`]. Shared by every reader clone.
        ///
        /// [`InputSource::set_spill_dir`]: super::InputSource::set_spill_dir
        pub(crate) fn set_spill_dir(&self, dir: Option<&Path>) {
            self.spill
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .dir = dir.map(Path::to_path_buf);
        }

        /// See [`super::InputSource::set_rolling_stage_window`].
        #[cfg_attr(not(feature = "remote"), allow(clippy::unused_self))]
        pub(crate) fn set_rolling_stage_window(&self, window: Option<u64>) {
            self.spill
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .rolling_window = window;
        }

        /// See [`super::InputSource::rolling_stage_window`].
        pub(crate) fn rolling_stage_window(&self) -> Option<u64> {
            self.spill
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .rolling_window
        }

        /// See [`super::InputSource::spill_bytes`].
        #[cfg(test)]
        pub(crate) fn spill_bytes(&self) -> u64 {
            self.spill
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .write_offset
        }

        /// See [`super::InputSource::release_spill`]. Keeps the spill's
        /// directory, window and disabled state; drops the file (freeing its
        /// space) and every chunk it indexed, staged or still landing.
        pub(crate) fn release_spill(&self) {
            let mut spill = self
                .spill
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            spill.file = None;
            spill.index.clear();
            spill.pending.clear();
            spill.write_offset = 0;
        }

        /// Parse (and cache) the footer, returning the shared metadata.
        /// Mirrors the load in [`Self::open_builder`] so staging (pass 0) does
        /// not depend on a builder open; the header phase has usually loaded
        /// it already, in which case this is a cheap clone with no fetch.
        fn load_footer(&self) -> Result<ReaderMetadata, InputError> {
            if let Some(md) = self.cached_footer() {
                // A tail prefetched while another open loaded the footer.
                self.shared
                    .footer_tail
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .take();
                return Ok(md);
            }
            let reader = InputReader::Remote(self.reader());
            // The owner (#779) runs the footer pre-check, the #430 chunk-range
            // check against the object size and the guarded schema decode,
            // exactly as it does for a local file.
            let md = tylertoo_io::load_reader_metadata(&reader);
            // The prefetched tail (#817 R1) has served its parse: its permits
            // go back. Its bytes stay for one re-parse (#815), unless this was
            // that re-parse.
            let fresh = self
                .shared
                .footer_tail
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take()
                .map(|(at, tail, _permits)| (at, tail));
            {
                let mut kept = self
                    .shared
                    .parsed_tail
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                *kept = if kept.is_some() { None } else { fresh };
            }
            let md = md.map_err(|error| InputError::Footer {
                input: self.url.clone(),
                error,
            })?;
            // A concurrent open may have won the race; either copy is
            // equivalent.
            Ok(self
                .metadata
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .get_or_insert(md)
                .clone())
        }

        fn cached_footer(&self) -> Option<ReaderMetadata> {
            self.metadata
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone()
        }

        /// [`Self::release_footer`] and the kept encoded tail (#815).
        pub(crate) fn forget_footer(&self) {
            self.release_footer();
            self.shared
                .parsed_tail
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take();
        }

        /// Drop the cached footer; the next open parses it again (#815).
        pub(crate) fn release_footer(&self) {
            self.metadata
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take();
        }

        /// Fetch the trailer, then the footer, exactly as the parse would
        /// (the same two counted requests), into `footer_tail`. Any failure
        /// or an encrypted or implausible trailer leaves the parse to fetch it.
        /// The footer is fetched once `retain` grants its bytes (at most
        /// `cap`, all of them, so an oversized footer still runs alone); the
        /// permits stay with the tail until the parse drops it.
        async fn prefetch_footer(&self, retain: &Arc<tokio::sync::Semaphore>, cap: u32) {
            const TRAILER: u64 = 8;
            let kept = self
                .shared
                .parsed_tail
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_some();
            if kept || self.cached_footer().is_some() {
                return;
            }
            let get = |range| {
                counted_get(
                    self.store.as_ref(),
                    &self.location,
                    &self.object_meta,
                    &self.shared,
                    range,
                )
            };
            let size = self.object_meta.size;
            let Some(trailer_at) = size.checked_sub(TRAILER) else {
                return;
            };
            let Ok(trailer) = get(trailer_at..size).await else {
                return;
            };
            // `<u32 LE footer length>PAR1`; an encrypted footer ends `PARE`.
            let (Ok(len), true) = (
                <[u8; 4]>::try_from(&trailer[..trailer.len().min(4)]),
                trailer.ends_with(b"PAR1") && trailer.len() as u64 == TRAILER,
            ) else {
                return;
            };
            let len = u32::from_le_bytes(len);
            let Some(footer_at) = trailer_at.checked_sub(u64::from(len)) else {
                return;
            };
            let want = len.saturating_add(8).min(cap);
            let Ok(permit) = Arc::clone(retain).acquire_many_owned(want).await else {
                return;
            };
            let Ok(footer) = get(footer_at..trailer_at).await else {
                return;
            };
            let mut both = Vec::with_capacity(footer.len() + trailer.len());
            both.extend_from_slice(&footer);
            both.extend_from_slice(&trailer);
            *self
                .shared
                .footer_tail
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) =
                Some((footer_at, Bytes::from(both), permit));
        }

        /// Pass 0 (#286/#287): stage the selected row groups to the disk spill
        /// up front, several range requests in flight at once, so both later
        /// passes read entirely from local disk. Every column, no projection:
        /// the [`super::InputSource::stage_row_groups`] entry point.
        ///
        /// A row group's column chunks form a contiguous byte span, so each
        /// row group is fetched as a single large GET and sliced back into the
        /// per-column-chunk spill entries the reader's L2 path already serves
        /// from ([`RemoteReader::chunk_data`]). This removes the two
        /// latency-bound patterns the demo hit: the per-column-chunk, per-pass
        /// serial re-fetch (#287, reader kept ~1 request in flight), and in
        /// particular pass 2's cold re-fetch of the property columns that pass
        /// 1's geometry+ranking projection skipped (#286, ~10 small serial
        /// range requests per row group).
        ///
        /// `selected` (`None` = every row group) is the SAME per-part bbox
        /// row-group selection the passes read, so pruned row groups are still
        /// never touched and total network traffic stays ≈1× the object
        /// (#219); no speculative over-fetch. Each span counts as one request
        /// so callers observe the coalesced pattern. Best-effort by
        /// construction: a chunk that fails to spill (spill disabled / out of
        /// space, #272) simply falls back to the reader's network path on
        /// first touch, so a spill write is never fatal — only an actual fetch
        /// error, which the passes would hit anyway, is surfaced.
        #[cfg(test)]
        fn stage_row_groups_with(
            &self,
            selected: Option<&[usize]>,
            tunables: &staging_tunables::StagingTunables,
        ) -> Result<(), InputError> {
            let plan = self.plan_staging_with(selected, None, tunables)?;
            self.stage_plan_with(&plan, tunables)
        }

        /// This part's staging requests (#788): see
        /// [`super::InputSource::plan_staging`].
        pub(crate) fn plan_staging(
            &self,
            selected: Option<&[usize]>,
            roots: Option<&[usize]>,
        ) -> Result<PartPlan, InputError> {
            self.plan_staging_with(selected, roots, &staging_tunables::effective())
        }

        /// [`Self::plan_staging`] with explicit tunables (the test seam).
        ///
        /// Each selected row group contributes one span per run of kept
        /// chunks: a chunk of an excluded column (outside `roots`) ends the
        /// run and, like a pruned row group, blocks every merge across it.
        /// A chunk already in the spill (an earlier staging, or a lazy read)
        /// is not fetched again and blocks merges too. The coalescing window
        /// then merges neighbouring spans whose gap holds no blocked byte, so
        /// with a window `c` of one row group joins `a` of the next while an
        /// excluded `b` between them is never fetched.
        fn plan_staging_with(
            &self,
            selected: Option<&[usize]>,
            roots: Option<&[usize]>,
            tunables: &staging_tunables::StagingTunables,
        ) -> Result<PartPlan, InputError> {
            let metadata = self.load_footer()?;
            let md = metadata.metadata();
            let mask = roots.map(|r| {
                tylertoo_io::ProjectionMask::roots(
                    md.file_metadata().schema_descr(),
                    r.iter().copied(),
                )
            });
            let row_groups = md.row_groups();
            let mut is_selected = vec![selected.is_none(); row_groups.len()];
            for &i in selected.unwrap_or_default() {
                if let Some(s) = is_selected.get_mut(i) {
                    *s = true;
                }
            }
            let spill = self
                .spill
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let cap = STAGE_MAX_REQUEST_BYTES.min(tunables.mem_budget);
            let mut units: Vec<StagedSpan> = Vec::new();
            let mut blocked: Vec<Range<u64>> = Vec::new();
            let mut bytes_to_stage = 0u64;
            for (rg, &keep) in row_groups.iter().zip(&is_selected) {
                // (start, end, len, kept) per chunk, in file order.
                let mut chunks = Vec::with_capacity(rg.columns().len());
                for (leaf, col) in rg.columns().iter().enumerate() {
                    let (s, len) = col.byte_range();
                    // Checked (#430): `load_footer` validated these for every
                    // row group, pruned or not, but a wrapped span here would
                    // fetch the wrong bytes.
                    let (end, len) = s
                        .checked_add(len)
                        .filter(|e| *e <= self.object_meta.size)
                        .zip(usize::try_from(len).ok())
                        .ok_or_else(|| {
                            ParquetError::EOF(format!(
                                "column chunk range {s}..{} beyond object size {} for {}",
                                s as u128 + len as u128,
                                self.object_meta.size,
                                self.location
                            ))
                        })?;
                    let kept = mask.as_ref().is_none_or(|m| m.leaf_included(leaf));
                    chunks.push((s, end, len, kept));
                }
                chunks.sort_by_key(|c| c.0);
                if !keep {
                    if let (Some(first), Some(end)) =
                        (chunks.first(), chunks.iter().map(|c| c.1).max())
                    {
                        blocked.push(first.0..end);
                    }
                    continue;
                }
                let mut run: Vec<Piece> = Vec::new();
                for (start, end, len, kept) in chunks {
                    if end <= start {
                        continue;
                    }
                    if kept {
                        bytes_to_stage = bytes_to_stage.saturating_add(len as u64);
                    }
                    if !kept || spill.holds(start) {
                        blocked.push(start..end);
                        if !run.is_empty() {
                            units.extend(split_unit(
                                StagedSpan::unit(std::mem::take(&mut run)),
                                cap,
                            ));
                        }
                        continue;
                    }
                    run.push(Piece::whole(start, len));
                }
                if !run.is_empty() {
                    units.extend(split_unit(StagedSpan::unit(run), cap));
                }
            }
            drop(spill);
            Ok(PartPlan {
                requests: coalesce_spans(units, &blocked, tunables.coalesce_window),
                bytes_to_stage,
            })
        }

        /// Fetch `plan`'s requests into the spill (pass 0): a one-part
        /// [`stage_parts`].
        #[cfg(test)]
        fn stage_plan_with(
            &self,
            plan: &PartPlan,
            tunables: &staging_tunables::StagingTunables,
        ) -> Result<(), InputError> {
            stage_parts_with(&[(self, plan)], tunables).map(|_| ())
        }

        /// Record one landed request: the fetch counters (it counts as one
        /// request, so callers observe the coalesced pattern) and its pieces,
        /// written into their spill slots. [`stage_parts`] lands only a
        /// response of the requested length; the slice bounds are checked
        /// anyway, so a bad one leaves the chunk to the reader's network path
        /// instead of panicking.
        fn land(&self, request: &StagedSpan, bytes: &Bytes) {
            self.shared.requests.fetch_add(1, Ordering::Relaxed);
            self.shared
                .bytes
                .fetch_add(bytes.len() as u64, Ordering::Relaxed);
            self.shared
                .ranges
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(request.span.clone());
            let base = request.span.start;
            let mut spill = self
                .spill
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            for piece in &request.chunks {
                // Checked (#430): a wrapped `off + len` would pass the
                // bound and panic inside `slice`.
                let slice = piece
                    .start()
                    .checked_sub(base)
                    .and_then(|off| usize::try_from(off).ok())
                    .and_then(|off| off.checked_add(piece.len).map(|end| off..end))
                    .filter(|r| r.end <= bytes.len());
                if let Some(r) = slice {
                    spill.put_piece(*piece, &bytes[r]);
                }
            }
        }

        /// Snapshot of the fetch counters.
        pub fn fetch_stats(&self) -> FetchStats {
            FetchStats {
                requests: self.shared.requests.load(Ordering::Relaxed),
                bytes_fetched: self.shared.bytes.load(Ordering::Relaxed),
                object_size: self.object_meta.size,
            }
        }

        /// The byte ranges fetched so far, in request order.
        pub fn fetched_ranges(&self) -> Vec<Range<u64>> {
            self.shared
                .ranges
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone()
        }

        /// Drop the in-memory (L1) chunk cache. The disk spill (L2) and the
        /// cached footer are KEPT: a later pass re-reads spilled chunks from
        /// local disk, never the network. Multi-partition streams call this
        /// on part transitions so resident memory stays O(one part's row
        /// group) instead of O(parts × cap) (v0.7 multi-partition input).
        pub fn release_read_cache(&self) {
            let mut cache = self
                .cache
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            cache.entries.clear();
            cache.order.clear();
            cache.total = 0;
        }
    }

    /// Map an object-store error, attaching the input URL.
    fn store_error(url: &str, source: object_store::Error) -> InputError {
        store_error_with_hint(url, source, custom_endpoint_configured())
    }

    /// Whether a custom (non-AWS) S3 endpoint is configured via the env
    /// vars `AmazonS3Builder::from_env` honors.
    fn custom_endpoint_configured() -> bool {
        std::env::var_os("AWS_ENDPOINT_URL").is_some() || std::env::var_os("AWS_ENDPOINT").is_some()
    }

    /// Whether `text` (an object-store error rendering) looks like an S3
    /// signature/authorization failure — the shape an anonymous
    /// S3-compatible endpoint produces when ambient AWS credentials sign
    /// requests it cannot verify.
    fn looks_like_signature_error(text: &str) -> bool {
        const MARKERS: [&str; 5] = [
            "403",
            "forbidden",
            "invalidaccesskeyid",
            "signaturedoesnotmatch",
            "accessdenied",
        ];
        let lower = text.to_ascii_lowercase();
        MARKERS.iter().any(|m| lower.contains(m))
    }

    /// [`store_error`] with the endpoint check injected (test seam). With a
    /// custom endpoint configured, a signature/authorization-style failure
    /// appends the `AWS_SKIP_SIGNATURE=true` hint — string-level, in the
    /// Display path only (the error types are unchanged): resolved AWS
    /// credentials are signed into every request, and an anonymous
    /// S3-compatible endpoint rejects them with exactly this error shape.
    fn store_error_with_hint(
        url: &str,
        source: object_store::Error,
        custom_endpoint: bool,
    ) -> InputError {
        let url = redact_query(url);
        if custom_endpoint {
            let text = source.to_string();
            if looks_like_signature_error(&text) {
                return InputError::RemoteConfig(format!(
                    "remote input error for {url}: {text} — if this S3-compatible \
                     endpoint serves anonymous (unsigned) requests, retry with \
                     AWS_SKIP_SIGNATURE=true"
                ));
            }
        }
        InputError::Remote {
            url: url.into_owned(),
            source,
        }
    }

    /// Build an S3 store for `url` with the standard AWS credential chain
    /// (env, shared config/credentials incl. `AWS_PROFILE`, SSO, IMDS —
    /// what DuckDB's `credential_chain` provider and gpio users expect).
    /// If the chain has nothing configured the store falls back to unsigned
    /// requests, so public buckets work anonymously; `AWS_SKIP_SIGNATURE=true`
    /// asks for that without consulting the chain.
    /// The caller logs `warning`, once the store's slot is unlocked. An error
    /// is a message naming the bucket, since every input there shares it.
    fn build_s3(
        url: &Url,
        overrides: &[(ClientConfigKey, String)],
        warning: &mut Option<String>,
    ) -> Result<Arc<dyn ObjectStore>, String> {
        use aws_credential_types::provider::ProvideCredentials;

        let bucket = &url[..url::Position::BeforePath];
        // `from_env` honors explicit AWS_* env overrides (region, endpoint,
        // static keys); `with_url` extracts the bucket (and, for
        // virtual-hosted https URLs, the region embedded in the host).
        let mut builder = AmazonS3Builder::from_env().with_url(url.to_string());

        let sdk_config =
            runtime().block_on(aws_config::defaults(aws_config::BehaviorVersion::latest()).load());

        // Region: explicit env (AWS_REGION / AWS_DEFAULT_REGION) wins, then
        // the profile/IMDS-resolved region from the SDK chain.
        let env_region = std::env::var("AWS_REGION")
            .or_else(|_| std::env::var("AWS_DEFAULT_REGION"))
            .ok();
        let Some(region) = s3_region(
            env_region,
            sdk_config.region().map(AsRef::as_ref),
            custom_endpoint_configured(),
        ) else {
            return Err(format!(
                "no AWS region configured for {bucket}: set AWS_REGION (e.g. \
                 AWS_REGION=us-east-2) or add a region to your AWS profile"
            ));
        };
        builder = builder.with_region(region);

        // Credentials: load once here and refresh from there (SSO/STS
        // credentials expire). Only a chain with nothing configured goes
        // unsigned, for public buckets: any other failure is the user's to
        // see, not to be turned into S3's "access denied" (#954).
        let skip_signature = builder
            .get_config_value(&AmazonS3ConfigKey::SkipSignature)
            .is_some_and(|v| config_flag(&v));
        let provider = sdk_config
            .credentials_provider()
            .filter(|_| !skip_signature);
        builder = match provider.map(|p| (runtime().block_on(p.provide_credentials()), p)) {
            Some((Ok(first), provider)) => {
                builder.with_credentials(Arc::new(CachedCredentials::new(provider, &first)))
            }
            Some((Err(e), _)) if !not_configured(&e) => {
                return Err(format!(
                    "cannot load AWS credentials for {bucket}: {}. If the bucket is \
                     public, set AWS_SKIP_SIGNATURE=true to read it without \
                     credentials",
                    error_chain(&e)
                ));
            }
            Some((Err(e), _)) => {
                *warning = Some(format!(
                    "no AWS credentials resolved ({}); \
                     falling back to unsigned (anonymous) S3 requests",
                    error_chain(&e)
                ));
                builder.with_skip_signature(true)
            }
            None => builder.with_skip_signature(true),
        };
        for (k, v) in overrides {
            builder = builder.with_config(AmazonS3ConfigKey::Client(*k), v);
        }

        Ok(Arc::new(builder.build().map_err(|e| {
            format!("cannot configure S3 store for {bucket}: {e}")
        })?))
    }

    /// The S3 signing region: `AWS_REGION`/`AWS_DEFAULT_REGION`, then the
    /// profile/IMDS region. With a custom endpoint and neither, `us-east-1`,
    /// as DuckDB and the AWS SDKs assume: S3-compatible hosts ignore it. On
    /// AWS itself the region picks the server, so none means an error.
    fn s3_region(env: Option<String>, sdk: Option<&str>, custom_endpoint: bool) -> Option<String> {
        env.or_else(|| sdk.map(str::to_owned))
            .or_else(|| custom_endpoint.then(|| "us-east-1".to_owned()))
    }

    #[cfg(test)]
    mod s3_tests;

    #[cfg(test)]
    mod region_tests {
        use super::s3_region;

        #[test]
        fn env_region_wins_then_the_profile_region() {
            assert_eq!(
                s3_region(Some("eu-west-1".into()), Some("us-west-2"), false).as_deref(),
                Some("eu-west-1")
            );
            assert_eq!(
                s3_region(None, Some("us-west-2"), true).as_deref(),
                Some("us-west-2")
            );
        }

        #[test]
        fn a_custom_endpoint_needs_no_region_but_aws_does() {
            // Source Cooperative and other S3-compatible hosts ignore the
            // region, so a user with no AWS profile must not be refused.
            assert_eq!(s3_region(None, None, true).as_deref(), Some("us-east-1"));
            assert_eq!(s3_region(None, None, false), None);
        }
    }

    /// Prefix of the `object_store` client-option overrides (#290 dimension 4):
    /// `TYLERTOO_HTTP_<KEY>=<value>` sets client option `<key>` (lowercased,
    /// e.g. `TYLERTOO_HTTP_HTTP2_ONLY=true`, `TYLERTOO_HTTP_TIMEOUT=60s`) on
    /// every remote store, whatever the scheme, so one sweep knob works on
    /// both https and s3 hosts. Experimental, like the `TYLERTOO_STAGING_*`
    /// knobs: see the `ENVIRONMENT` const in `environment.rs`.
    const CLIENT_VAR_PREFIX: &str = "TYLERTOO_HTTP_";

    /// Parse `TYLERTOO_HTTP_*` variables out of `vars` into client options,
    /// sorted by key so the log line is stable. An unknown key, or a value
    /// `object_store` cannot parse, is skipped with a warning naming the
    /// variable (the same warn-and-ignore as the `TYLERTOO_STAGING_*` knobs).
    /// No environment access, so it is unit-testable;
    /// [`effective_client_overrides`] feeds it the process environment.
    fn client_overrides(
        vars: impl IntoIterator<Item = (String, String)>,
    ) -> (Vec<(ClientConfigKey, String)>, Vec<String>) {
        let mut out = Vec::new();
        let mut warnings = Vec::new();
        for (name, value) in vars {
            let Some(suffix) = name.strip_prefix(CLIENT_VAR_PREFIX) else {
                continue;
            };
            let Ok(key) = suffix.to_ascii_lowercase().parse::<ClientConfigKey>() else {
                warnings.push(format!(
                    "{name} names no object_store client option; ignoring it"
                ));
                continue;
            };
            // `object_store` defers parsing a value to the store build, and
            // its error there ("failed to parse \"x\" as Duration") names
            // neither key nor variable. Probe-build a client with this one
            // option so a bad value is caught here, by name. No I/O.
            let probe = HttpBuilder::new()
                .with_url("http://127.0.0.1")
                .with_config(key, &value)
                .build();
            match probe {
                Ok(_) => out.push((key, value)),
                // The parse error can echo the value, so a redacted key
                // gets neither.
                Err(_) if redacted(key) => warnings.push(format!("{name} is invalid; ignoring it")),
                Err(e) => warnings.push(format!("{name}={value} is invalid ({e}); ignoring it")),
            }
        }
        out.sort_by(|a, b| a.0.as_ref().cmp(b.0.as_ref()));
        (out, warnings)
    }

    /// Client options whose value is never logged: a proxy URL can carry
    /// `user:password@` credentials.
    fn redacted(key: ClientConfigKey) -> bool {
        matches!(key, ClientConfigKey::ProxyUrl)
    }

    /// The client overrides, read from the environment on every store build
    /// (#804). Parsing probe-builds a client per variable, so the result is
    /// cached by the raw `TYLERTOO_HTTP_*` values and redone, with its
    /// warnings and one info line naming the overrides in force (so a #290
    /// sweep run records what it tested), only when they change.
    fn effective_client_overrides() -> Vec<(ClientConfigKey, String)> {
        type Raw = Vec<(String, String)>;
        type Overrides = Vec<(ClientConfigKey, String)>;
        static LAST: Mutex<Option<(Raw, Overrides)>> = Mutex::new(None);
        let mut raw: Raw = std::env::vars_os()
            .filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?)))
            .filter(|(k, _)| k.starts_with(CLIENT_VAR_PREFIX))
            .collect();
        raw.sort();
        let mut last = LAST
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some((_, overrides)) = last.as_ref().filter(|(seen, _)| *seen == raw) {
            return overrides.clone();
        }
        let (overrides, warnings) = client_overrides(raw.clone());
        *last = Some((raw, overrides.clone()));
        // Log unlocked: a logger (Python's) could re-enter a conversion.
        drop(last);
        for w in &warnings {
            log::warn!("[remote] {w}");
        }
        if let Some(line) = overrides_log_line(&overrides) {
            log::info!("[remote] {line}");
        }
        overrides
    }

    /// The environment a store is built from: the `AWS_*`, `GOOGLE_*` and
    /// `SERVICE_ACCOUNT` variables the builders' `from_env` read, and the `TYLERTOO_HTTP_*`
    /// client overrides. A cached store is reused only while this is
    /// unchanged (#804), so a changed region or credential builds a new one.
    fn store_env() -> StoreEnv {
        let mut vars: Vec<_> = std::env::vars_os()
            .filter(|(k, _)| {
                let k = k.to_string_lossy();
                k == "SERVICE_ACCOUNT"
                    || ["AWS_", "GOOGLE_", CLIENT_VAR_PREFIX]
                        .iter()
                        .any(|p| k.starts_with(p))
            })
            .collect();
        vars.sort();
        vars
    }

    /// The info line naming the client overrides in force, or `None` when
    /// there are none. A [`redacted`] key's value is never shown. Split out so
    /// the wording is unit-testable without capturing a logger.
    fn overrides_log_line(overrides: &[(ClientConfigKey, String)]) -> Option<String> {
        if overrides.is_empty() {
            return None;
        }
        let list: Vec<String> = overrides
            .iter()
            .map(|(k, v)| {
                let v = if redacted(*k) { "<redacted>" } else { v };
                format!("{}={v}", k.as_ref())
            })
            .collect();
        Some(format!(
            "client options from {CLIENT_VAR_PREFIX}*: {}",
            list.join(", ")
        ))
    }

    /// Floor for the per-reader column-chunk fetch cache. The true working set
    /// is one row group's compressed column chunks (the arrow reader
    /// interleaves the columns of the row group it is decoding), so
    /// [`RemoteSource::open_builder`] raises the live cap to the largest row
    /// group's working set when that exceeds this floor — otherwise a row group
    /// bigger than the cache thrashes, re-fetching an evicted chunk on the next
    /// batch (issue #261). This constant is just the small-input floor.
    const CHUNK_CACHE_MAX_BYTES: u64 = 256 * 1024 * 1024;

    /// Staging (pass 0, #286/#287) concurrency ceiling: at most this many
    /// row-group spans are fetched — and thus resident — at once. The live
    /// concurrency is the lesser of this and [`STAGE_MEM_BUDGET`] divided by
    /// the largest span, so a file of huge row groups never holds more than
    /// the budget's worth of in-flight spans in memory. Default only:
    /// overridable via `TYLERTOO_STAGING_CONCURRENCY` ([`staging_tunables`],
    /// #290) until the sweep settles real, host-aware values.
    const STAGE_MAX_CONCURRENCY: usize = 8;

    /// Transient-memory budget bounding staging concurrency. One row group's
    /// working set is already the in-memory chunk-cache ceiling (#261 sizes
    /// the cache to the largest row group), so reuse that figure: staging
    /// never holds more than a budget's worth of in-flight spans at once.
    /// Default only: overridable via `TYLERTOO_STAGING_MEM_BUDGET_BYTES`
    /// ([`staging_tunables`], #290).
    const STAGE_MEM_BUDGET: u64 = CHUNK_CACHE_MAX_BYTES;

    /// Staging coalescing window (#290 dimension 2): adjacent selected row
    /// groups merge into one range request while the merged span stays at or
    /// under this many bytes; a pruned row group always splits a merge. `0`
    /// (the default) keeps one request per row group, as #289 shipped.
    /// Overridable via `TYLERTOO_STAGING_COALESCE_BYTES`
    /// ([`staging_tunables`]).
    const STAGE_COALESCE_WINDOW: u64 = 0;

    /// Largest single staging request a row group's run of chunks is fetched
    /// as (#727 §1), before coalescing: a bigger run, or a bigger chunk, is
    /// fetched as sub-range requests of at most this size (and of at most
    /// the memory budget). One request then never has to move more than
    /// this inside the client timeout (30 s by default: 64 MiB needs about
    /// 2.2 MB/s), and a failure costs one piece. A coalescing window can
    /// still merge pieces into larger requests; a failed merged request is
    /// retried as its pieces.
    const STAGE_MAX_REQUEST_BYTES: u64 = 64 * 1024 * 1024;

    /// Pass-0 staging tunables (#290): the staging constants above, each
    /// overridable through a `TYLERTOO_STAGING_*` environment variable so the
    /// #290 parameter sweep can vary them per run without rebuilding.
    /// Experimental sweep knobs, not stable API — see
    /// the `ENVIRONMENT` const in `environment.rs`.
    ///
    /// The knobs change I/O *scheduling* only (how many range requests are in
    /// flight at once, and where one request ends and the next begins): the
    /// same bytes are staged into the
    /// same spill slots keyed by chunk offset, and both passes consume them
    /// through the reader's unchanged path, so output stays byte-identical
    /// whatever the values.
    mod staging_tunables {
        use super::{STAGE_COALESCE_WINDOW, STAGE_MAX_CONCURRENCY, STAGE_MEM_BUDGET};

        /// Override for [`STAGE_COALESCE_WINDOW`], in bytes.
        pub(super) use crate::input::COALESCE_VAR;
        /// Override for [`STAGE_MAX_CONCURRENCY`]: ceiling on in-flight
        /// row-group spans.
        pub(super) use crate::input::CONCURRENCY_VAR;
        /// Override for [`STAGE_MEM_BUDGET`]: transient-memory budget, in
        /// bytes (same unit as `TYLERTOO_AUTO_MEM_LIMIT_BYTES`).
        pub(super) use crate::input::MEM_BUDGET_VAR;

        /// Hard ceiling on the concurrency override: each in-flight span is a
        /// task holding a whole row group's bytes, so an absurd value is a
        /// memory/socket bomb, not a sweep point.
        pub(super) const CONCURRENCY_MAX: usize = 128;
        /// Floor for the budget override: below ~1 MiB the budget-derived
        /// concurrency is pinned to 1 anyway, and a 0 budget is pathological.
        const MEM_BUDGET_MIN: u64 = 1024 * 1024;
        /// Ceiling on the window override: a merged span is held whole in
        /// memory while it downloads, so past 1 GiB the window is a memory
        /// bomb rather than a sweep point.
        pub(super) const COALESCE_MAX: u64 = 1024 * 1024 * 1024;

        /// The resolved staging knobs.
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub(super) struct StagingTunables {
            /// Ceiling on in-flight row-group spans ([`CONCURRENCY_VAR`]).
            pub(super) max_concurrency: usize,
            /// Was [`CONCURRENCY_VAR`] set? Unset, the in-flight count is
            /// what the byte budget holds (#817 R1).
            pub(super) concurrency_set: bool,
            /// Transient-memory budget in bytes ([`MEM_BUDGET_VAR`]); live
            /// concurrency is `min(max_concurrency, mem_budget / largest span)`.
            pub(super) mem_budget: u64,
            /// Largest merged span, in bytes ([`COALESCE_VAR`]); `0` = one
            /// request per row group.
            pub(super) coalesce_window: u64,
            /// Was any variable set? Only [`effective`] knows (the
            /// resolver's `lookup` seam cannot distinguish "unset" from
            /// "set to the default"), so [`resolve`] always leaves this
            /// false; it exists to decide the log level of the effective
            /// and live-concurrency lines.
            pub(super) overridden: bool,
            /// Was [`MEM_BUDGET_VAR`] set? Only [`effective`] knows, as for
            /// `overridden`; the run budget then sizes staging by it for
            /// every profile (#788).
            pub(super) mem_budget_set: bool,
        }

        impl Default for StagingTunables {
            fn default() -> Self {
                Self {
                    max_concurrency: STAGE_MAX_CONCURRENCY,
                    concurrency_set: false,
                    mem_budget: STAGE_MEM_BUDGET,
                    coalesce_window: STAGE_COALESCE_WINDOW,
                    overridden: false,
                    mem_budget_set: false,
                }
            }
        }

        /// Resolve the tunables through `lookup` (a `&str -> Option<String>`
        /// seam, so unit tests never touch the process-global environment).
        ///
        /// Never panics and never yields a pathological value: an unset
        /// variable keeps its default; an unparsable value falls back to the
        /// default; a parsable but out-of-range value is clamped to the
        /// nearest bound. Each bad value produces exactly one warning naming
        /// its variable (#429 discipline). Warnings are *returned*, not
        /// logged, so the behavior is unit-testable; [`effective`] logs them.
        pub(super) fn resolve(
            lookup: impl Fn(&str) -> Option<String>,
        ) -> (StagingTunables, Vec<String>) {
            let mut warnings = Vec::new();
            let max_concurrency = resolve_one(
                &lookup,
                CONCURRENCY_VAR,
                STAGE_MAX_CONCURRENCY,
                1,
                CONCURRENCY_MAX,
                &mut warnings,
            );
            let mem_budget = resolve_one(
                &lookup,
                MEM_BUDGET_VAR,
                STAGE_MEM_BUDGET,
                MEM_BUDGET_MIN,
                u64::MAX,
                &mut warnings,
            );
            let mut coalesce_window = resolve_one(
                &lookup,
                COALESCE_VAR,
                STAGE_COALESCE_WINDOW,
                0,
                COALESCE_MAX,
                &mut warnings,
            );
            // A merged span is held whole while it downloads, so a window
            // over the budget would overshoot it even at concurrency 1.
            if coalesce_window > mem_budget {
                warnings.push(format!(
                    "{COALESCE_VAR}={coalesce_window} exceeds the staging memory \
                     budget ({mem_budget} B, {MEM_BUDGET_VAR}); clamping the \
                     window to the budget"
                ));
                coalesce_window = mem_budget;
            }
            (
                StagingTunables {
                    max_concurrency,
                    concurrency_set: lookup(CONCURRENCY_VAR).is_some(),
                    mem_budget,
                    coalesce_window,
                    overridden: false,
                    mem_budget_set: false,
                },
                warnings,
            )
        }

        /// One knob: unset → `default`; unparsable → `default` + warning;
        /// parsed but outside `min..=max` → clamped to the violated bound +
        /// warning. Whitespace around the value is tolerated (same as the
        /// `TYLERTOO_AUTO_MEM_LIMIT_BYTES` resolver).
        fn resolve_one<T>(
            lookup: impl Fn(&str) -> Option<String>,
            var: &str,
            default: T,
            min: T,
            max: T,
            warnings: &mut Vec<String>,
        ) -> T
        where
            T: std::str::FromStr + Ord + Copy + std::fmt::Display,
        {
            let Some(raw) = lookup(var) else {
                return default;
            };
            match raw.trim().parse::<T>() {
                Ok(v) if v < min => {
                    warnings.push(format!(
                        "{var}={raw} is below the minimum {min}; clamping to {min}"
                    ));
                    min
                }
                Ok(v) if v > max => {
                    warnings.push(format!(
                        "{var}={raw} is above the maximum {max}; clamping to {max}"
                    ));
                    max
                }
                Ok(v) => v,
                Err(_) => {
                    // A plain non-negative integer that merely overflows `T`
                    // is out of range, not malformed, so clamp it like any
                    // other out-of-range value. Falling back to the default
                    // here would contradict the documented behaviour and
                    // report "is not a non-negative integer" about a string
                    // that plainly is one.
                    let digits = raw.trim();
                    let digits = digits.strip_prefix('+').unwrap_or(digits);
                    if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) {
                        warnings.push(format!(
                            "{var}={raw} is above the maximum {max}; clamping to {max}"
                        ));
                        max
                    } else {
                        warnings.push(format!(
                            "{var}={raw:?} is not a non-negative integer; \
                             using the default {default}"
                        ));
                        default
                    }
                }
            }
        }

        /// The effective tunables, resolved from the real environment on
        /// every call (#804), so a long-lived process (Python) that changes
        /// a variable between conversions is honoured. Any fallback/clamp
        /// warnings and one line with the effective values are logged when
        /// the result changes — info when an override is set (so a #290
        /// sweep run can confirm what it tested), debug otherwise.
        pub(super) fn effective() -> StagingTunables {
            static LOGGED: std::sync::Mutex<Option<(StagingTunables, Vec<String>)>> =
                std::sync::Mutex::new(None);
            let lookup = |name: &str| std::env::var(name).ok();
            let overridden = [CONCURRENCY_VAR, MEM_BUDGET_VAR, COALESCE_VAR]
                .iter()
                .any(|v| lookup(v).is_some());
            let mem_budget_set = lookup(MEM_BUDGET_VAR).is_some();
            let (mut tunables, warnings) = resolve(lookup);
            tunables.overridden = overridden;
            tunables.mem_budget_set = mem_budget_set;
            let now = Some((tunables, warnings.clone()));
            let mut logged = LOGGED
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let changed = *logged != now;
            if changed {
                *logged = now;
            }
            // Log unlocked: a logger (Python's) could re-enter a conversion.
            drop(logged);
            if changed {
                for w in &warnings {
                    log::warn!("[stage] {w}");
                }
                let line = format!(
                    "[stage] staging tunables: concurrency ceiling={} \
                     ({CONCURRENCY_VAR}), mem budget={} B ({MEM_BUDGET_VAR}), \
                     coalesce window={} B ({COALESCE_VAR})",
                    tunables.max_concurrency, tunables.mem_budget, tunables.coalesce_window
                );
                if overridden {
                    log::info!("{line}");
                } else {
                    log::debug!("{line}");
                }
            }
            tunables
        }

        /// Log this operation's *live* in-flight concurrency, at info
        /// when an override is set.
        ///
        /// [`effective`]'s line reports the concurrency *ceiling*, but the
        /// live value is `min(ceiling, budget / largest span)`. A budget that
        /// caps a requested ceiling would otherwise leave a #290 sweep
        /// recording a concurrency it never actually ran — the 8 and 16
        /// points of a 1/2/4/8/16 sweep produce identical runs on an input
        /// whose row groups are large enough, and only the ceiling appears in
        /// the log. Each staging operation reports its own value, including
        /// later operations in the same process.
        pub(super) fn log_live_concurrency(t: &StagingTunables, concurrency: usize, max_span: u64) {
            if !t.overridden {
                return;
            }
            if concurrency < t.max_concurrency {
                log::info!(
                    "[stage] live concurrency {concurrency}: the {} B budget \
                     over the largest {max_span} B span caps the {} ceiling",
                    t.mem_budget,
                    t.max_concurrency
                );
            } else {
                log::info!(
                    "[stage] live concurrency {concurrency}, at the {} ceiling",
                    t.max_concurrency
                );
            }
        }
    }

    /// One staging request: a contiguous byte span covering one selected row
    /// group, or several adjacent ones once [`coalesce_spans`] merges them,
    /// plus the `(chunk_start, len)` of every column chunk inside it — keyed
    /// exactly how the L2 spill and [`RemoteReader::chunk_data`] look chunks
    /// up (`chunk.start`), so a staged slice is a drop-in L2 hit.
    #[derive(Debug, Clone)]
    struct StagedSpan {
        span: Range<u64>,
        chunks: Vec<Piece>,
        /// Where each pre-coalesce unit (one run of kept chunks of one row
        /// group, or one sub-range piece of it) starts in `chunks`; a failed
        /// request is retried as these units ([`stage_parts`]).
        seams: Vec<usize>,
    }

    impl StagedSpan {
        /// One unit over `pieces` (non-empty, in file order).
        fn unit(pieces: Vec<Piece>) -> Self {
            let start = pieces.first().map_or(0, Piece::start);
            let end = pieces.iter().map(Piece::end).max().unwrap_or(start);
            Self {
                span: start..end,
                chunks: pieces,
                seams: vec![0],
            }
        }

        /// The units a coalesced request merged, each its own request.
        fn units(&self) -> Vec<StagedSpan> {
            let mut bounds = self.seams.clone();
            bounds.push(self.chunks.len());
            bounds
                .windows(2)
                .filter(|w| w[0] < w[1])
                .map(|w| StagedSpan::unit(self.chunks[w[0]..w[1]].to_vec()))
                .collect()
        }

        /// Bytes of column chunk this request carries (its unowned gap
        /// bytes excluded).
        fn chunk_bytes(&self) -> u64 {
            self.chunks.iter().map(|p| p.len as u64).sum()
        }
    }

    /// A column chunk, or the part of one a sub-range request carries
    /// (#727 §1): `len` bytes at offset `at` of the `chunk_len`-byte chunk
    /// starting at `chunk_start`. The spill slot is keyed by `chunk_start`,
    /// exactly how [`RemoteReader::chunk_data`] looks chunks up, and fills in
    /// once every piece of the chunk has landed.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    struct Piece {
        chunk_start: u64,
        chunk_len: usize,
        at: usize,
        len: usize,
    }

    impl Piece {
        fn whole(chunk_start: u64, len: usize) -> Self {
            Self {
                chunk_start,
                chunk_len: len,
                at: 0,
                len,
            }
        }

        fn start(&self) -> u64 {
            self.chunk_start + self.at as u64
        }

        fn end(&self) -> u64 {
            self.start() + self.len as u64
        }
    }

    /// Cut a unit larger than `cap` bytes into sub-range units of at most
    /// `cap` (#727 §1): a 1.3 GiB geometry chunk becomes many concurrent
    /// requests instead of one that must finish inside the client timeout,
    /// and a failure costs one piece, not the chunk.
    fn split_unit(unit: StagedSpan, cap: u64) -> Vec<StagedSpan> {
        if unit.span.end - unit.span.start <= cap {
            return vec![unit];
        }
        let step = usize::try_from(cap).unwrap_or(usize::MAX).max(1);
        let mut out = Vec::new();
        let mut cur: Vec<Piece> = Vec::new();
        for p in unit.chunks {
            let mut at = p.at;
            while at < p.at + p.len {
                let piece = Piece {
                    at,
                    len: (p.at + p.len - at).min(step),
                    ..p
                };
                if cur.first().is_some_and(|f| piece.end() - f.start() > cap) {
                    out.push(StagedSpan::unit(std::mem::take(&mut cur)));
                }
                cur.push(piece);
                at += piece.len;
            }
        }
        if !cur.is_empty() {
            out.push(StagedSpan::unit(cur));
        }
        out
    }

    /// One remote part's staging plan (#788): its requests, and the bytes of
    /// every projected chunk of its selected row groups.
    #[derive(Debug, Default)]
    pub(crate) struct PartPlan {
        requests: Vec<StagedSpan>,
        bytes_to_stage: u64,
    }

    impl PartPlan {
        /// See [`super::PartStaging::bytes_to_stage`].
        pub(crate) fn bytes_to_stage(&self) -> u64 {
            self.bytes_to_stage
        }

        /// See [`super::PartStaging::bytes_to_fetch`].
        pub(crate) fn bytes_to_fetch(&self) -> u64 {
            self.requests
                .iter()
                .map(|r| r.span.end - r.span.start)
                .fold(0, u64::saturating_add)
        }

        /// See [`super::PartStaging::request_count`].
        pub(crate) fn request_count(&self) -> usize {
            self.requests.len()
        }

        /// See [`super::PartStaging::largest_request`].
        pub(crate) fn largest_request(&self) -> u64 {
            self.requests
                .iter()
                .map(|r| r.span.end - r.span.start)
                .max()
                .unwrap_or(0)
        }
    }

    /// Merge adjacent row-group spans into fewer, larger requests (#290
    /// dimension 2). Neighbours in file order merge while the merged span
    /// stays within `window` bytes and no `blocked` (unselected) row group
    /// lies between them; unowned bytes between two selected spans count
    /// toward the window. `window == 0` returns one span per row group, and a
    /// row group larger than the window stays a request of its own.
    ///
    /// Only request boundaries move: every chunk keeps its own spill slot, so
    /// the staged bytes, and the output, do not change.
    fn coalesce_spans(
        mut plan: Vec<StagedSpan>,
        blocked: &[Range<u64>],
        window: u64,
    ) -> Vec<StagedSpan> {
        plan.sort_by_key(|s| s.span.start);
        // Blocked spans by start, with a running max of their ends, so "does
        // any blocked span overlap this gap" is one binary search rather than
        // a scan per pair (a part can have tens of thousands of row groups).
        let mut blocked = blocked.to_vec();
        blocked.sort_by_key(|b| b.start);
        let max_end: Vec<u64> = blocked
            .iter()
            .scan(0u64, |m, b| {
                *m = (*m).max(b.end);
                Some(*m)
            })
            .collect();
        let gap_is_clear = |gap: &Range<u64>| {
            let n = blocked.partition_point(|b| b.start < gap.end);
            n == 0 || max_end[n - 1] <= gap.start
        };
        let mut out: Vec<StagedSpan> = Vec::with_capacity(plan.len());
        for next in plan {
            if let Some(cur) = out.last_mut() {
                let gap = cur.span.end..next.span.start;
                let fits = next.span.end.saturating_sub(cur.span.start) <= window;
                if fits && gap.start <= gap.end && gap_is_clear(&gap) {
                    cur.span.end = next.span.end;
                    let offset = cur.chunks.len();
                    cur.seams.extend(next.seams.iter().map(|s| s + offset));
                    cur.chunks.extend(next.chunks);
                    continue;
                }
            }
            out.push(next);
        }
        out
    }

    /// Stage several remote parts' plans at once (pass 0, #727 §2).
    ///
    /// Every request of every part goes into ONE queue, in part then file
    /// order, so concurrency spans parts. A request is admitted
    /// while fewer than the concurrency ceiling are in flight and the bytes
    /// in flight stay within the memory budget, and always when nothing is
    /// in flight (so a request larger than the budget still runs, alone).
    /// `budget` (a memory-budget grant, #788, or
    /// [`super::unbudgeted_stage_admission`]) is the admission's byte budget.
    pub(crate) fn stage_parts(
        parts: &[(&RemoteSource, &PartPlan)],
        budget: u64,
    ) -> Result<super::StagingReport, InputError> {
        stage_parts_with(
            parts,
            &staging_tunables::StagingTunables {
                mem_budget: budget,
                ..staging_tunables::effective()
            },
        )
    }

    /// See [`super::stage_admission`].
    pub(crate) fn stage_admission() -> super::StageAdmission {
        admission(&staging_tunables::effective())
    }

    fn admission(tunables: &staging_tunables::StagingTunables) -> super::StageAdmission {
        super::StageAdmission {
            max_concurrency: tunables.max_concurrency,
            concurrency_set: tunables.concurrency_set,
            concurrency_cap: staging_tunables::CONCURRENCY_MAX,
            mem_budget: tunables.mem_budget,
            mem_budget_set: tunables.mem_budget_set,
        }
    }

    /// An error retrying cannot fix: the object changed under the footer
    /// (#430 etag), vanished, or is not ours to read. The passes would fail
    /// the same way, so staging stops and reports it.
    fn fatal_fetch_error(e: &object_store::Error) -> bool {
        use object_store::Error as E;
        matches!(
            e,
            E::NotFound { .. }
                | E::Precondition { .. }
                | E::NotModified { .. }
                | E::PermissionDenied { .. }
                | E::Unauthenticated { .. }
                | E::InvalidPath { .. }
                | E::NotSupported { .. }
                | E::NotImplemented { .. }
        )
    }

    fn stage_parts_with(
        parts: &[(&RemoteSource, &PartPlan)],
        tunables: &staging_tunables::StagingTunables,
    ) -> Result<super::StagingReport, InputError> {
        use futures_util::stream::{FuturesUnordered, StreamExt};

        // (source, request, already retried once)
        let mut queue: std::collections::VecDeque<(&RemoteSource, StagedSpan, bool)> = parts
            .iter()
            .flat_map(|&(source, plan)| {
                plan.requests
                    .iter()
                    .map(move |r| (source, r.clone(), false))
            })
            .collect();
        let mut report = super::StagingReport::default();
        if queue.is_empty() {
            return Ok(report);
        }
        let largest = queue
            .iter()
            .map(|(_, r, _)| r.span.end - r.span.start)
            .max()
            .unwrap_or(0);
        // #817 R1: as many as the byte budget (a grant of whole largest
        // requests) holds, unless the env pins the count.
        let max_in_flight = admission(tunables).requests_within(largest, 1);
        log::debug!(
            "[stage] fetching {} span(s) over {} part(s), up to {} in flight \
             (largest span {largest} B, budget {} B)",
            queue.len(),
            parts.iter().filter(|(_, p)| !p.requests.is_empty()).count(),
            max_in_flight,
            tunables.mem_budget
        );
        runtime().block_on(async {
            let mut inflight = FuturesUnordered::new();
            let mut inflight_bytes = 0u64;
            loop {
                while let Some((_, request, _)) = queue.front() {
                    let len = request.span.end - request.span.start;
                    let admit = inflight.is_empty()
                        || (inflight.len() < max_in_flight
                            && inflight_bytes.saturating_add(len) <= tunables.mem_budget);
                    if !admit {
                        break;
                    }
                    let Some((source, request, retried)) = queue.pop_front() else {
                        break;
                    };
                    inflight_bytes += len;
                    inflight.push(async move {
                        let got = source
                            .object_meta
                            .get_range(
                                source.store.as_ref(),
                                &source.location,
                                request.span.clone(),
                            )
                            .await;
                        (source, request, retried, got)
                    });
                    report.max_in_flight = report.max_in_flight.max(inflight.len() as u64);
                }
                let Some((source, request, retried, got)) = inflight.next().await else {
                    break;
                };
                let len = request.span.end - request.span.start;
                inflight_bytes -= len;
                let failure = match got {
                    Ok(bytes) if bytes.len() as u64 == len => {
                        source.land(&request, &bytes);
                        report.requests += 1;
                        report.bytes_fetched += bytes.len() as u64;
                        continue;
                    }
                    Ok(bytes) => format!(
                        "{}: short read, {} of {len} bytes for {:?}",
                        source.url,
                        bytes.len(),
                        request.span
                    ),
                    Err(e) if fatal_fetch_error(&e) => {
                        return Err(InputError::Parquet(ParquetError::External(Box::new(e))));
                    }
                    Err(e) => format!("{}: {e}", source.url),
                };
                // #727 §1: a transient failure costs only this request's
                // chunks. Retry it once, as its units (a coalesced request
                // splits back into its row groups' runs and pieces), ahead of
                // the rest of the queue; a second failure leaves its chunks
                // to the reader's lazy network path and staging goes on.
                log::debug!("[stage] request {:?} failed ({failure})", request.span);
                if retried {
                    report.failed_requests += 1;
                    report.unstaged_bytes += request.chunk_bytes();
                    report.first_error.get_or_insert(failure);
                } else {
                    for unit in request.units().into_iter().rev() {
                        queue.push_front((source, unit, true));
                    }
                }
            }
            Ok::<(), InputError>(())
        })?;
        staging_tunables::log_live_concurrency(tunables, report.max_in_flight as usize, largest);
        Ok(report)
    }

    /// On-disk overflow for fetched column chunks (issue #219).
    ///
    /// The in-memory [`ChunkCache`] holds only one row group's working set, so
    /// across the streaming pipeline's multiple passes (assign, coarse levels,
    /// finest streamed last) a chunk evicted from memory is otherwise
    /// re-fetched over the network. Spilling every fetched chunk to a local
    /// temp file and draining re-reads from disk bounds remote traffic to ≈1×
    /// the object, regardless of pass or level count.
    ///
    /// The temp file is anonymous ([`tempfile::tempfile`]): it is unlinked on
    /// creation, so it never appears in the filesystem and the OS reclaims its
    /// space when the last handle drops. Its directory follows `TMPDIR`; point
    /// that at real disk if the default temp dir is a small tmpfs.
    ///
    /// Best-effort: if the temp file cannot be created or an I/O op fails, the
    /// spill disables itself (logging once) and the reader falls back to
    /// network re-fetch — correctness is unaffected, only the re-fetch cost
    /// returns. Access is serialized by the enclosing `Mutex`; the pipeline's
    /// passes read the input sequentially, so lock contention is negligible.
    #[derive(Debug, Default)]
    struct DiskSpill {
        /// Lazily created on the first spilled chunk; `None` until then, or
        /// left `None` after a spill error disables the cache.
        file: Option<File>,
        /// `chunk.start` → (offset within the spill file, byte length).
        index: std::collections::HashMap<u64, (u64, usize)>,
        /// Append cursor: total bytes written to the spill file so far.
        write_offset: u64,
        /// Set after a create/read/write error so we stop touching disk.
        disabled: bool,
        /// Directory for the (anonymous) spill file — `--spill-dir`, issue
        /// #272. `None` follows the process temp dir (`$TMPDIR`). Honored
        /// at file creation, i.e. on the first spilled chunk.
        dir: Option<PathBuf>,
        /// Chunks staged as sub-range pieces (#727 §1) that are still
        /// missing bytes. A chunk joins `index` only once all of its pieces
        /// have landed.
        pending: std::collections::HashMap<u64, PendingChunk>,
        /// Rolling staging's window in bytes (`None`: pass 0 stages the whole
        /// read up front). Kept here, beside the spill directory, because it
        /// is a property of how this part's spill is used; see
        /// `ConvertSource::set_rolling_stage_window`.
        rolling_window: Option<u64>,
    }

    /// A chunk whose pieces are still landing (#727 §1): its reserved slot
    /// and the byte ranges (within the chunk) written so far, sorted and
    /// disjoint. Ranges, not a byte count: a second staging of a partly
    /// staged chunk fetches every piece again, and a piece that lands twice
    /// must not count as the bytes of one that never did.
    #[derive(Debug)]
    struct PendingChunk {
        offset: u64,
        len: usize,
        landed: Vec<Range<usize>>,
    }

    impl PendingChunk {
        /// Record `piece` as written; `true` once every byte is in.
        fn land(&mut self, piece: Range<usize>) -> bool {
            let mut merged = piece;
            self.landed.retain(|r| {
                let touches = r.start <= merged.end && merged.start <= r.end;
                if touches {
                    merged = merged.start.min(r.start)..merged.end.max(r.end);
                }
                !touches
            });
            let at = self.landed.partition_point(|r| r.start < merged.start);
            self.landed.insert(at, merged);
            self.landed.iter().map(|r| r.len()).sum::<usize>() >= self.len
        }
    }

    /// #273: the warning to emit when `dir` (the resolved spill directory)
    /// lives on a RAM-backed filesystem, or `None` when it is real disk or
    /// detection is unavailable (best-effort). Spilling to tmpfs/ramfs trades
    /// network bytes for memory pressure, defeating the spill and risking OOM.
    /// Split out so the wording is unit-testable without capturing a logger.
    fn ram_backed_spill_warning(dir: &Path) -> Option<String> {
        (crate::fs_probe::is_ram_backed(dir) == Some(true)).then(|| {
            format!(
                "input spill directory {} is on a RAM-backed filesystem \
                 (tmpfs/ramfs); spilling there consumes memory instead of disk \
                 and can OOM on large inputs — point --spill-dir (or $TMPDIR) at \
                 a real-disk location",
                redact_path(dir)
            )
        })
    }

    impl DiskSpill {
        /// Whether the chunk starting at `chunk_start` is already spilled
        /// (and the spill still serves reads).
        fn holds(&self, chunk_start: u64) -> bool {
            !self.disabled && self.index.contains_key(&chunk_start)
        }

        /// Serve a previously spilled chunk, if present. `None` means "not
        /// spilled — fetch it over the network"; a read error disables the
        /// spill and also returns `None` so the caller falls back to fetch.
        fn get(&mut self, chunk_start: u64) -> Option<Bytes> {
            if self.disabled {
                return None;
            }
            let (offset, len) = *self.index.get(&chunk_start)?;
            let file = self.file.as_mut()?;
            let mut buf = vec![0u8; len];
            match file
                .seek(SeekFrom::Start(offset))
                .and_then(|_| file.read_exact(&mut buf))
            {
                Ok(()) => Some(Bytes::from(buf)),
                Err(e) => {
                    log::warn!("input spill read failed ({e}); falling back to network re-fetch");
                    self.disabled = true;
                    None
                }
            }
        }

        /// Record a freshly fetched chunk on disk for later passes. No-op if
        /// the spill is disabled or already holds this chunk; a create/write
        /// error disables the spill.
        fn put(&mut self, chunk_start: u64, data: &Bytes) {
            self.put_piece(Piece::whole(chunk_start, data.len()), data);
        }

        /// Write one piece of a chunk into the chunk's reserved slot; the
        /// chunk is served once all of its bytes are in (#727 §1). A whole
        /// chunk is a single piece. A short `data` is ignored.
        fn put_piece(&mut self, piece: Piece, data: &[u8]) {
            if self.disabled
                || self.index.contains_key(&piece.chunk_start)
                || data.len() != piece.len
            {
                return;
            }
            if !self.ensure_file() {
                return;
            }
            let offset = match self.pending.get(&piece.chunk_start) {
                Some(p) => p.offset,
                None => {
                    let offset = self.write_offset;
                    self.write_offset += piece.chunk_len as u64;
                    self.pending.insert(
                        piece.chunk_start,
                        PendingChunk {
                            offset,
                            len: piece.chunk_len,
                            landed: Vec::new(),
                        },
                    );
                    offset
                }
            };
            let file = self.file.as_mut().expect("spill file present");
            if let Err(e) = file
                .seek(SeekFrom::Start(offset + piece.at as u64))
                .and_then(|_| file.write_all(data))
            {
                log::warn!("input spill write failed ({e}); falling back to network re-fetch");
                self.disabled = true;
                return;
            }
            let Some(pending) = self.pending.get_mut(&piece.chunk_start) else {
                return;
            };
            if pending.land(piece.at..piece.at + piece.len) {
                self.pending.remove(&piece.chunk_start);
                self.index
                    .insert(piece.chunk_start, (offset, piece.chunk_len));
            }
        }

        /// Create the spill file on first use; `false` once the spill is
        /// disabled (creation failed, or an earlier I/O error).
        fn ensure_file(&mut self) -> bool {
            if self.file.is_some() {
                return true;
            }
            // #273: warn once (the spill file is created exactly once) when
            // the resolved directory is RAM-backed. `tempfile()` follows
            // `std::env::temp_dir()` ($TMPDIR or /tmp) when no dir is set.
            let resolved = self.dir.clone().unwrap_or_else(std::env::temp_dir);
            if let Some(msg) = ram_backed_spill_warning(&resolved) {
                log::warn!("{msg}");
            }
            let created = match self.dir.as_deref() {
                Some(d) => tempfile::tempfile_in(d),
                None => tempfile::tempfile(),
            };
            match created {
                Ok(f) => {
                    self.file = Some(f);
                    true
                }
                Err(e) => {
                    let e = crate::atomic_output::temp_error(&resolved, &e);
                    log::warn!(
                        "could not create an input spill file ({e}); remote \
                         re-reads will re-fetch over the network"
                    );
                    self.disabled = true;
                    false
                }
            }
        }
    }

    /// Per-reader cache of whole column chunks, insertion-ordered for
    /// eviction. This is the "buffered range-fetch adapter": the page reader
    /// asks for a column chunk's bytes in many small pieces (a thrift page
    /// header via `get_read`, then each page via `get_bytes`); fetching the
    /// whole chunk on first touch turns that into ONE range request per
    /// selected column chunk. Chunks of bbox-pruned row groups are never
    /// touched, so they are still never fetched.
    ///
    /// `cap` is the eviction budget. It starts at the [`CHUNK_CACHE_MAX_BYTES`]
    /// floor and is raised at open time to the largest row group's working set
    /// ([`RemoteSource::open_builder`]) so that a row group whose column chunks
    /// exceed the floor is never evicted mid-read (#261).
    #[derive(Debug)]
    struct ChunkCache {
        entries: std::collections::HashMap<u64, (Range<u64>, Bytes)>,
        order: std::collections::VecDeque<u64>,
        total: u64,
        cap: u64,
    }

    impl ChunkCache {
        fn new(cap: u64) -> Self {
            ChunkCache {
                entries: std::collections::HashMap::new(),
                order: std::collections::VecDeque::new(),
                total: 0,
                cap,
            }
        }
    }

    /// Range-request reader over one remote object. Cloneable; all clones
    /// share the source's counters (the chunk cache too — it lives per
    /// source, so multi-pass pipelines could reuse it, though in practice
    /// eviction keeps it near one row group).
    #[derive(Debug, Clone)]
    pub struct RemoteReader {
        store: Arc<dyn ObjectStore>,
        location: ObjectPath,
        object_meta: tylertoo_io::RemoteObjectMeta,
        shared: Arc<SharedState>,
        cache: Arc<Mutex<ChunkCache>>,
        spill: Arc<Mutex<DiskSpill>>,
    }

    impl RemoteReader {
        /// Total object size (the [`tylertoo_io::Length`] answer).
        pub(crate) fn object_size(&self) -> u64 {
            self.object_meta.size
        }

        /// One counted range GET.
        fn fetch(&self, range: Range<u64>) -> Result<Bytes, ParquetError> {
            let bytes = runtime()
                .block_on(self.object_meta.get_range(
                    self.store.as_ref(),
                    &self.location,
                    range.clone(),
                ))
                .map_err(|e| ParquetError::External(Box::new(e)))?;
            self.shared.requests.fetch_add(1, Ordering::Relaxed);
            self.shared
                .bytes
                .fetch_add(bytes.len() as u64, Ordering::Relaxed);
            self.shared
                .ranges
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(range);
            Ok(bytes)
        }

        /// The column chunk containing `start..end`, if the footer is parsed
        /// and the range falls entirely inside one chunk.
        fn chunk_containing(&self, start: u64, end: u64) -> Option<Range<u64>> {
            let chunks = self.shared.chunk_ranges.get()?;
            let idx = chunks.partition_point(|r| r.start <= start);
            let chunk = chunks.get(idx.checked_sub(1)?)?;
            (start >= chunk.start && end <= chunk.end).then(|| chunk.clone())
        }

        /// Bytes of a whole column chunk, served from the cheapest tier that
        /// holds it: the in-memory cache (L1), the local disk spill (L2, #219),
        /// or a single network range request (L3). A byte therefore crosses the
        /// network at most once across the pipeline's passes.
        fn chunk_data(&self, chunk: &Range<u64>) -> Result<Bytes, ParquetError> {
            // L1: in-memory cache (hot, one row group's working set).
            {
                let cache = self
                    .cache
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if let Some((_, data)) = cache.entries.get(&chunk.start) {
                    return Ok(data.clone());
                }
            }
            // L2: local disk spill. A hit avoids re-fetching over the network on
            // a later pass; re-warm L1 so same-pass touches stay in memory.
            if let Some(data) = self
                .spill
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .get(chunk.start)
            {
                self.cache_insert(chunk, &data);
                return Ok(data);
            }
            // L3: network. Fetch once, then spill the bytes for later passes.
            let data = self.fetch(chunk.clone())?;
            // #430: a store that returns fewer bytes than the chunk declares
            // (truncated download) is an error here, before anything is
            // cached or sliced from it.
            if data.len() as u64 != chunk.end - chunk.start {
                return Err(self.short_chunk_error(chunk, data.len()));
            }
            self.spill
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .put(chunk.start, &data);
            self.cache_insert(chunk, &data);
            Ok(data)
        }

        /// Insert a chunk into the in-memory L1 cache, evicting in insertion
        /// order until the working-set budget (`cap`, sized to the largest row
        /// group in [`RemoteSource::open_builder`]) is respected.
        fn cache_insert(&self, chunk: &Range<u64>, data: &Bytes) {
            let mut cache = self
                .cache
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if !cache.entries.contains_key(&chunk.start) {
                cache.total += data.len() as u64;
                cache
                    .entries
                    .insert(chunk.start, (chunk.clone(), data.clone()));
                cache.order.push_back(chunk.start);
                while cache.total > cache.cap {
                    let Some(oldest) = cache.order.pop_front() else {
                        break;
                    };
                    if let Some((_, evicted)) = cache.entries.remove(&oldest) {
                        cache.total -= evicted.len() as u64;
                    }
                }
            }
        }

        /// Exact-range read for [`tylertoo_io::ChunkReader::get_bytes`].
        pub(crate) fn get_bytes_range(
            &self,
            start: u64,
            length: usize,
        ) -> Result<Bytes, ParquetError> {
            let end = start
                .checked_add(length as u64)
                .filter(|end| *end <= self.object_meta.size)
                .ok_or_else(|| {
                    ParquetError::EOF(format!(
                        "range {start}..{} beyond object size {} for {}",
                        start as u128 + length as u128,
                        self.object_meta.size,
                        self.location
                    ))
                })?;
            if length == 0 {
                return Ok(Bytes::new());
            }
            let tail_bytes = |at: u64, tail: &Bytes| {
                let off = usize::try_from(start.checked_sub(at)?).ok()?;
                let bytes = tail.get(off..off.checked_add(length)?)?;
                Some(tail.slice_ref(bytes))
            };
            if let Some((at, tail, _)) = &*self
                .shared
                .footer_tail
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
            {
                if let Some(bytes) = tail_bytes(*at, tail) {
                    return Ok(bytes);
                }
            }
            if let Some((at, tail)) = &*self
                .shared
                .parsed_tail
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
            {
                if let Some(bytes) = tail_bytes(*at, tail) {
                    return Ok(bytes);
                }
            }
            // Page reads land inside a column chunk: serve them from the
            // whole-chunk buffer (one request per chunk). Everything else
            // (footer tail, metadata) is fetched exactly.
            if let Some(chunk) = self.chunk_containing(start, end) {
                let data = self.chunk_data(&chunk)?;
                // Checked (#430): the store may have returned fewer bytes
                // than the chunk declares (truncated download); slicing
                // past `data.len()` would panic.
                let slice = usize::try_from(start - chunk.start)
                    .ok()
                    .and_then(|off| off.checked_add(length).map(|e| off..e))
                    .filter(|r| r.end <= data.len())
                    .ok_or_else(|| self.short_chunk_error(&chunk, data.len()))?;
                return Ok(data.slice(slice));
            }
            self.fetch(start..end)
        }

        /// The error for a column chunk the store returned short (#430).
        fn short_chunk_error(&self, chunk: &Range<u64>, got: usize) -> ParquetError {
            ParquetError::EOF(format!(
                "column chunk {chunk:?} of {} returned {got} bytes, expected {} \
                 (truncated download?)",
                self.location,
                chunk.end - chunk.start
            ))
        }

        /// Chunked sequential reader for
        /// [`tylertoo_io::ChunkReader::get_read`] (not used by the
        /// arrow reader path, provided for trait completeness).
        pub(crate) fn sequential_reader(&self, start: u64) -> SequentialRemoteRead {
            SequentialRemoteRead {
                reader: self.clone(),
                pos: start,
                buf: Bytes::new(),
                buf_offset: 0,
            }
        }
    }

    /// `Read` adapter fetching forward in [`SEQUENTIAL_CHUNK`] steps, each
    /// step clamped to the column chunk containing the read position.
    pub(crate) struct SequentialRemoteRead {
        reader: RemoteReader,
        pos: u64,
        buf: Bytes,
        buf_offset: usize,
    }

    impl std::io::Read for SequentialRemoteRead {
        fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
            if self.buf_offset >= self.buf.len() {
                let remaining = self.reader.object_meta.size.saturating_sub(self.pos);
                if remaining == 0 {
                    return Ok(0);
                }
                // Inside a column chunk (the page-header read path): serve
                // the rest of the chunk from the whole-chunk buffer.
                if let Some(chunk) = self.reader.chunk_containing(self.pos, self.pos + 1) {
                    let data = self
                        .reader
                        .chunk_data(&chunk)
                        .map_err(std::io::Error::other)?;
                    // Checked (#430): a short chunk must not slice past
                    // the bytes the store actually returned.
                    let offset = usize::try_from(self.pos - chunk.start)
                        .ok()
                        .filter(|off| *off <= data.len())
                        .ok_or_else(|| {
                            std::io::Error::other(self.reader.short_chunk_error(&chunk, data.len()))
                        })?;
                    self.buf = data.slice(offset..);
                    self.buf_offset = 0;
                    self.pos = chunk.end;
                } else {
                    let want_end = self.pos + remaining.min(SEQUENTIAL_CHUNK);
                    // Never read across a column-chunk boundary: bytes past
                    // it may belong to a bbox-pruned row group that must not
                    // be downloaded.
                    let end = self.reader.shared.clamp_to_chunk(self.pos, want_end);
                    self.buf = self
                        .reader
                        .fetch(self.pos..end)
                        .map_err(std::io::Error::other)?;
                    self.buf_offset = 0;
                    self.pos = end;
                }
            }
            let n = out.len().min(self.buf.len() - self.buf_offset);
            out[..n].copy_from_slice(&self.buf[self.buf_offset..self.buf_offset + n]);
            self.buf_offset += n;
            Ok(n)
        }
    }

    #[cfg(test)]
    mod staging_tunables_tests {
        //! #290 (minimum scope): the `TYLERTOO_STAGING_*` resolver. All tests
        //! inject the lookup closure — the process environment is never
        //! touched, so these are safe under parallel test execution.

        use super::staging_tunables::{
            resolve, StagingTunables, COALESCE_MAX, COALESCE_VAR, CONCURRENCY_MAX, CONCURRENCY_VAR,
            MEM_BUDGET_VAR,
        };
        use super::{STAGE_MAX_CONCURRENCY, STAGE_MEM_BUDGET};

        /// Lookup over a static `(name, value)` table.
        fn env(vars: &'static [(&'static str, &'static str)]) -> impl Fn(&str) -> Option<String> {
            move |name| {
                vars.iter()
                    .find(|(n, _)| *n == name)
                    .map(|(_, v)| v.to_string())
            }
        }

        #[test]
        fn unset_vars_keep_the_hardcoded_defaults_with_no_warnings() {
            let (t, warnings) = resolve(env(&[]));
            assert_eq!(t, StagingTunables::default());
            assert_eq!(t.max_concurrency, STAGE_MAX_CONCURRENCY);
            assert_eq!(t.mem_budget, STAGE_MEM_BUDGET);
            assert!(warnings.is_empty(), "defaults must not warn: {warnings:?}");
        }

        #[test]
        fn valid_overrides_are_honored() {
            let (t, warnings) = resolve(env(&[
                (CONCURRENCY_VAR, "16"),
                (MEM_BUDGET_VAR, "67108864"),
            ]));
            assert_eq!(t.max_concurrency, 16);
            assert_eq!(t.mem_budget, 64 * 1024 * 1024);
            assert!(
                warnings.is_empty(),
                "valid values must not warn: {warnings:?}"
            );
        }

        #[test]
        fn surrounding_whitespace_is_tolerated() {
            let (t, warnings) = resolve(env(&[(CONCURRENCY_VAR, " 4\n")]));
            assert_eq!(t.max_concurrency, 4);
            assert!(warnings.is_empty(), "{warnings:?}");
        }

        #[test]
        fn unparsable_values_warn_once_naming_the_var_and_keep_the_default() {
            for bad in ["", "eight", "-3", "1.5", "8MB"] {
                let (t, warnings) = resolve(env(&[]).into_overlay(CONCURRENCY_VAR, bad));
                assert_eq!(
                    t.max_concurrency, STAGE_MAX_CONCURRENCY,
                    "bad value {bad:?} must fall back to the default"
                );
                assert_eq!(warnings.len(), 1, "exactly one warning for {bad:?}");
                assert!(
                    warnings[0].contains(CONCURRENCY_VAR),
                    "warning must name the variable: {}",
                    warnings[0]
                );
            }
        }

        #[test]
        fn values_that_overflow_the_target_type_clamp_to_the_maximum() {
            // A string of digits too large for usize/u64 is out of range,
            // not malformed: the documented behaviour is "clamps to the
            // bound", and reporting "is not a non-negative integer" about
            // "99999999999999999999" would be plainly wrong.
            let (t, warnings) = resolve(env(&[(CONCURRENCY_VAR, "99999999999999999999")]));
            assert_eq!(t.max_concurrency, CONCURRENCY_MAX);
            assert_eq!(warnings.len(), 1, "{warnings:?}");
            assert!(
                warnings[0].contains("above the maximum"),
                "overflow must read as out-of-range, not unparsable: {}",
                warnings[0]
            );

            let (t, warnings) = resolve(env(&[(MEM_BUDGET_VAR, "10000000000000000000000")]));
            assert_eq!(t.mem_budget, u64::MAX);
            assert_eq!(warnings.len(), 1, "{warnings:?}");
            assert!(warnings[0].contains("above the maximum"), "{}", warnings[0]);
        }

        #[test]
        fn a_negative_or_malformed_value_still_falls_back_to_the_default() {
            // The clamp above must not swallow genuinely malformed input:
            // "-3" is not a non-negative integer, so it keeps the default
            // rather than clamping to the minimum.
            for bad in ["-3", "+", "1e3", "0x10"] {
                let (t, warnings) = resolve(env(&[]).into_overlay(CONCURRENCY_VAR, bad));
                assert_eq!(
                    t.max_concurrency, STAGE_MAX_CONCURRENCY,
                    "{bad:?} must fall back to the default"
                );
                assert!(
                    warnings[0].contains("not a non-negative integer"),
                    "{bad:?}: {}",
                    warnings[0]
                );
            }
        }

        /// Overlay helper: `base` plus one `(name, value)` pair.
        trait Overlay: Fn(&str) -> Option<String> + Sized {
            fn into_overlay(
                self,
                name: &'static str,
                value: &'static str,
            ) -> impl Fn(&str) -> Option<String> {
                move |n: &str| {
                    if n == name {
                        Some(value.to_string())
                    } else {
                        self(n)
                    }
                }
            }
        }
        impl<F: Fn(&str) -> Option<String>> Overlay for F {}

        #[test]
        fn zero_concurrency_is_clamped_to_one_with_a_warning() {
            let (t, warnings) = resolve(env(&[(CONCURRENCY_VAR, "0")]));
            assert_eq!(
                t.max_concurrency, 1,
                "0 concurrency is pathological; clamp to 1"
            );
            assert_eq!(warnings.len(), 1);
            assert!(warnings[0].contains(CONCURRENCY_VAR), "{}", warnings[0]);
        }

        #[test]
        fn absurd_concurrency_is_clamped_to_the_ceiling_with_a_warning() {
            let (t, warnings) = resolve(env(&[(CONCURRENCY_VAR, "100000")]));
            assert_eq!(t.max_concurrency, 128);
            assert_eq!(warnings.len(), 1);
            assert!(warnings[0].contains(CONCURRENCY_VAR), "{}", warnings[0]);
        }

        #[test]
        fn tiny_mem_budget_is_clamped_to_the_floor_with_a_warning() {
            for bad in ["0", "1", "1048575"] {
                let (t, warnings) = resolve(env(&[]).into_overlay(MEM_BUDGET_VAR, bad));
                assert_eq!(
                    t.mem_budget,
                    1024 * 1024,
                    "budget {bad:?} must clamp to the 1 MiB floor"
                );
                assert_eq!(warnings.len(), 1, "exactly one warning for {bad:?}");
                assert!(warnings[0].contains(MEM_BUDGET_VAR), "{}", warnings[0]);
            }
        }

        #[test]
        fn unparsable_mem_budget_warns_and_keeps_the_default() {
            let (t, warnings) = resolve(env(&[(MEM_BUDGET_VAR, "lots")]));
            assert_eq!(t.mem_budget, STAGE_MEM_BUDGET);
            assert_eq!(warnings.len(), 1);
            assert!(warnings[0].contains(MEM_BUDGET_VAR), "{}", warnings[0]);
        }

        #[test]
        fn one_bad_value_does_not_poison_the_other_knob() {
            let (t, warnings) = resolve(env(&[
                (CONCURRENCY_VAR, "junk"),
                (MEM_BUDGET_VAR, "2097152"),
            ]));
            assert_eq!(t.max_concurrency, STAGE_MAX_CONCURRENCY);
            assert_eq!(
                t.mem_budget,
                2 * 1024 * 1024,
                "valid budget must survive a bad concurrency"
            );
            assert_eq!(warnings.len(), 1);
            assert!(warnings[0].contains(CONCURRENCY_VAR), "{}", warnings[0]);
        }

        #[test]
        fn coalesce_window_defaults_to_off() {
            let (t, warnings) = resolve(env(&[]));
            assert_eq!(t.coalesce_window, 0, "default is one request per row group");
            assert!(warnings.is_empty(), "{warnings:?}");
        }

        #[test]
        fn coalesce_window_override_is_honored_and_clamped() {
            let (t, warnings) = resolve(env(&[(COALESCE_VAR, "67108864")]));
            assert_eq!(t.coalesce_window, 64 * 1024 * 1024);
            assert!(warnings.is_empty(), "{warnings:?}");

            // Budget raised past the ceiling so only the ceiling clamps.
            let (t, warnings) = resolve(env(&[
                (COALESCE_VAR, "99999999999"),
                (MEM_BUDGET_VAR, "4294967296"),
            ]));
            assert_eq!(t.coalesce_window, COALESCE_MAX);
            assert_eq!(warnings.len(), 1);
            assert!(warnings[0].contains(COALESCE_VAR), "{}", warnings[0]);

            let (t, warnings) = resolve(env(&[(COALESCE_VAR, "big")]));
            assert_eq!(t.coalesce_window, 0);
            assert_eq!(warnings.len(), 1);
            assert!(warnings[0].contains(COALESCE_VAR), "{}", warnings[0]);
        }

        #[test]
        fn coalesce_window_is_clamped_to_the_memory_budget() {
            // 512 MiB window over the default 256 MiB budget: a merged span is
            // held whole, so it must not outgrow the budget.
            let (t, warnings) = resolve(env(&[(COALESCE_VAR, "536870912")]));
            assert_eq!(t.coalesce_window, STAGE_MEM_BUDGET);
            assert_eq!(warnings.len(), 1, "{warnings:?}");
            assert!(warnings[0].contains(COALESCE_VAR), "{}", warnings[0]);
            assert!(warnings[0].contains(MEM_BUDGET_VAR), "{}", warnings[0]);

            let (t, warnings) = resolve(env(&[
                (COALESCE_VAR, "8388608"),
                (MEM_BUDGET_VAR, "4194304"),
            ]));
            assert_eq!(t.coalesce_window, 4 * 1024 * 1024);
            assert_eq!(warnings.len(), 1, "{warnings:?}");
        }

        #[test]
        fn a_window_equal_to_the_memory_budget_is_not_clamped() {
            let (t, warnings) = resolve(env(&[
                (COALESCE_VAR, "4194304"),
                (MEM_BUDGET_VAR, "4194304"),
            ]));
            assert_eq!(t.coalesce_window, 4 * 1024 * 1024);
            assert!(warnings.is_empty(), "{warnings:?}");
        }
    }

    #[cfg(test)]
    mod coalesce_tests {
        //! #290 dimension 2: merge adjacent selected row-group spans into one
        //! request up to a window, never across a pruned row group.

        use super::staging_tunables::StagingTunables;
        use super::{coalesce_spans, Piece, StagedSpan};
        use crate::input::InputSource;
        use std::ops::Range;

        /// A span over `range` whose chunks are two halves of it.
        fn span(range: Range<u64>) -> StagedSpan {
            let mid = range.start + (range.end - range.start) / 2;
            StagedSpan {
                chunks: vec![
                    Piece::whole(range.start, (mid - range.start) as usize),
                    Piece::whole(mid, (range.end - mid) as usize),
                ],
                seams: vec![0],
                span: range,
            }
        }

        fn spans(out: &[StagedSpan]) -> Vec<Range<u64>> {
            out.iter().map(|s| s.span.clone()).collect()
        }

        #[test]
        fn window_zero_keeps_one_request_per_row_group() {
            let plan = vec![span(4..104), span(104..204), span(204..304)];
            let out = coalesce_spans(plan, &[], 0);
            assert_eq!(spans(&out), vec![4..104, 104..204, 204..304]);
        }

        #[test]
        fn adjacent_spans_merge_up_to_the_window() {
            let plan = vec![
                span(4..104),
                span(104..204),
                span(204..304),
                span(304..404),
                span(404..504),
            ];
            // 200 B window: pairs merge, the fifth stays alone.
            let out = coalesce_spans(plan, &[], 200);
            assert_eq!(spans(&out), vec![4..204, 204..404, 404..504]);
            // Every chunk survives the merge, in file order.
            assert_eq!(out[0].chunks.len(), 4);
            assert_eq!(out[0].chunks[0], Piece::whole(4, 50));
            assert_eq!(out[0].chunks[3], Piece::whole(154, 50));
        }

        #[test]
        fn a_large_window_merges_everything_contiguous() {
            let plan = vec![span(4..104), span(104..204), span(204..304)];
            let out = coalesce_spans(plan, &[], u64::MAX);
            assert_eq!(spans(&out), vec![4..304]);
            assert_eq!(out[0].chunks.len(), 6);
        }

        #[test]
        fn never_bridges_a_pruned_row_group() {
            // Row group 104..204 was pruned: its bytes must never be fetched
            // (#219/#210), however large the window.
            let plan = vec![span(4..104), span(204..304), span(304..404)];
            let pruned = 104..204;
            let out = coalesce_spans(plan, std::slice::from_ref(&pruned), u64::MAX);
            assert_eq!(spans(&out), vec![4..104, 204..404]);
        }

        #[test]
        fn a_wide_early_blocked_span_still_blocks_a_later_gap() {
            // Crafted interleaving: the blocked span with the nearest start
            // (60..70) ends before the gap 104..204, but an earlier-starting
            // one (50..150) reaches into it. The lookup must use the running
            // max end, not just the nearest start.
            let plan = vec![span(4..104), span(204..304), span(304..404)];
            let blocked = [60..70, 50..150];
            let out = coalesce_spans(plan, &blocked, u64::MAX);
            assert_eq!(spans(&out), vec![4..104, 204..404]);
        }

        #[test]
        fn a_blocked_span_starting_where_the_gap_ends_does_not_block_it() {
            // Crafted footer: pruned 204..250 shares bytes with selected
            // 204..304. The gap 104..204 is half-open, so the pruned span
            // does not reach into it, and its bytes are fetched for the
            // selected group anyway.
            let plan = vec![span(4..104), span(204..304)];
            let out = coalesce_spans(plan, std::slice::from_ref(&(204..250)), u64::MAX);
            assert_eq!(spans(&out), vec![4..304]);
        }

        #[test]
        fn out_of_order_input_is_merged_in_file_order() {
            let plan = vec![span(204..304), span(4..104), span(104..204)];
            let out = coalesce_spans(plan, &[], u64::MAX);
            assert_eq!(spans(&out), vec![4..304]);
            let starts: Vec<u64> = out[0].chunks.iter().map(|c| c.chunk_start).collect();
            assert!(starts.windows(2).all(|w| w[0] < w[1]), "{starts:?}");
        }

        #[test]
        fn an_oversized_span_stays_a_single_request() {
            let plan = vec![span(4..504), span(504..554), span(554..604)];
            let out = coalesce_spans(plan, &[], 100);
            assert_eq!(spans(&out), vec![4..504, 504..604]);
        }

        #[test]
        fn a_gap_between_selected_spans_is_bridged_only_within_the_window() {
            // Unowned bytes (no row group) between two selected spans, e.g.
            // padding: bridging them is safe, but they count toward the window.
            let plan = vec![span(4..104), span(120..220)];
            assert_eq!(spans(&coalesce_spans(plan, &[], 216)), vec![4..220]);
            let plan = vec![span(4..104), span(120..220)];
            assert_eq!(
                spans(&coalesce_spans(plan, &[], 215)),
                vec![4..104, 120..220]
            );
        }

        /// `groups` row groups of `rows` rows each.
        #[cfg(test)]
        fn multi_rg_parquet(rows: usize, groups: usize) -> Vec<u8> {
            use arrow_array::{Int64Array, RecordBatch};
            use std::sync::Arc;
            use tylertoo_io::test_support::WriterProperties;

            let props = WriterProperties::builder()
                .set_max_row_group_row_count(Some(rows))
                .build();
            let values: Vec<i64> = (0..(rows * groups) as i64).collect();
            let batch =
                RecordBatch::try_from_iter([("v", Arc::new(Int64Array::from(values)) as _)])
                    .unwrap();
            let mut buf = Vec::new();
            let mut w = tylertoo_io::test_support::ArrowWriter::try_new(
                &mut buf,
                batch.schema(),
                Some(props),
            )
            .unwrap();
            w.write(&batch).unwrap();
            w.close().unwrap();
            buf
        }

        #[test]
        fn replaced_object_is_rejected_by_direct_and_staged_reads() {
            use object_store::{memory::InMemory, path::Path, ObjectStoreExt};
            use std::sync::Arc;
            for staged in [false, true] {
                let store = Arc::new(InMemory::new());
                let location = Path::from("versioned.parquet");
                let original = multi_rg_parquet(10, 2);
                super::runtime()
                    .block_on(store.put(&location, original.clone().into()))
                    .unwrap();
                let source = super::RemoteSource::from_store(
                    store.clone(),
                    location.clone(),
                    "memory://versioned.parquet".into(),
                )
                .unwrap();
                source.load_footer().unwrap();
                // Keep the footer and physical layout identical; only the store's
                // object version changes between HEAD/footer and the data GET.
                super::runtime()
                    .block_on(store.put(&location, original.into()))
                    .unwrap();
                let err = if staged {
                    source
                        .stage_row_groups_with(None, &tunables(0))
                        .unwrap_err()
                        .to_string()
                } else {
                    source.reader().fetch(4..12).unwrap_err().to_string()
                };
                assert!(
                    err.contains("Precondition") || err.contains("precondition"),
                    "{err}"
                );
            }
        }

        fn tunables(window: u64) -> StagingTunables {
            StagingTunables {
                coalesce_window: window,
                ..StagingTunables::default()
            }
        }

        /// Stage through the seam; return (requests, ranges) the staging added.
        fn stage(
            source: &InputSource,
            selected: Option<&[usize]>,
            window: u64,
        ) -> (u64, Vec<Range<u64>>) {
            let InputSource::Remote(r) = source else {
                unreachable!()
            };
            let _ = source.open().unwrap(); // footer first, so it is not counted
            let before = source.fetch_stats().unwrap().requests;
            let ranges_before = source.fetched_ranges().unwrap().len();
            r.stage_row_groups_with(selected, &tunables(window))
                .unwrap();
            let after = source.fetch_stats().unwrap().requests;
            let ranges = source.fetched_ranges().unwrap()[ranges_before..].to_vec();
            (after - before, ranges)
        }

        #[test]
        fn a_large_window_stages_every_row_group_in_one_request() {
            let bytes = multi_rg_parquet(1000, 5);
            let source = crate::input::test_memory_source(bytes, "w.parquet");
            let (requests, _) = stage(&source, None, u64::MAX);
            assert_eq!(requests, 1, "5 contiguous row groups, one window");

            // The passes then read entirely from the spill: no more requests,
            // and every value comes back.
            let before = source.fetch_stats().unwrap().requests;
            let reader = source.open().unwrap().build().unwrap();
            let mut sum = 0i64;
            for batch in reader {
                let batch = batch.unwrap();
                let col = batch
                    .column(0)
                    .as_any()
                    .downcast_ref::<arrow_array::Int64Array>()
                    .unwrap();
                sum += col.iter().flatten().sum::<i64>();
            }
            assert_eq!(sum, (0..5000i64).sum::<i64>());
            assert_eq!(
                source.fetch_stats().unwrap().requests,
                before,
                "staged chunks must serve the read without the network"
            );
        }

        #[test]
        fn window_zero_keeps_one_request_per_row_group_end_to_end() {
            let bytes = multi_rg_parquet(1000, 5);
            let source = crate::input::test_memory_source(bytes, "w0.parquet");
            let (requests, _) = stage(&source, None, 0);
            assert_eq!(requests, 5);
        }

        /// One row group holding one uncompressed, non-dictionary 2.4 MB
        /// chunk: `(file, values, chunk start, chunk length)`.
        fn one_big_chunk_parquet() -> (Vec<u8>, Vec<i64>, u64, u64) {
            use arrow_array::{Int64Array, RecordBatch};
            use std::sync::Arc;
            use tylertoo_io::test_support::WriterProperties;

            let n = 300_000i64;
            let values: Vec<i64> = (0..n)
                .map(|i| i.wrapping_mul(0x5851_F42D_4C95_7F2D))
                .collect();
            let batch = RecordBatch::try_from_iter([(
                "v",
                Arc::new(Int64Array::from(values.clone())) as _,
            )])
            .unwrap();
            let props = WriterProperties::builder()
                .set_dictionary_enabled(false)
                .set_max_row_group_row_count(Some(n as usize))
                .build();
            let mut bytes = Vec::new();
            let mut w = tylertoo_io::test_support::ArrowWriter::try_new(
                &mut bytes,
                batch.schema(),
                Some(props),
            )
            .unwrap();
            w.write(&batch).unwrap();
            w.close().unwrap();
            let md =
                tylertoo_io::read_parquet_metadata(&bytes::Bytes::from(bytes.clone())).unwrap();
            let (chunk_start, chunk_len) = md.row_group(0).column(0).byte_range();
            (bytes, values, chunk_start, chunk_len)
        }

        /// Every value of column 0, read through `source`.
        fn read_values(source: &InputSource) -> Vec<i64> {
            let reader = source.open().unwrap().build().unwrap();
            let mut got = Vec::new();
            for batch in reader {
                let batch = batch.unwrap();
                let col = batch
                    .column(0)
                    .as_any()
                    .downcast_ref::<arrow_array::Int64Array>()
                    .unwrap();
                got.extend(col.values().iter().copied());
            }
            got
        }

        /// #727 §1: a chunk larger than the request cap (here the 1 MiB
        /// budget floor) is fetched as sub-range requests whose pieces
        /// reassemble into one spill slot, and the read is served from it.
        #[test]
        fn an_oversized_chunk_is_fetched_in_pieces_and_reassembled() {
            let (bytes, values, _, chunk_len) = one_big_chunk_parquet();
            let budget = 1024 * 1024u64;
            assert!(
                chunk_len > 2 * budget,
                "fixture chunk {chunk_len} B too small"
            );

            let source = crate::input::test_memory_source(bytes, "big.parquet");
            let InputSource::Remote(r) = &source else {
                unreachable!()
            };
            let _ = source.open().unwrap();
            let before = source.fetch_stats().unwrap().requests;
            let tunables = StagingTunables {
                mem_budget: budget,
                ..StagingTunables::default()
            };
            r.stage_row_groups_with(None, &tunables).unwrap();
            let requests = source.fetch_stats().unwrap().requests - before;
            assert_eq!(
                requests,
                chunk_len.div_ceil(budget),
                "one request per 1 MiB piece"
            );

            let before = source.fetch_stats().unwrap().requests;
            assert_eq!(
                read_values(&source),
                values,
                "pieces reassemble into the exact chunk"
            );
            assert_eq!(
                source.fetch_stats().unwrap().requests,
                before,
                "the reassembled chunk is served from the spill"
            );
        }

        /// A second staging of a partly staged chunk fetches all of its
        /// pieces again; a piece that already landed must not count as the
        /// one still missing. Here the first piece fails (twice, so the retry
        /// fails too) in two stagings in a row: the chunk must stay out of
        /// the spill, so the read fetches it rather than serving a hole, and
        /// a third staging that lands every piece completes it.
        #[test]
        fn restaging_a_partial_chunk_never_publishes_it_incomplete() {
            use crate::input::probe_store::ProbeStore;

            let (bytes, values, chunk_start, chunk_len) = one_big_chunk_parquet();
            let budget = 1024 * 1024u64;
            assert!(chunk_len > 2 * budget, "need at least three pieces");
            let store = ProbeStore::new(&[("p.parquet", bytes)], std::time::Duration::ZERO);
            let source = store.source("p.parquet");
            let InputSource::Remote(r) = &source else {
                unreachable!()
            };
            let _ = source.open().unwrap();
            let tunables = StagingTunables {
                mem_budget: budget,
                ..StagingTunables::default()
            };
            for _ in 0..2 {
                store.fail_next_gets_at("p.parquet", chunk_start, 2);
                r.stage_row_groups_with(None, &tunables).unwrap();
            }
            assert_eq!(store.failed(), 4, "the first piece failed in both stagings");
            assert_eq!(
                read_values(&source),
                values,
                "a chunk missing its first piece is fetched, not served from the spill"
            );

            let fresh = store.source("p.parquet");
            let InputSource::Remote(r) = &fresh else {
                unreachable!()
            };
            let _ = fresh.open().unwrap();
            for _ in 0..2 {
                store.fail_next_gets_at("p.parquet", chunk_start, 2);
                r.stage_row_groups_with(None, &tunables).unwrap();
            }
            r.stage_row_groups_with(None, &tunables).unwrap();
            let before = fresh.fetch_stats().unwrap().requests;
            assert_eq!(read_values(&fresh), values);
            assert_eq!(
                fresh.fetch_stats().unwrap().requests,
                before,
                "once every piece has landed the chunk is served from the spill"
            );
        }

        #[test]
        fn a_large_window_never_fetches_a_pruned_row_group() {
            let bytes = multi_rg_parquet(1000, 5);
            let md =
                tylertoo_io::read_parquet_metadata(&bytes::Bytes::from(bytes.clone())).unwrap();
            let pruned = md.row_group(2);
            let lo = pruned
                .columns()
                .iter()
                .map(|c| c.byte_range().0)
                .min()
                .unwrap();
            let hi = pruned
                .columns()
                .iter()
                .map(|c| c.byte_range().0 + c.byte_range().1)
                .max()
                .unwrap();

            let source = crate::input::test_memory_source(bytes, "wp.parquet");
            let (requests, ranges) = stage(&source, Some(&[0, 1, 3, 4]), u64::MAX);
            assert_eq!(requests, 2, "0+1 and 3+4, split at the pruned group");
            for r in ranges {
                assert!(
                    r.end <= lo || r.start >= hi,
                    "range {r:?} overlaps pruned row group {lo}..{hi}"
                );
            }
        }
    }

    #[cfg(test)]
    mod client_override_tests {
        //! #290 dimension 4: `TYLERTOO_HTTP_<KEY>` → `object_store` client option.

        use super::{client_overrides, overrides_log_line};
        use object_store::ClientConfigKey;

        fn vars(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
            pairs
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect()
        }

        #[test]
        fn no_vars_means_no_overrides() {
            let (o, w) = client_overrides(vars(&[("PATH", "/bin"), ("AWS_REGION", "x")]));
            assert!(o.is_empty() && w.is_empty(), "{o:?} {w:?}");
        }

        #[test]
        fn known_keys_map_to_client_config_keys() {
            let (o, w) = client_overrides(vars(&[
                ("TYLERTOO_HTTP_HTTP2_ONLY", "true"),
                ("TYLERTOO_HTTP_POOL_MAX_IDLE_PER_HOST", "4"),
            ]));
            assert!(w.is_empty(), "{w:?}");
            assert!(o.contains(&(ClientConfigKey::Http2Only, "true".to_string())));
            assert!(o.contains(&(ClientConfigKey::PoolMaxIdlePerHost, "4".to_string())));
        }

        #[test]
        fn key_suffix_is_case_insensitive() {
            let (o, w) = client_overrides(vars(&[("TYLERTOO_HTTP_http1_only", "true")]));
            assert!(w.is_empty(), "{w:?}");
            assert_eq!(o, vec![(ClientConfigKey::Http1Only, "true".to_string())]);
        }

        #[test]
        fn unknown_keys_warn_naming_the_variable_and_are_skipped() {
            let (o, w) = client_overrides(vars(&[("TYLERTOO_HTTP_WARP_SPEED", "9")]));
            assert!(o.is_empty(), "{o:?}");
            assert_eq!(w.len(), 1);
            assert!(w[0].contains("TYLERTOO_HTTP_WARP_SPEED"), "{}", w[0]);
        }

        #[test]
        fn a_bad_proxy_url_warning_does_not_echo_credentials() {
            let (o, w) = client_overrides(vars(&[(
                "TYLERTOO_HTTP_PROXY_URL",
                "http://user:hunter2@[::1:3128",
            )]));
            assert!(o.is_empty(), "{o:?}");
            assert_eq!(w.len(), 1, "{w:?}");
            assert!(w[0].contains("TYLERTOO_HTTP_PROXY_URL"), "{}", w[0]);
            assert!(!w[0].contains("hunter2"), "{}", w[0]);
        }

        #[test]
        fn malformed_values_warn_naming_the_variable_and_are_skipped() {
            let (o, w) = client_overrides(vars(&[
                ("TYLERTOO_HTTP_TIMEOUT", "soon"),
                ("TYLERTOO_HTTP_HTTP2_ONLY", "perhaps"),
                ("TYLERTOO_HTTP_CONNECT_TIMEOUT", "10s"),
            ]));
            assert_eq!(
                o,
                vec![(ClientConfigKey::ConnectTimeout, "10s".to_string())]
            );
            assert_eq!(w.len(), 2, "{w:?}");
            assert!(
                w.iter().any(|m| m.contains("TYLERTOO_HTTP_TIMEOUT")),
                "{w:?}"
            );
            assert!(
                w.iter().any(|m| m.contains("TYLERTOO_HTTP_HTTP2_ONLY")),
                "{w:?}"
            );
        }

        #[test]
        fn a_bad_value_warning_echoes_the_value_unless_redacted() {
            // Only PROXY_URL is withheld; any other bad value is shown so the
            // user can see what they typed.
            let (_, w) = client_overrides(vars(&[("TYLERTOO_HTTP_TIMEOUT", "soon")]));
            assert_eq!(w.len(), 1, "{w:?}");
            assert!(w[0].contains("TYLERTOO_HTTP_TIMEOUT=soon"), "{}", w[0]);
        }

        #[test]
        fn output_is_sorted_so_the_log_line_is_stable() {
            let (o, _) = client_overrides(vars(&[
                ("TYLERTOO_HTTP_TIMEOUT", "60s"),
                ("TYLERTOO_HTTP_CONNECT_TIMEOUT", "10s"),
            ]));
            let keys: Vec<String> = o.iter().map(|(k, _)| k.as_ref().to_string()).collect();
            assert_eq!(keys, vec!["connect_timeout", "timeout"]);
        }

        #[test]
        fn no_overrides_means_no_log_line() {
            assert_eq!(overrides_log_line(&[]), None);
        }

        #[test]
        fn log_line_names_each_override_and_redacts_the_proxy_url() {
            let line = overrides_log_line(&[
                (
                    ClientConfigKey::ProxyUrl,
                    "http://user:hunter2@proxy:3128".to_string(),
                ),
                (ClientConfigKey::Timeout, "60s".to_string()),
            ])
            .expect("overrides are in force");
            assert!(line.contains("TYLERTOO_HTTP_*"), "{line}");
            assert!(line.contains("proxy_url=<redacted>"), "{line}");
            assert!(line.contains("timeout=60s"), "{line}");
            assert!(!line.contains("hunter2"), "{line}");
        }
    }

    #[cfg(test)]
    mod process_env_tests {
        //! The readers of the real process environment
        //! ([`staging_tunables::effective`], [`effective_client_overrides`])
        //! and the store each scheme resolves to. An environment test re-runs
        //! itself in a child process with its variables set, so a test that
        //! changes the environment (#804) never touches this process's.

        use super::staging_tunables::{self, COALESCE_VAR, CONCURRENCY_VAR};
        use super::{effective_client_overrides, store_and_location};
        use object_store::ClientConfigKey;

        fn run_in_child(test: &str, vars: &[(&str, &str)]) -> bool {
            crate::test_env::run_in_child(module_path!(), test, vars)
        }

        #[test]
        fn live_staging_concurrency_is_logged_for_each_operation() {
            if !run_in_child("live_staging_concurrency_is_logged_for_each_operation", &[]) {
                return;
            }
            struct Capture;
            static LINES: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
            impl log::Log for Capture {
                fn enabled(&self, _: &log::Metadata<'_>) -> bool {
                    true
                }
                fn log(&self, record: &log::Record<'_>) {
                    LINES.lock().unwrap().push(record.args().to_string());
                }
                fn flush(&self) {}
            }
            log::set_logger(&Capture).unwrap();
            log::set_max_level(log::LevelFilter::Info);
            let (mut tunables, _) = staging_tunables::resolve(|_| None);
            tunables.overridden = true;
            staging_tunables::log_live_concurrency(&tunables, 2, 4096);
            staging_tunables::log_live_concurrency(&tunables, 3, 8192);
            let lines = LINES.lock().unwrap();
            assert_eq!(
                lines.len(),
                2,
                "each operation must report its own live concurrency"
            );
            assert!(lines[0].contains("live concurrency 2"));
            assert!(lines[1].contains("live concurrency 3"));
        }

        #[test]
        fn effective_staging_tunables_read_the_environment() {
            if !run_in_child(
                "effective_staging_tunables_read_the_environment",
                &[(CONCURRENCY_VAR, "3"), (COALESCE_VAR, "4096")],
            ) {
                return;
            }
            let t = staging_tunables::effective();
            assert_eq!(t.max_concurrency, 3);
            assert_eq!(t.coalesce_window, 4096);
            assert!(t.overridden);
        }

        #[test]
        fn effective_client_overrides_read_the_environment() {
            if !run_in_child(
                "effective_client_overrides_read_the_environment",
                &[("TYLERTOO_HTTP_TIMEOUT", "7s")],
            ) {
                return;
            }
            assert!(
                effective_client_overrides()
                    .contains(&(ClientConfigKey::Timeout, "7s".to_string())),
                "{:?}",
                effective_client_overrides()
            );
        }

        /// #804: a long-lived process (Python) that changes a staging
        /// override between conversions gets the new value, not the first.
        #[test]
        fn effective_staging_tunables_follow_environment_changes() {
            if !run_in_child(
                "effective_staging_tunables_follow_environment_changes",
                &[(CONCURRENCY_VAR, "3")],
            ) {
                return;
            }
            assert_eq!(staging_tunables::effective().max_concurrency, 3);
            std::env::set_var(CONCURRENCY_VAR, "5");
            assert_eq!(staging_tunables::effective().max_concurrency, 5);
            std::env::remove_var(CONCURRENCY_VAR);
            let t = staging_tunables::effective();
            assert_eq!(
                t.max_concurrency,
                staging_tunables::StagingTunables::default().max_concurrency
            );
            assert!(!t.overridden);
        }

        /// #804: the client overrides are re-read too.
        #[test]
        fn effective_client_overrides_follow_environment_changes() {
            if !run_in_child(
                "effective_client_overrides_follow_environment_changes",
                &[("TYLERTOO_HTTP_TIMEOUT", "7s")],
            ) {
                return;
            }
            assert_eq!(
                effective_client_overrides(),
                vec![(ClientConfigKey::Timeout, "7s".to_string())]
            );
            std::env::set_var("TYLERTOO_HTTP_TIMEOUT", "9s");
            assert_eq!(
                effective_client_overrides(),
                vec![(ClientConfigKey::Timeout, "9s".to_string())]
            );
        }

        /// #804: a cached store is reused while the environment that built it
        /// is unchanged, and rebuilt once a client option, region or
        /// credential changes.
        #[test]
        fn cached_stores_are_rebuilt_when_their_environment_changes() {
            if !run_in_child(
                "cached_stores_are_rebuilt_when_their_environment_changes",
                &[
                    ("TYLERTOO_HTTP_TIMEOUT", "7s"),
                    ("AWS_REGION", "us-east-1"),
                    ("AWS_ACCESS_KEY_ID", "AKIA804"),
                    ("AWS_SECRET_ACCESS_KEY", "secret804"),
                    ("AWS_EC2_METADATA_DISABLED", "true"),
                ],
            ) {
                return;
            }
            let store = |url: &str| store_and_location(url).expect(url).0;
            // GCS's `from_env` also reads this unprefixed credential file.
            std::env::set_var("SERVICE_ACCOUNT", "/sa804.json");
            assert!(super::store_env()
                .iter()
                .any(|(k, _)| k == "SERVICE_ACCOUNT"));
            std::env::remove_var("SERVICE_ACCOUNT");
            // A signed URL's store is never cached, but its origin's
            // connection pool is, and must follow the client options too.
            let signed = || store("https://pool804.test/a.parquet?sig=x");
            signed();
            signed();
            assert_eq!(super::shared_http_clients_for("https://pool804.test"), 1);
            std::env::set_var("TYLERTOO_HTTP_TIMEOUT", "8s");
            signed();
            assert_eq!(super::shared_http_clients_for("https://pool804.test"), 2);
            for (url, var, value) in [
                (
                    "http://env804.test/a.parquet",
                    "TYLERTOO_HTTP_TIMEOUT",
                    "9s",
                ),
                ("s3://bucket804/a.parquet", "AWS_REGION", "eu-west-1"),
                ("s3://bucket804/a.parquet", "AWS_ACCESS_KEY_ID", "AKIA805"),
            ] {
                let first = store(url);
                assert!(std::sync::Arc::ptr_eq(&first, &store(url)), "{url}: reused");
                std::env::set_var(var, value);
                assert!(
                    !std::sync::Arc::ptr_eq(&first, &store(url)),
                    "{url}: {var} changed, so the store must be rebuilt"
                );
            }
        }

        #[test]
        fn gs_urls_resolve_to_a_store() {
            // Building the store does no I/O: credentials resolve on the
            // first request.
            let (_, location) = store_and_location("gs://some-bucket/dir/part.parquet")
                .expect("gs:// builds a GCS store");
            assert_eq!(location.as_ref(), "dir/part.parquet");
        }

        /// #820: a signed https URL on an S3 or Azure host is a plain web
        /// URL (its query is the credential), not a bucket to sign for.
        #[test]
        fn signed_cloud_https_urls_resolve_to_the_http_store() {
            for (url, key) in [
                (
                    "https://b.s3.us-east-1.amazonaws.com/dir/a.parquet?X-Amz-Signature=x",
                    "dir/a.parquet",
                ),
                (
                    "https://acct.blob.core.windows.net/c/dir/a.parquet?sp=r&sig=x",
                    "c/dir/a.parquet",
                ),
            ] {
                let (store, location) = store_and_location(url).expect(url);
                assert!(store.to_string().starts_with("HttpStore"), "{url}: {store}");
                assert_eq!(location.as_ref(), key, "{url}");
            }
            // Each signed URL gets its own store, but one origin's share a
            // connection pool: a client each held a socket per input, and a
            // manifest of 1,500 signed URLs ran out of file descriptors.
            for n in 0..3 {
                store_and_location(&format!("https://pool820.test/{n}.parquet?sig=x{n}"))
                    .expect("signed http URL");
            }
            assert_eq!(super::shared_http_clients_for("https://pool820.test"), 1);
            // An unsigned query keeps the cloud store and its credentials
            // (Azure's is not built in, so it stays refused).
            let err = store_and_location("https://acct.blob.core.windows.net/c/a.parquet?x-id=1")
                .expect_err("an unsigned Azure URL is not read over plain http");
            assert!(
                matches!(err, super::InputError::UnsupportedScheme { .. }),
                "{err}"
            );
        }
    }

    #[cfg(test)]
    mod spill_dir_tests {
        use super::*;

        /// #272: a configured spill directory is where the spill file is
        /// created. The file is anonymous (unlinked on creation), so the
        /// dir is observed through behavior: with a valid dir the put/get
        /// roundtrip works end to end.
        #[test]
        fn disk_spill_writes_into_configured_dir() {
            let dir = tempfile::tempdir().unwrap();
            let mut spill = DiskSpill {
                dir: Some(dir.path().to_path_buf()),
                ..DiskSpill::default()
            };
            spill.put(0, &Bytes::from_static(b"hello spill"));
            assert_eq!(
                spill.get(0).as_deref(),
                Some(&b"hello spill"[..]),
                "spill roundtrip through the configured dir"
            );
        }

        /// #272 counterpart: a nonexistent configured dir makes file
        /// creation fail, which disables the spill (best-effort, #219) —
        /// proof the configured dir, not $TMPDIR, is what `put` uses.
        #[test]
        fn disk_spill_nonexistent_dir_disables_spill() {
            let mut spill = DiskSpill {
                dir: Some(std::path::PathBuf::from(
                    "/nonexistent/tylertoo-spill-dir-272",
                )),
                ..DiskSpill::default()
            };
            spill.put(0, &Bytes::from_static(b"hello spill"));
            assert!(
                spill.get(0).is_none(),
                "create failure must disable the spill"
            );
        }

        /// #273: a RAM-backed spill directory produces a warning naming the
        /// directory and pointing at `--spill-dir`. `/dev/shm` is tmpfs on
        /// essentially every Linux system.
        #[cfg(target_os = "linux")]
        #[test]
        fn ram_backed_dir_warns_naming_dir_and_flag() {
            let shm = std::path::Path::new("/dev/shm");
            if !shm.exists() {
                eprintln!("skipping ram_backed_dir_warns: /dev/shm absent");
                return;
            }
            let msg = ram_backed_spill_warning(shm)
                .expect("/dev/shm must produce a RAM-backed spill warning");
            assert!(msg.contains("/dev/shm"), "names the directory: {msg}");
            assert!(msg.contains("--spill-dir"), "suggests --spill-dir: {msg}");
            assert!(
                msg.contains("RAM-backed"),
                "explains the RAM-backed hazard: {msg}"
            );
        }

        /// #273 counterpart: a real-disk directory is not flagged, so the
        /// spill path stays silent and functional.
        #[test]
        fn real_disk_dir_does_not_warn() {
            let dir = tempfile::tempdir().unwrap();
            // Best-effort: on a machine whose $TMPDIR is tmpfs this could be
            // Some(_); guard on the detection result to stay non-flaky.
            if crate::fs_probe::is_ram_backed(dir.path()) == Some(true) {
                eprintln!("skipping real_disk_dir_does_not_warn: tempdir is tmpfs");
                return;
            }
            assert!(
                ram_backed_spill_warning(dir.path()).is_none(),
                "a non-RAM-backed dir must not warn"
            );
        }
    }

    #[cfg(test)]
    mod hint_tests {
        use super::*;

        fn signature_shaped_error() -> object_store::Error {
            object_store::Error::Generic {
                store: "S3",
                source: "Client error with status 403 Forbidden: \
                         <Code>InvalidAccessKeyId</Code>"
                    .into(),
            }
        }

        /// PR-C: a signature/authorization-style failure against a custom
        /// S3-compatible endpoint appends the `AWS_SKIP_SIGNATURE` hint in
        /// the error text (string-level; the error types are unchanged).
        #[test]
        fn signature_error_on_custom_endpoint_appends_skip_signature_hint() {
            let msg = store_error_with_hint("s3://b/k.parquet", signature_shaped_error(), true)
                .to_string();
            assert!(
                msg.contains("AWS_SKIP_SIGNATURE=true"),
                "hint appended: {msg}"
            );
            assert!(msg.contains("s3://b/k.parquet"), "keeps the URL: {msg}");
            assert!(msg.contains("403"), "keeps the original error: {msg}");
        }

        /// Without a custom endpoint the error is untouched (the hint is
        /// specific to S3-compatible endpoints like anonymous data hosts).
        #[test]
        fn signature_error_without_custom_endpoint_is_unchanged() {
            let msg = store_error_with_hint("s3://b/k.parquet", signature_shaped_error(), false)
                .to_string();
            assert!(!msg.contains("AWS_SKIP_SIGNATURE"), "no hint: {msg}");
            assert!(msg.contains("403"), "original error preserved: {msg}");
        }

        /// A non-signature failure (e.g. object not found) never grows the
        /// hint, custom endpoint or not.
        #[test]
        fn non_signature_error_never_hints() {
            let not_found = object_store::Error::NotFound {
                path: "k.parquet".to_string(),
                source: "no such key".into(),
            };
            let msg = store_error_with_hint("s3://b/k.parquet", not_found, true).to_string();
            assert!(!msg.contains("AWS_SKIP_SIGNATURE"), "no hint: {msg}");
        }
    }
}

/// Test-only: an [`InputSource`] over an in-memory object store seeded with
/// `bytes` — the seam remote tests (here and in `overview::convert`) inject
/// data through without touching the network.
#[cfg(all(test, feature = "remote"))]
pub(crate) fn test_memory_source(bytes: Vec<u8>, name: &str) -> InputSource {
    use object_store::memory::InMemory;
    use object_store::path::Path as ObjectPath;
    use object_store::ObjectStoreExt;
    use std::sync::Arc;

    let store = Arc::new(InMemory::new());
    let location = ObjectPath::from(name);
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(store.put(&location, bytes.into())).unwrap();
    InputSource::Remote(
        remote::RemoteSource::from_store(store, location, format!("memory://{name}")).unwrap(),
    )
}

/// Test-only object store for the staging counters (#788 track R: #727,
/// #544): an in-memory store whose range GETs each take `delay`, that records
/// the most GETs it ever had in flight at once, and that fails the next N
/// GETs of a chosen object on demand (the stand-in for one request hitting
/// the client timeout).
#[cfg(all(test, feature = "remote"))]
pub(crate) mod probe_store {
    use std::fmt;
    use std::ops::Range;
    use std::sync::{Arc, Mutex, PoisonError};
    use std::time::Duration;

    use async_trait::async_trait;
    use bytes::Bytes;
    use futures_util::stream::BoxStream;
    use object_store::memory::InMemory;
    use object_store::path::Path;
    use object_store::throttle::{ThrottleConfig, ThrottledStore};
    use object_store::{
        CopyOptions, GetOptions, GetResult, ListResult, MultipartUpload, ObjectMeta, ObjectStore,
        ObjectStoreExt, PutMultipartOptions, PutOptions, PutPayload, PutResult, Result,
    };

    use super::{remote::RemoteSource, InputSource};

    #[derive(Debug, Default)]
    struct Counters {
        in_flight: usize,
        max_in_flight: usize,
        /// `(object, range start, remaining)`: fail this many more GETs of
        /// `object` (only those of a range starting at `range start`, when
        /// set).
        fail: Vec<(Path, Option<u64>, usize)>,
        failed: usize,
    }

    /// See the module docs.
    #[derive(Debug)]
    pub(crate) struct ProbeStore {
        inner: ThrottledStore<InMemory>,
        counters: Mutex<Counters>,
    }

    impl fmt::Display for ProbeStore {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(f, "ProbeStore")
        }
    }

    impl ProbeStore {
        /// A store holding `objects` (`(name, bytes)`), each GET taking `delay`.
        pub(crate) fn new(objects: &[(&str, Vec<u8>)], delay: Duration) -> Arc<Self> {
            let mem = InMemory::new();
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            for (name, bytes) in objects {
                rt.block_on(mem.put(&Path::from(*name), bytes.clone().into()))
                    .unwrap();
            }
            let config = ThrottleConfig {
                wait_get_per_call: delay,
                ..ThrottleConfig::default()
            };
            Arc::new(Self {
                inner: ThrottledStore::new(mem, config),
                counters: Mutex::default(),
            })
        }

        /// A remote [`InputSource`] over object `name` of this store.
        pub(crate) fn source(self: &Arc<Self>, name: &str) -> InputSource {
            InputSource::Remote(
                RemoteSource::from_store(
                    Arc::clone(self) as Arc<dyn ObjectStore>,
                    Path::from(name),
                    format!("memory://{name}"),
                )
                .unwrap(),
            )
        }

        fn counters(&self) -> std::sync::MutexGuard<'_, Counters> {
            self.counters.lock().unwrap_or_else(PoisonError::into_inner)
        }

        /// Fail the next `n` GETs of object `name`.
        pub(crate) fn fail_next_gets(&self, name: &str, n: usize) {
            self.counters().fail.push((Path::from(name), None, n));
        }

        /// Fail the next `n` GETs of object `name` whose range starts at
        /// `start`: one chosen request, whatever order the rest land in.
        pub(crate) fn fail_next_gets_at(&self, name: &str, start: u64, n: usize) {
            self.counters()
                .fail
                .push((Path::from(name), Some(start), n));
        }

        /// The most GETs ever in flight at once, then reset it to zero.
        pub(crate) fn take_max_in_flight(&self) -> usize {
            std::mem::take(&mut self.counters().max_in_flight)
        }

        /// How many GETs were failed on purpose.
        pub(crate) fn failed(&self) -> usize {
            self.counters().failed
        }
    }

    #[async_trait]
    impl ObjectStore for ProbeStore {
        async fn put_opts(
            &self,
            location: &Path,
            payload: PutPayload,
            opts: PutOptions,
        ) -> Result<PutResult> {
            self.inner.put_opts(location, payload, opts).await
        }

        async fn put_multipart_opts(
            &self,
            location: &Path,
            opts: PutMultipartOptions,
        ) -> Result<Box<dyn MultipartUpload>> {
            self.inner.put_multipart_opts(location, opts).await
        }

        async fn get_opts(&self, location: &Path, options: GetOptions) -> Result<GetResult> {
            let start = match &options.range {
                Some(object_store::GetRange::Bounded(r)) => Some(r.start),
                _ => None,
            };
            let fail = {
                let mut c = self.counters();
                let hit = c
                    .fail
                    .iter_mut()
                    .find(|(p, at, n)| {
                        p == location && *n > 0 && at.is_none_or(|a| Some(a) == start)
                    })
                    .map(|(_, _, n)| *n -= 1)
                    .is_some();
                c.failed += usize::from(hit);
                c.in_flight += 1;
                c.max_in_flight = c.max_in_flight.max(c.in_flight);
                hit
            };
            let out = if fail {
                Err(object_store::Error::Generic {
                    store: "ProbeStore",
                    source: "injected failure (stands in for a request timeout)".into(),
                })
            } else {
                self.inner.get_opts(location, options).await
            };
            self.counters().in_flight -= 1;
            out
        }

        async fn get_ranges(&self, location: &Path, ranges: &[Range<u64>]) -> Result<Vec<Bytes>> {
            self.inner.get_ranges(location, ranges).await
        }

        fn delete_stream(
            &self,
            locations: BoxStream<'static, Result<Path>>,
        ) -> BoxStream<'static, Result<Path>> {
            self.inner.delete_stream(locations)
        }

        fn list(&self, prefix: Option<&Path>) -> BoxStream<'static, Result<ObjectMeta>> {
            self.inner.list(prefix)
        }

        async fn list_with_delimiter(&self, prefix: Option<&Path>) -> Result<ListResult> {
            self.inner.list_with_delimiter(prefix).await
        }

        async fn copy_opts(&self, from: &Path, to: &Path, options: CopyOptions) -> Result<()> {
            self.inner.copy_opts(from, to, options).await
        }
    }
}

/// Fuzz hook (#633): read `bytes` as a remote GeoParquet object, through the
/// same [`remote::RemoteSource`] a `s3://`/`gs://`/`https://` input uses, with
/// an in-memory object store standing in for the network.
///
/// Covers the ranged footer fetch and its chunk-range checks (#430, #586),
/// row-group staging, and a full read of every row group through the
/// readahead-clamped reader. Returns the rows read. Only the `fuzz/` crate
/// calls this; the `fuzzing` and `remote` features are never both on in a
/// normal build.
#[cfg(all(feature = "fuzzing", feature = "remote"))]
#[doc(hidden)]
pub fn fuzz_remote_footer(bytes: &[u8]) -> Result<usize, InputError> {
    use object_store::memory::InMemory;
    use object_store::path::Path as ObjectPath;
    use object_store::ObjectStoreExt;
    use std::sync::Arc;

    #[expect(
        clippy::disallowed_types,
        reason = "#779: runtime, client and per-input caches; never diagnostic suppression"
    )]
    static RT: std::sync::OnceLock<tokio::runtime::Runtime> = std::sync::OnceLock::new();
    let rt = RT.get_or_init(|| {
        tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("tokio runtime for the fuzz hook")
    });
    let store = Arc::new(InMemory::new());
    let location = ObjectPath::from("fuzz.parquet");
    rt.block_on(store.put(&location, bytes.to_vec().into()))
        .expect("an in-memory put cannot fail");
    let source = InputSource::Remote(remote::RemoteSource::from_store(
        store,
        location,
        "memory://fuzz.parquet".to_string(),
    )?);
    source.stage_row_groups(None)?;
    let mut rows = 0;
    for batch in source.open()?.with_batch_rows(256).build()? {
        rows += batch?.num_rows();
    }
    source.release_read_cache();
    Ok(rows)
}

/// Test-only: a multi-partition [`crate::input_set::ConvertSource`] over ONE
/// in-memory object store — `objects` are `(basename, bytes)` pairs placed
/// under a `set/` prefix and resolved through the REAL prefix-listing path
/// (filtering, key sort, shared store instance, sizes from the listing).
/// Also returns the per-part [`InputSource`] handles: clones share the fetch
/// counters, so tests can assert per-part fetched ranges after a convert.
#[cfg(all(test, feature = "remote"))]
pub(crate) fn test_memory_multi_source(
    objects: Vec<(&str, Vec<u8>)>,
) -> (crate::input_set::ConvertSource, Vec<InputSource>) {
    use crate::input_set::{ConvertSource, MultiSource};
    use object_store::memory::InMemory;
    use object_store::path::Path as ObjectPath;
    use object_store::{ObjectStore, ObjectStoreExt};
    use std::sync::Arc;

    let store = Arc::new(InMemory::new());
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    for (name, bytes) in objects {
        rt.block_on(store.put(&ObjectPath::from(format!("set/{name}")), bytes.into()))
            .unwrap();
    }
    let store: Arc<dyn ObjectStore> = store;
    let listed =
        remote::list_parquet_under_prefix(&store, &ObjectPath::from("set"), "memory://set/")
            .unwrap();
    let parts: Vec<InputSource> = listed
        .into_iter()
        .map(|p| {
            InputSource::Remote(remote::RemoteSource::from_store_meta(
                Arc::clone(&store),
                format!("memory://{}", p.location),
                p,
            ))
        })
        .collect();
    let source = if parts.len() == 1 {
        ConvertSource::single(parts[0].clone())
    } else {
        ConvertSource::Multi(
            MultiSource::from_sources("memory://set/".to_string(), parts.clone()).unwrap(),
        )
    };
    (source, parts)
}

/// Test-only: [`test_memory_source`] with an explicit chunk-cache floor, so a
/// small fixture whose row group exceeds `cap_base` exercises the eviction /
/// re-fetch path at unit-test scale (issue #261 regression coverage).
#[cfg(all(test, feature = "remote"))]
pub(crate) fn test_memory_source_with_cap(
    bytes: Vec<u8>,
    name: &str,
    cap_base: u64,
) -> InputSource {
    use object_store::memory::InMemory;
    use object_store::path::Path as ObjectPath;
    use object_store::ObjectStoreExt;
    use std::sync::Arc;

    let store = Arc::new(InMemory::new());
    let location = ObjectPath::from(name);
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(store.put(&location, bytes.into())).unwrap();
    InputSource::Remote(
        remote::RemoteSource::from_store_with_cap_base(
            store,
            location,
            format!("memory://{name}"),
            cap_base,
        )
        .unwrap(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// #876: a local input reads positionally, so readers on several
    /// threads sharing one handle each read their own bytes. Parquet's
    /// `File` reader seeks the offset every clone of the handle shares.
    #[test]
    fn local_reads_from_several_threads_through_one_handle_get_their_own_bytes() {
        use std::io::Read as _;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bytes.bin");
        let data: Vec<u8> = (0..1u32 << 20)
            .map(|i| (i.wrapping_mul(2_654_435_761) >> 13) as u8)
            .collect();
        std::fs::write(&path, &data).unwrap();
        let reader = InputReader::Local(File::open(&path).unwrap());
        std::thread::scope(|s| {
            for t in 0..8u64 {
                let (reader, data) = (&reader, &data);
                s.spawn(move || {
                    for i in 0..2_000u64 {
                        let at = (t * 7_919 + i * 104_729) % (data.len() as u64 - 4_096);
                        let len = 1 + (i as usize * 37) % 4_096;
                        let want = &data[at as usize..at as usize + len];
                        assert_eq!(&reader.get_bytes(at, len).unwrap()[..], want);
                        let mut got = vec![0; len];
                        reader.get_read(at).unwrap().read_exact(&mut got).unwrap();
                        assert_eq!(got, want);
                    }
                });
            }
        });
    }

    /// #876: a local input truncated after its footer was checked (another
    /// process rewrote it) reads short: an EOF error naming the shortfall,
    /// never zero-filled bytes.
    #[test]
    fn a_local_read_past_a_truncated_end_is_an_eof_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bytes.bin");
        std::fs::write(&path, vec![7u8; 4_096]).unwrap();
        let reader = InputReader::Local(File::open(&path).unwrap());
        assert_eq!(&reader.get_bytes(4_000, 96).unwrap()[..], &[7u8; 96][..]);
        File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_len(4_050)
            .unwrap();
        let err = reader.get_bytes(4_000, 96).unwrap_err().to_string();
        assert!(
            err.contains("Expected to read 96 bytes, read only 50"),
            "{err}"
        );
    }

    /// #820: a URL's query (a presigned or SAS signature) never reaches a
    /// displayed or persisted copy of the input; a local path keeps its `?`.
    #[test]
    fn redact_query_hides_a_url_query_only() {
        let cases = [
            (
                "https://h/o.parquet?X-Amz-Signature=abc&X-Amz-Date=1#frag",
                "https://h/o.parquet?<redacted>#frag",
            ),
            ("https://h/o.parquet#a?b", "https://h/o.parquet#a?b"),
            ("s3://b/k.parquet", "s3://b/k.parquet"),
            ("data/file?.parquet", "data/file?.parquet"),
            (
                "https://bob:pw@h/o.parquet",
                "https://<redacted>@h/o.parquet",
            ),
            (
                "s3://key:se@cr@b/k?a#f@x",
                "s3://<redacted>@b/k?<redacted:TAG>#f@x",
            ),
            // Not a valid URL: the password's own `/`, `?` or `#` ends the host.
            ("http://bob:p/w@h/o", "http://<redacted>@h/o"),
            ("http://bob:p?w@h:80/o", "http://<redacted>@h:80/o"),
            (
                "http://bob:p#w@h/o?sig=1",
                "http://<redacted>@h/o?<redacted:TAG>",
            ),
            // An `@` in a path, or a query, is no password.
            ("http://h:80/a@b?", "http://h:80/a@b?<redacted>"),
            ("http://[::1]:80/a@b", "http://[::1]:80/a@b"),
            // Behind a prefix, and after another URL.
            (
                "0-3:h4:https://h/o?X-Amz-Signature=s",
                "0-3:h4:https://h/o?<redacted>",
            ),
            ("zz=https://b:p@h/o", "zz=https://<redacted>@h/o"),
            ("0-5://b:p@h/o", "0-5://<redacted>@h/o"),
            (
                "https://h/s3://b:p@h/o#gs://b:p@h/o?",
                "https://h/s3://<redacted>@h/o#gs://<redacted>@h/o?<redacted>",
            ),
        ];
        for (input, shown) in cases {
            let tag = shown.contains("TAG");
            let found = redact_query(input);
            let found = match found.split_once("<redacted:").filter(|_| tag) {
                Some((start, end)) => format!("{start}<redacted:TAG{}", &end[8..]),
                None => found.into_owned(),
            };
            assert_eq!(found, shown, "{input}");
        }
    }

    #[test]
    fn redact_query_borrows_repeated_url_paths_without_secrets() {
        let input = "https://host/path/".repeat(256);
        assert!(
            matches!(redact_query(&input), std::borrow::Cow::Borrowed(value) if value == input)
        );
    }

    /// #820: the redacted form is also the input's identity in saved plans,
    /// so a re-signed URL for the same object keeps it, while a query that
    /// selects another object changes it, without showing any value.
    #[test]
    fn redact_query_keeps_identity_across_re_signing_only() {
        let s3 = |sig: &str, date: &str| {
            redact_query(&format!(
                "https://b.s3.amazonaws.com/k.parquet?x-id=GetObject&X-Amz-Date={date}\
                 &X-Amz-Signature={sig}&X-Amz-Credential=AKIA%2F{date}"
            ))
            .into_owned()
        };
        assert_eq!(s3("aaa", "20261110"), s3("bbb", "20261111"));
        let sas = |sig: &str, se: &str| {
            redact_query(&format!(
                "https://a.blob.core.windows.net/c/k?sp=r&se={se}&sv=2022-11-02&sig={sig}"
            ))
            .into_owned()
        };
        assert_eq!(sas("aaa", "2026-11-11"), sas("bbb", "2026-12-01"));
        let pick = |q: &str| redact_query(&format!("https://h/download?{q}")).into_owned();
        assert_ne!(pick("file=a&sv=1&sig=x"), pick("file=b&sv=1&sig=x"));
        assert_eq!(pick("file=a&sv=1&sig=x"), pick("sv=1&sig=y&file=a"));
        // Order can select: some endpoints take the last of a repeated key.
        assert_ne!(pick("file=a&file=b"), pick("file=b&file=a"));
        // A signing field's name means nothing without its signature.
        assert_ne!(pick("st=2025"), pick("st=2026"));
        assert_ne!(pick("st=2025&sig=x"), pick("st=2026&sig=x"));
        assert_ne!(pick("X-Amz-Date=1"), pick("X-Amz-Date=2"));
        for shown in [s3("aaa", "1"), sas("aaa", "1"), pick("file=a&sig=x")] {
            assert!(!shown.contains("aaa") && !shown.contains("file"), "{shown}");
        }
    }

    /// #820: an unsupported or remote-disabled URL is named without its query.
    #[test]
    fn scheme_errors_redact_the_query() {
        let err = InputSource::from_str_input("ftp://h/o.parquet?sig=SECRET").unwrap_err();
        assert!(!err.to_string().contains("SECRET"), "{err}");
    }

    #[test]
    fn local_path_is_local() {
        let s = InputSource::from_path(Path::new("/tmp/foo.parquet")).unwrap();
        assert!(!s.is_remote());
        assert!(s.fetch_stats().is_none());
    }

    #[test]
    fn relative_path_is_local() {
        let s = InputSource::from_str_input("data/foo.parquet").unwrap();
        assert!(!s.is_remote());
    }

    #[test]
    fn file_url_maps_to_local() {
        let s = InputSource::from_str_input("file:///tmp/foo.parquet").unwrap();
        match s {
            InputSource::Local(p) => assert_eq!(p, PathBuf::from("/tmp/foo.parquet")),
            #[cfg(feature = "remote")]
            InputSource::Remote(_) => panic!("file:// must be local"),
        }
    }

    #[test]
    fn unsupported_scheme_is_a_helpful_error() {
        let err = InputSource::from_str_input("ftp://example.com/foo.parquet").unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("ftp"), "message names the scheme: {msg}");
        assert!(msg.contains("s3://"), "message lists alternatives: {msg}");
    }

    /// #452: the error for a missing input says which file.
    #[test]
    fn opening_a_missing_file_names_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("missing.parquet");
        let err = InputSource::from_path(&path).unwrap().open().unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains(&path.display().to_string()),
            "names the path: {msg}"
        );
        assert!(msg.contains("No such file"), "keeps the OS reason: {msg}");
    }

    /// #452: a corrupt footer read "parquet error: Parquet error: Corrupt
    /// footer", with no file name and the prefix said twice.
    #[test]
    fn a_corrupt_footer_names_the_file_without_stutter() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("corrupt.parquet");
        std::fs::write(&path, b"not a parquet file at all, just text").unwrap();
        let err = InputSource::from_path(&path).unwrap().open().unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains(&path.display().to_string()),
            "names the path: {msg}"
        );
        assert!(
            msg.contains("Corrupt footer"),
            "keeps parquet's reason: {msg}"
        );
        assert_eq!(
            msg.to_lowercase().matches("parquet error").count(),
            0,
            "no 'parquet error:' prefix, let alone two: {msg}"
        );
    }

    /// #452: a mid-read Parquet error says "parquet error" once.
    #[test]
    fn a_parquet_error_says_so_once() {
        let err = InputError::from(ParquetError::General("bad page".into()));
        assert_eq!(err.to_string(), "parquet error: bad page");
    }

    #[test]
    fn windows_style_drive_is_local() {
        // `C:\...` has a colon but no `://`; must not be parsed as a URL.
        let s = InputSource::from_str_input(r"C:\data\foo.parquet").unwrap();
        assert!(!s.is_remote());
    }

    #[cfg(not(feature = "remote"))]
    #[test]
    fn remote_url_without_feature_is_a_clear_error() {
        let err = InputSource::from_str_input("s3://bucket/key.parquet").unwrap_err();
        assert!(err.to_string().contains("remote"), "err: {err}");
    }

    /// A footer whose row groups declare `sizes` compressed bytes per
    /// column chunk, two `INT64` columns each, and nothing else.
    fn footer_with_chunk_sizes(sizes: &[[i64; 2]]) -> tylertoo_io::ParquetMetaData {
        use std::sync::Arc;
        use tylertoo_io::test_support::{
            ColumnChunkMetaData, FileMetaData, ParquetMetaData, RowGroupMetaData,
        };
        use tylertoo_io::test_support::{SchemaDescriptor, Type};
        use tylertoo_io::PhysicalType;

        let fields = ["a", "b"]
            .map(|n| {
                Arc::new(
                    Type::primitive_type_builder(n, PhysicalType::INT64)
                        .build()
                        .unwrap(),
                )
            })
            .to_vec();
        let schema = Type::group_type_builder("schema")
            .with_fields(fields)
            .build()
            .unwrap();
        let descr = Arc::new(SchemaDescriptor::new(Arc::new(schema)));
        let groups = sizes
            .iter()
            .map(|chunks| {
                let columns = chunks
                    .iter()
                    .enumerate()
                    .map(|(i, &size)| {
                        ColumnChunkMetaData::builder(descr.column(i))
                            .set_total_compressed_size(size)
                            .build()
                            .unwrap()
                    })
                    .collect();
                RowGroupMetaData::builder(descr.clone())
                    .set_num_rows(1)
                    .set_column_metadata(columns)
                    .build()
                    .unwrap()
            })
            .collect();
        let rows = sizes.len() as i64;
        ParquetMetaData::new(FileMetaData::new(2, rows, None, None, descr, None), groups)
    }

    /// #686: a footer is outside data, and its chunk sizes are whatever it
    /// says. parquet-rs's `RowGroupMetaData::compressed_size` sums them
    /// unchecked (a panic in a debug build, a wrap in release), and the
    /// total across row groups overflowed tylertoo's own `u64` sum, which
    /// panics in release too (#432's overflow checks).
    #[test]
    fn selected_compressed_bytes_saturates_on_a_hostile_footer() {
        let md = footer_with_chunk_sizes(&[[i64::MAX, i64::MAX]; 3]);
        assert_eq!(selected_compressed_bytes(&md, None), u64::MAX);
        assert_eq!(selected_compressed_bytes(&md, Some(&[0, 1, 2])), u64::MAX);
        // Negative sizes count as nothing, as before.
        let md = footer_with_chunk_sizes(&[[-5, 7], [3, -1]]);
        assert_eq!(selected_compressed_bytes(&md, None), 10);
    }

    #[cfg(feature = "remote")]
    mod remote_tests {
        use super::super::*;

        use super::super::remote::RemoteSource;
        use super::super::test_memory_source as memory_source;
        use object_store::path::Path as ObjectPath;
        use object_store::{ObjectMeta, ObjectStore};
        use std::sync::Arc;

        /// Minimal single-column parquet bytes for reader plumbing tests.
        fn tiny_parquet() -> Vec<u8> {
            use arrow_array::{Int64Array, RecordBatch};
            use std::sync::Arc as SArc;
            use tylertoo_io::test_support::ArrowWriter;

            let batch = RecordBatch::try_from_iter([(
                "v",
                SArc::new(Int64Array::from(vec![1i64, 2, 3])) as _,
            )])
            .unwrap();
            let mut buf = Vec::new();
            let mut w = ArrowWriter::try_new(&mut buf, batch.schema(), None).unwrap();
            w.write(&batch).unwrap();
            w.close().unwrap();
            buf
        }

        /// #843: a signed input never skips certificate checks; the key is
        /// reported as unsupported (once) like any unmapped override.
        #[test]
        fn signed_client_reports_allow_invalid_certificates_unsupported() {
            let key = object_store::ClientConfigKey::AllowInvalidCertificates;
            assert!(remote::warn_unsupported_once(key));
            assert!(!remote::warn_unsupported_once(key));
        }

        #[test]
        fn signed_http_redirect_does_not_leak_query_in_referer() {
            use std::io::{BufRead, BufReader, Write};
            use std::net::TcpListener;

            // Different host names exercise a cross-host redirect, with both
            // servers bound before the client starts. Close each connection
            // so the tiny servers need not implement keep-alive.
            let target = TcpListener::bind("127.0.0.1:0").unwrap();
            let origin = TcpListener::bind("127.0.0.1:0").unwrap();
            let location = format!(
                "http://localhost:{}/x.parquet",
                target.local_addr().unwrap().port()
            );
            let url = format!(
                "http://{}/x.parquet?X-Amz-Signature=SIG843SECRET",
                origin.local_addr().unwrap()
            );
            let (target_addr, origin_addr) =
                (target.local_addr().unwrap(), origin.local_addr().unwrap());
            #[expect(
                clippy::disallowed_types,
                reason = "#779: test shutdown flag for local servers; not diagnostic state"
            )]
            let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let (tx, rx) = std::sync::mpsc::channel();
            let body = tiny_parquet();
            let target_stop = Arc::clone(&stop);
            let target_thread = std::thread::spawn(move || {
                for stream in target.incoming() {
                    let mut stream = stream.unwrap();
                    if target_stop.load(std::sync::atomic::Ordering::SeqCst) {
                        break;
                    }
                    let mut reader = BufReader::new(stream.try_clone().unwrap());
                    let mut request = String::new();
                    reader.read_line(&mut request).unwrap();
                    let mut referers = Vec::new();
                    let mut range = None;
                    loop {
                        let mut header = String::new();
                        if reader.read_line(&mut header).unwrap() == 0 || header == "\r\n" {
                            break;
                        }
                        let (name, value) = header.split_once(':').unwrap();
                        if name.eq_ignore_ascii_case("referer") {
                            referers.push(value.trim().to_string());
                        }
                        if name.eq_ignore_ascii_case("range") {
                            let (start, end) = value
                                .trim()
                                .strip_prefix("bytes=")
                                .unwrap()
                                .split_once('-')
                                .unwrap();
                            let size = body.len();
                            range = Some(if start.is_empty() {
                                (size.saturating_sub(end.parse().unwrap()), size - 1)
                            } else {
                                (
                                    start.parse().unwrap(),
                                    end.parse().unwrap_or(size - 1).min(size - 1),
                                )
                            });
                        }
                    }
                    tx.send(referers).unwrap();
                    let (status, extra, bytes) = match range {
                        Some((start, end)) => (
                            "206 Partial Content",
                            format!("Content-Range: bytes {start}-{end}/{}\r\n", body.len()),
                            &body[start..=end],
                        ),
                        None => ("200 OK", String::new(), body.as_slice()),
                    };
                    write!(stream, "HTTP/1.1 {status}\r\n{extra}Content-Length: {}\r\nConnection: close\r\n\r\n", bytes.len()).unwrap();
                    if !request.starts_with("HEAD ") {
                        stream.write_all(bytes).unwrap();
                    }
                }
            });
            let origin_stop = Arc::clone(&stop);
            let origin_thread = std::thread::spawn(move || {
                for stream in origin.incoming() {
                    let mut stream = stream.unwrap();
                    if origin_stop.load(std::sync::atomic::Ordering::SeqCst) {
                        break;
                    }
                    let mut reader = BufReader::new(stream.try_clone().unwrap());
                    loop {
                        let mut line = String::new();
                        if reader.read_line(&mut line).unwrap() == 0 || line == "\r\n" {
                            break;
                        }
                    }
                    write!(stream, "HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
                }
            });

            let source = InputSource::from_str_input(&url).unwrap();
            let reader = source.open().unwrap().build().unwrap();
            assert_eq!(reader.map(|b| b.unwrap().num_rows()).sum::<usize>(), 3);
            let requests: Vec<Vec<String>> = rx.try_iter().collect();
            // Stop both servers: set the flag, wake each blocked accept, join.
            stop.store(true, std::sync::atomic::Ordering::SeqCst);
            std::net::TcpStream::connect(target_addr).unwrap();
            std::net::TcpStream::connect(origin_addr).unwrap();
            target_thread.join().unwrap();
            origin_thread.join().unwrap();
            assert!(!requests.is_empty(), "redirect target received no requests");
            assert!(
                requests
                    .iter()
                    .flatten()
                    .all(|r| !r.contains("SIG843SECRET")),
                "redirect leaked the signed query in Referer: {requests:?}"
            );
        }

        #[test]
        fn remote_reader_roundtrips_parquet() {
            let bytes = tiny_parquet();
            let total = bytes.len() as u64;
            let source = memory_source(bytes, "tiny.parquet");
            assert!(source.is_remote());

            let builder = source.open().unwrap();
            let reader = builder.build().unwrap();
            let rows: usize = reader.map(|b| b.unwrap().num_rows()).sum();
            assert_eq!(rows, 3);

            let stats = source.fetch_stats().unwrap();
            assert_eq!(stats.object_size, total);
            assert!(stats.requests >= 2, "footer + data: {stats:?}");
            assert!(stats.bytes_fetched > 0);
            // Every individual range stays within the object (requests may
            // overlap each other: footer suffix then full footer).
            for r in source.fetched_ranges().unwrap() {
                assert!(r.end <= total, "range {r:?} beyond object size {total}");
            }
        }

        /// #817 review: prefetched footers wait for a parse thread holding
        /// their bytes. Fetches that outpace the parse must stop once the
        /// retained tails reach `retain_bytes`, not queue every footer.
        #[test]
        fn prefetched_footers_retain_at_most_the_budget() {
            let parts: Vec<InputSource> = (0..16)
                .map(|i| memory_source(tiny_parquet(), &format!("p{i}.parquet")))
                .collect();
            let tail = |s: &InputSource| match s {
                InputSource::Remote(r) => r.footer_tail_len(),
                InputSource::Local(_) => unreachable!(),
            };
            let bytes = tiny_parquet();
            let footer = u64::from(u32::from_le_bytes(
                bytes[bytes.len() - 8..bytes.len() - 4].try_into().unwrap(),
            )) + 8;
            let retain = 2 * footer;
            let (tx, rx) = std::sync::mpsc::channel::<usize>();
            let mut most = 0;
            std::thread::scope(|scope| {
                let parts = &parts;
                scope.spawn(move || {
                    for i in rx {
                        // A parse slower than the fetches.
                        std::thread::sleep(std::time::Duration::from_millis(20));
                        parts[i].open().unwrap();
                    }
                });
                crate::input::prefetch_footers(parts, parts.len(), retain, |i| {
                    most = most.max(parts.iter().map(tail).sum::<usize>() as u64);
                    tx.send(i).unwrap();
                });
                drop(tx);
            });
            assert!(most > 0, "the footers must be prefetched");
            assert!(
                most <= retain,
                "{most} B of footers retained, budget {retain} B"
            );
        }

        #[test]
        fn footer_is_cached_across_opens() {
            let source = memory_source(tiny_parquet(), "tiny.parquet");
            let _ = source.open().unwrap();
            let after_first = source.fetch_stats().unwrap();
            let _ = source.open().unwrap();
            let after_second = source.fetch_stats().unwrap();
            assert_eq!(
                after_first.requests, after_second.requests,
                "second open must not re-fetch the footer"
            );
        }

        #[test]
        fn sequential_read_matches_object_bytes() {
            use std::io::Read;
            use tylertoo_io::ChunkReader;

            let bytes = tiny_parquet();
            let source = memory_source(bytes.clone(), "tiny.parquet");
            let InputSource::Remote(ref r) = source else {
                unreachable!()
            };
            let reader = InputReader::Remote(r.reader());
            let mut out = Vec::new();
            reader.get_read(4).unwrap().read_to_end(&mut out).unwrap();
            assert_eq!(out, &bytes[4..]);
        }

        /// Anonymous HTTPS against a public object (a GitHub release asset,
        /// which serves range requests): the footer must be readable with a
        /// partial fetch and no credentials. Skipped only outside CI, where
        /// the host cannot be reached at all.
        #[test]
        fn https_public_object_integration() {
            const URL: &str = "https://github.com/geoparquet-io/tylertoo/releases/download/fixtures-v1/fieldmaps-boundaries.parquet";
            if std::env::var_os("CI").is_none() {
                if let Err(e) = std::net::TcpStream::connect("github.com:443") {
                    eprintln!("Skipping: github.com cannot be reached: {e}");
                    return;
                }
            }
            let source = InputSource::from_str_input(URL).unwrap();
            let builder = source.open().unwrap();
            assert!(
                builder
                    .schema()
                    .fields()
                    .iter()
                    .any(|f| f.name() == "geometry"),
                "public GeoParquet fixture has a geometry column"
            );
            let stats = source.fetch_stats().unwrap();
            assert!(stats.bytes_fetched > 0);
            assert!(
                stats.bytes_fetched < stats.object_size,
                "footer open must be a partial fetch: {stats:?}"
            );
        }

        /// A two-column parquet with many small data pages in one row group,
        /// so the arrow reader interleaves the wide column with the narrow one
        /// across batches and touches the wide chunk's pages repeatedly — the
        /// access pattern that made issue #261's oversized geometry chunk
        /// re-fetch per page. Dictionary encoding is off and the strings are
        /// distinct so the wide column stays genuinely wide.
        fn two_column_multipage_parquet(rows: usize) -> Vec<u8> {
            use arrow_array::{Int64Array, RecordBatch, StringArray};
            use std::sync::Arc as SArc;
            use tylertoo_io::test_support::WriterProperties;

            let wide: Vec<String> = (0..rows)
                .map(|i| format!("feature-{i:08}-{:-<48}", i % 7))
                .collect();
            let narrow: Vec<i64> = (0..rows as i64).collect();
            let batch = RecordBatch::try_from_iter([
                ("geo", SArc::new(StringArray::from(wide)) as _),
                ("tag", SArc::new(Int64Array::from(narrow)) as _),
            ])
            .unwrap();
            let props = WriterProperties::builder()
                .set_dictionary_enabled(false)
                .set_data_page_row_count_limit(128)
                .build();
            let mut buf = Vec::new();
            let mut w = tylertoo_io::test_support::ArrowWriter::try_new(
                &mut buf,
                batch.schema(),
                Some(props),
            )
            .unwrap();
            w.write(&batch).unwrap();
            w.close().unwrap();
            buf
        }

        /// #261 regression: when a row group's working set exceeds the chunk cache
        /// floor, a single in-order read must still move ≈ the object's bytes, not
        /// re-fetch the wide column per page.
        #[test]
        fn oversized_row_group_is_not_refetched_per_page() {
            let bytes = two_column_multipage_parquet(4096);
            let object_size = bytes.len() as u64;
            // Floor far below one row group, forcing the eviction path.
            let source = super::super::test_memory_source_with_cap(bytes, "wide.parquet", 64);

            let reader = source.open().unwrap().with_batch_rows(64).build().unwrap();
            let rows: usize = reader.map(|b| b.unwrap().num_rows()).sum();
            assert_eq!(rows, 4096);

            let stats = source.fetch_stats().unwrap();
            assert_eq!(stats.object_size, object_size);
            // One in-order pass moves the object once (plus footer overhead),
            // never a multiple of it. Pre-fix this ratio was many×.
            assert!(
                stats.bytes_fetched <= object_size + object_size / 2,
                "single read re-fetched the input: moved {} bytes for a {}-byte \
                 object ({:.1}×) — oversized chunk evicted mid-read (#261)",
                stats.bytes_fetched,
                object_size,
                stats.bytes_fetched as f64 / object_size as f64,
            );
        }

        /// #219: across multiple passes over a remote input, each byte must move
        /// over the network at most once. With a `cap_base` far below one row group
        /// the in-memory cache cannot bridge passes, so only the spill keeps the
        /// ratio down.
        #[test]
        fn multi_pass_reads_move_object_once() {
            let bytes = multi_row_group_wide_parquet(4096, 3);
            let object_size = bytes.len() as u64;
            let source = super::super::test_memory_source_with_cap(bytes, "spill.parquet", 64);

            // Three full in-order passes, mimicking the converter's assign +
            // coarse-level + finest-streamed-last reads.
            for _ in 0..3 {
                let reader = source.open().unwrap().with_batch_rows(64).build().unwrap();
                let rows: usize = reader.map(|b| b.unwrap().num_rows()).sum();
                assert_eq!(rows, 4096 * 3);
            }

            let stats = source.fetch_stats().unwrap();
            assert_eq!(stats.object_size, object_size);
            // Every column chunk is fetched over the network exactly once; the
            // second and third passes drain from the local spill. Pre-spill,
            // three passes moved ≈3× the object.
            assert!(
                stats.bytes_fetched <= object_size + object_size / 2,
                "three passes moved {} bytes for a {}-byte object ({:.1}×) — the \
                 disk spill must serve re-reads locally (#219)",
                stats.bytes_fetched,
                object_size,
                stats.bytes_fetched as f64 / object_size as f64,
            );

            // No column-chunk range is fetched twice: re-touches hit the spill.
            let fetched = source.fetched_ranges().unwrap();
            let mut seen = std::collections::HashSet::new();
            for r in &fetched {
                assert!(
                    seen.insert((r.start, r.end)),
                    "range {r:?} fetched over the network more than once (#219)"
                );
            }
        }

        /// #272: `set_spill_dir` threads through [`InputSource`] →
        /// `RemoteSource` → `DiskSpill`. Observed through behavior: a
        /// deliberately broken spill dir disables the spill (best-effort,
        /// #219), so multi-pass reads degrade to per-pass network re-fetch —
        /// proof the configured dir, not `$TMPDIR`, is what the spill uses
        /// (with the default dir the same reads stay ≈1×, see
        /// [`multi_pass_reads_move_object_once`]).
        #[test]
        fn spill_dir_reaches_disk_spill_via_source() {
            let bytes = multi_row_group_wide_parquet(4096, 3);
            let object_size = bytes.len() as u64;
            let source = super::super::test_memory_source_with_cap(bytes, "spill-dir.parquet", 64);
            source.set_spill_dir(Some(Path::new("/nonexistent/tylertoo-spill-dir-272")));

            for _ in 0..3 {
                let reader = source.open().unwrap().with_batch_rows(64).build().unwrap();
                let rows: usize = reader.map(|b| b.unwrap().num_rows()).sum();
                assert_eq!(rows, 4096 * 3);
            }

            let stats = source.fetch_stats().unwrap();
            assert!(
                stats.bytes_fetched >= 2 * object_size,
                "spill disabled by the broken dir: three passes must re-fetch \
                 (moved {} bytes for a {}-byte object) — is the configured dir \
                 actually reaching DiskSpill?",
                stats.bytes_fetched,
                object_size,
            );
        }

        /// #272 positive counterpart: with a valid caller-chosen spill dir,
        /// multi-pass reads keep the #219 ≈1× network bound.
        #[test]
        fn valid_spill_dir_keeps_one_pass_bound() {
            let bytes = multi_row_group_wide_parquet(4096, 3);
            let object_size = bytes.len() as u64;
            let source =
                super::super::test_memory_source_with_cap(bytes, "spill-dir-ok.parquet", 64);
            let dir = tempfile::tempdir().unwrap();
            source.set_spill_dir(Some(dir.path()));

            for _ in 0..3 {
                let reader = source.open().unwrap().with_batch_rows(64).build().unwrap();
                let rows: usize = reader.map(|b| b.unwrap().num_rows()).sum();
                assert_eq!(rows, 4096 * 3);
            }

            let stats = source.fetch_stats().unwrap();
            assert!(
                stats.bytes_fetched <= object_size + object_size / 2,
                "three passes moved {} bytes for a {}-byte object ({:.1}×) — the \
                 spill in the configured dir must serve re-reads locally",
                stats.bytes_fetched,
                object_size,
                stats.bytes_fetched as f64 / object_size as f64,
            );
        }

        /// #272: the projected spill size is the Σ compressed bytes of the
        /// selected row groups, straight from the parquet footer. Signature
        /// is file-count-agnostic (metadata + selection → u64) so a
        /// multi-partition source can sum it across parts.
        #[test]
        fn selected_compressed_bytes_sums_selection() {
            let bytes = multi_row_group_wide_parquet(1024, 3);
            let source = memory_source(bytes, "selected-bytes.parquet");
            let builder = source.open().unwrap();
            let md = builder.metadata();
            let per_group: Vec<u64> = md
                .row_groups()
                .iter()
                .map(|rg| rg.compressed_size() as u64)
                .collect();
            assert_eq!(per_group.len(), 3);
            assert!(per_group.iter().all(|b| *b > 0));
            assert_eq!(
                selected_compressed_bytes(md, None),
                per_group.iter().sum::<u64>(),
                "no selection = whole file"
            );
            assert_eq!(
                selected_compressed_bytes(md, Some(&[0, 2])),
                per_group[0] + per_group[2],
                "selection sums only the selected row groups"
            );
            assert_eq!(selected_compressed_bytes(md, Some(&[])), 0);
        }

        /// Like [`two_column_multipage_parquet`] but split into `groups` row
        /// groups, so a full read walks several oversized row groups in
        /// sequence — exercising cross-row-group eviction (the cache must drop
        /// the previous group's chunks, not accumulate them).
        #[cfg(test)]
        fn multi_row_group_wide_parquet(rows_per_group: usize, groups: usize) -> Vec<u8> {
            use arrow_array::{Int64Array, RecordBatch, StringArray};
            use std::sync::Arc as SArc;
            use tylertoo_io::test_support::WriterProperties;

            let props = WriterProperties::builder()
                .set_dictionary_enabled(false)
                .set_data_page_row_count_limit(128)
                .set_max_row_group_row_count(Some(rows_per_group))
                .build();
            let total = rows_per_group * groups;
            let wide: Vec<String> = (0..total)
                .map(|i| format!("feature-{i:08}-{:-<48}", i % 7))
                .collect();
            let narrow: Vec<i64> = (0..total as i64).collect();
            let batch = RecordBatch::try_from_iter([
                ("geo", SArc::new(StringArray::from(wide)) as _),
                ("tag", SArc::new(Int64Array::from(narrow)) as _),
            ])
            .unwrap();
            let mut buf = Vec::new();
            let mut w = tylertoo_io::test_support::ArrowWriter::try_new(
                &mut buf,
                batch.schema(),
                Some(props),
            )
            .unwrap();
            w.write(&batch).unwrap();
            w.close().unwrap();
            buf
        }

        /// #261 benchmark: report the remote-fetch amplification (bytes moved ÷
        /// object size) for a single in-order read of an input whose row groups
        /// each exceed the chunk-cache floor. Shrinking the cache via `cap_base`
        /// reproduces the "row group larger than cache" regime at MB scale —
        /// the same mechanism as fieldmaps-adm4's 1.3 GiB geometry chunks vs the
        /// 256 MiB floor. Run with:
        ///
        /// ```text
        /// cargo test -p tylertoo-core --features remote --lib \
        ///   remote_tests::bench_remote_refetch_ratio -- --ignored --nocapture
        /// ```
        #[test]
        #[ignore = "benchmark: prints the #261 fetch-amplification ratio"]
        fn bench_remote_refetch_ratio() {
            // 3 row groups, each ~1.4 MiB of wide-column pages; floor 256 KiB
            // sits below one row group, so the pre-fix cache thrashed.
            let bytes = multi_row_group_wide_parquet(8192, 3);
            let object_size = bytes.len() as u64;
            let cap_base = 256 * 1024;
            let source =
                super::super::test_memory_source_with_cap(bytes, "bench-wide.parquet", cap_base);

            let reader = source.open().unwrap().with_batch_rows(64).build().unwrap();
            let rows: usize = reader.map(|b| b.unwrap().num_rows()).sum();
            assert_eq!(rows, 8192 * 3);

            let stats = source.fetch_stats().unwrap();
            let ratio = stats.bytes_fetched as f64 / object_size as f64;
            eprintln!(
                "[#261 bench] object={} B  moved={} B  ratio={:.2}×  requests={}  \
                 cap_base={} B  max_rg≈{} B",
                object_size,
                stats.bytes_fetched,
                ratio,
                stats.requests,
                cap_base,
                object_size / 3,
            );
            assert!(
                ratio <= 1.5,
                "single read amplified {ratio:.2}× (expected ≈1× with the \
                 footer-sized cap; a large ratio means #261 regressed)"
            );
        }

        #[test]
        fn out_of_bounds_range_is_an_error() {
            let source = memory_source(tiny_parquet(), "tiny.parquet");
            let InputSource::Remote(ref r) = source else {
                unreachable!()
            };
            let reader = r.reader();
            let size = reader.object_size();
            assert!(reader.get_bytes_range(size - 1, 2).is_err());
        }

        /// Rewrite `bytes`' footer so every column chunk declares
        /// `total_compressed_size = len` (#430 hostile-footer fixture): the
        /// data pages are kept verbatim, only the thrift footer is replaced.
        fn with_hostile_chunk_len(bytes: &[u8], len: i64) -> Vec<u8> {
            with_hostile_chunks(bytes, |b| b.set_total_compressed_size(len))
        }

        /// Rewrite `bytes`' footer so every column chunk declares
        /// `data_page_offset = offset` (and no dictionary page).
        fn with_hostile_chunk_offset(bytes: &[u8], offset: i64) -> Vec<u8> {
            with_hostile_chunks(bytes, |b| {
                b.set_dictionary_page_offset(None)
                    .set_data_page_offset(offset)
            })
        }

        /// Apply `mutate` to every column chunk's metadata builder and
        /// re-serialize the footer behind the original data pages.
        fn with_hostile_chunks(
            bytes: &[u8],
            mutate: impl Fn(
                tylertoo_io::test_support::ColumnChunkMetaDataBuilder,
            ) -> tylertoo_io::test_support::ColumnChunkMetaDataBuilder,
        ) -> Vec<u8> {
            use tylertoo_io::test_support::ParquetMetaDataWriter;

            let md = tylertoo_io::read_parquet_metadata(&Bytes::from(bytes.to_vec())).unwrap();
            let row_groups: Vec<_> = md
                .row_groups()
                .iter()
                .map(|rg| {
                    let cols: Vec<_> = rg
                        .columns()
                        .iter()
                        .map(|c| mutate(c.clone().into_builder()).build().unwrap())
                        .collect();
                    rg.clone()
                        .into_builder()
                        .set_column_metadata(cols)
                        .build()
                        .unwrap()
                })
                .collect();
            let md = Arc::unwrap_or_clone(md)
                .into_builder()
                .set_row_groups(row_groups)
                .build();
            let footer_len =
                u32::from_le_bytes(bytes[bytes.len() - 8..bytes.len() - 4].try_into().unwrap())
                    as usize;
            let data_end = bytes.len() - 8 - footer_len;
            let mut out = bytes[..data_end].to_vec();
            ParquetMetaDataWriter::new(&mut out, &md).finish().unwrap();
            out
        }

        /// #430: a footer whose column chunk range runs past EOF must be a
        /// typed error from open / staging, never a panic (debug overflow)
        /// or a wrapped range (release).
        #[test]
        fn hostile_footer_chunk_past_eof_is_error_not_panic() {
            let good = tiny_parquet();
            // -1: parquet's `byte_range()` asserts on a negative length, so
            // the check must reject it before calling that.
            for len in [good.len() as i64 * 4, i64::MAX, -1] {
                let bytes = with_hostile_chunk_len(&good, len);
                let source = memory_source(bytes, "hostile.parquet");
                let err = match source.open() {
                    Ok(builder) => match builder.build() {
                        Ok(reader) => reader
                            .map(|b| b.map(|_| ()))
                            .collect::<Result<Vec<()>, _>>()
                            .err()
                            .map(InputError::from)
                            .expect("hostile chunk range must not read cleanly"),
                        Err(e) => InputError::from(e),
                    },
                    Err(e) => e,
                };
                let msg = err.to_string();
                assert!(
                    msg.contains("beyond object size") || msg.contains("EOF"),
                    "len={len}: expected an EOF-style error, got: {msg}"
                );
                assert!(
                    source.stage_row_groups(None).is_err(),
                    "len={len}: staging must reject the hostile range"
                );
            }
        }

        /// #430: a negative `data_page_offset` must be a typed error, not
        /// parquet's `byte_range()` assertion panic.
        #[test]
        fn hostile_footer_negative_page_offset_is_error_not_panic() {
            let bytes = with_hostile_chunk_offset(&tiny_parquet(), -1);
            let source = memory_source(bytes, "hostile.parquet");
            let err = source.open().expect_err("negative offset must not open");
            let msg = err.to_string();
            assert!(
                msg.contains("negative") && msg.contains("EOF"),
                "expected a negative-offset EOF error, got: {msg}"
            );
            assert!(source.stage_row_groups(None).is_err());
        }

        /// Object store double that returns `drop` fewer bytes than
        /// requested for any range inside the data region (a truncated
        /// download); footer reads are served intact so the reader gets
        /// as far as slicing column chunks.
        #[derive(Debug)]
        struct TruncatingStore {
            inner: object_store::memory::InMemory,
            data_end: u64,
            drop: usize,
        }

        impl std::fmt::Display for TruncatingStore {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                write!(f, "TruncatingStore({})", self.inner)
            }
        }

        #[async_trait::async_trait]
        impl ObjectStore for TruncatingStore {
            async fn put_opts(
                &self,
                location: &ObjectPath,
                payload: object_store::PutPayload,
                opts: object_store::PutOptions,
            ) -> object_store::Result<object_store::PutResult> {
                self.inner.put_opts(location, payload, opts).await
            }

            async fn put_multipart_opts(
                &self,
                location: &ObjectPath,
                opts: object_store::PutMultipartOptions,
            ) -> object_store::Result<Box<dyn object_store::MultipartUpload>> {
                self.inner.put_multipart_opts(location, opts).await
            }

            async fn get_opts(
                &self,
                location: &ObjectPath,
                options: object_store::GetOptions,
            ) -> object_store::Result<object_store::GetResult> {
                use futures_util::StreamExt;
                let result = self.inner.get_opts(location, options).await?;
                if result.range.start >= self.data_end {
                    return Ok(result);
                }
                let meta = result.meta.clone();
                let attributes = result.attributes.clone();
                let full = result.range.clone();
                let bytes = result.bytes().await?;
                let keep = bytes.len().saturating_sub(self.drop);
                let short = bytes.slice(..keep);
                Ok(object_store::GetResult {
                    payload: object_store::GetResultPayload::Stream(
                        futures_util::stream::once(futures_util::future::ready(Ok(short))).boxed(),
                    ),
                    meta,
                    range: full.start..full.start + keep as u64,
                    attributes,
                    extensions: Default::default(),
                })
            }

            fn delete_stream(
                &self,
                locations: futures_util::stream::BoxStream<
                    'static,
                    object_store::Result<ObjectPath>,
                >,
            ) -> futures_util::stream::BoxStream<'static, object_store::Result<ObjectPath>>
            {
                self.inner.delete_stream(locations)
            }

            fn list(
                &self,
                prefix: Option<&ObjectPath>,
            ) -> futures_util::stream::BoxStream<'static, object_store::Result<ObjectMeta>>
            {
                self.inner.list(prefix)
            }

            async fn list_with_delimiter(
                &self,
                prefix: Option<&ObjectPath>,
            ) -> object_store::Result<object_store::ListResult> {
                self.inner.list_with_delimiter(prefix).await
            }

            async fn copy_opts(
                &self,
                from: &ObjectPath,
                to: &ObjectPath,
                options: object_store::CopyOptions,
            ) -> object_store::Result<()> {
                self.inner.copy_opts(from, to, options).await
            }
        }

        fn truncating_source(bytes: Vec<u8>, drop: usize) -> InputSource {
            use object_store::ObjectStoreExt;

            let footer_len =
                u32::from_le_bytes(bytes[bytes.len() - 8..bytes.len() - 4].try_into().unwrap())
                    as u64;
            let data_end = bytes.len() as u64 - 8 - footer_len;
            let inner = object_store::memory::InMemory::new();
            let location = ObjectPath::from("short.parquet");
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(inner.put(&location, bytes.into())).unwrap();
            let store: Arc<dyn ObjectStore> = Arc::new(TruncatingStore {
                inner,
                data_end,
                drop,
            });
            InputSource::Remote(
                RemoteSource::from_store(store, location, "memory://short.parquet".into()).unwrap(),
            )
        }

        /// #430: a store that returns fewer bytes than requested for a
        /// column chunk (truncated download) must surface as a read error,
        /// not a `Bytes::slice` panic.
        #[test]
        fn truncated_chunk_read_is_error_not_panic() {
            let source = truncating_source(tiny_parquet(), 3);
            let outcome = source.open().and_then(|b| {
                b.build()
                    .map_err(InputError::from)?
                    .map(|batch| batch.map(|_| ()))
                    .collect::<Result<Vec<()>, _>>()
                    .map_err(InputError::from)
            });
            assert!(outcome.is_err(), "short read must be an error");
        }

        /// #430 sequential path: `get_read` inside a truncated chunk must
        /// also fail cleanly.
        #[test]
        fn truncated_chunk_sequential_read_is_error_not_panic() {
            use std::io::Read;
            use tylertoo_io::ChunkReader;

            let bytes = tiny_parquet();
            let source = truncating_source(bytes, 3);
            // Populate the chunk map, then read past what the store returns.
            let builder = source.open().unwrap();
            let (start, len) = builder.metadata().row_group(0).column(0).byte_range();
            let chunk = start..start + len;
            let InputSource::Remote(ref r) = source else {
                unreachable!()
            };
            let reader = InputReader::Remote(r.reader());
            let mut out = Vec::new();
            let res = reader
                .get_read(chunk.end - 1)
                .and_then(|mut rd| rd.read_to_end(&mut out).map_err(ParquetError::from));
            assert!(
                res.is_err(),
                "sequential read past a short chunk must error"
            );
        }

        /// #430: a page read whose declared range exceeds the bytes the
        /// store returned must be an EOF error, not a slice panic.
        #[test]
        fn truncated_chunk_get_bytes_is_eof_error() {
            let source = truncating_source(tiny_parquet(), 3);
            let builder = source.open().unwrap();
            let (start, len) = builder.metadata().row_group(0).column(0).byte_range();
            let InputSource::Remote(ref r) = source else {
                unreachable!()
            };
            let reader = r.reader();
            let err = reader
                .get_bytes_range(start, len as usize)
                .expect_err("short chunk must not be served");
            assert!(
                matches!(err, ParquetError::EOF(_)),
                "expected EOF, got {err:?}"
            );
        }
    }
}
