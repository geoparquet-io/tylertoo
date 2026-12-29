//! A PMTiles archive baked into a GeoParquet file (`geo:pmtiles`).
//!
//! ```text
//! PAR1 | row groups, page indexes (bytes unchanged) | PMTiles v3 archive | footer' | len | PAR1
//! footer' = the original FileMetaData, with one last key_value_metadata entry
//!   geo:pmtiles = {"spec":"0.1.0","offset":<archive start>,"length":<archive bytes>}
//! ```
//!
//! The archive goes where the footer was, so no offset the footer holds
//! moves, and a Parquet reader that follows the footer sees the original
//! GeoParquet. Only `key_value_metadata` is rebuilt; every other footer byte
//! is copied ([`tylertoo_io::FooterKeyValues::rewrite`]), so [`strip`] gives
//! back the original file. PMTiles offsets are relative to the archive's
//! start, so the archive is copied unchanged and read at `offset + n`.
//!
//! This module owns the convention: [`bake`], [`strip`], and `locate_with`,
//! which every PMTiles reader in the crate goes through
//! (`archive_index::FileBytes`).

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::ops::Range;
use std::path::{Path, PathBuf};

use crate::input::redact_path;
use crate::pmtiles_writer::{Header, HEADER_BYTES};

/// The footer key of a baked archive.
pub(crate) const BAKED_KEY: &str = "geo:pmtiles";
/// The version of the `geo:pmtiles` convention this crate writes.
const BAKED_SPEC: &str = "0.1.0";

const MAGIC: &[u8; 4] = b"PAR1";
/// `PAR1` at the start, footer length and `PAR1` at the end.
const TRAILER: u64 = 8;

/// Where a baked archive sits in its GeoParquet file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[non_exhaustive]
pub struct BakedArchive {
    /// The archive's first byte, from the start of the file.
    pub offset: u64,
    /// The archive's size in bytes.
    pub length: u64,
}

/// What [`bake`] or [`strip`] wrote.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[non_exhaustive]
pub struct BakeReport {
    /// The archive baked in ([`bake`]) or removed ([`strip`]).
    pub archive: BakedArchive,
    /// The output file's size in bytes.
    pub output_bytes: u64,
}

/// Why a file could not be baked, stripped, or read as a baked archive.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum BakeError {
    /// A file could not be opened, read or written.
    #[error("{}: {error}", redact_path(path))]
    #[non_exhaustive]
    Io {
        /// The file.
        path: PathBuf,
        /// The I/O error.
        error: io::Error,
    },
    /// The output cannot be written (checked before any input is read).
    #[error(transparent)]
    Output(#[from] crate::atomic_output::OutputNotWritable),
    /// The output is the archive to bake.
    #[error(transparent)]
    Config(#[from] crate::overview::config::ConfigError),
    /// The file is not Parquet: it lacks the `PAR1` magic at either end.
    #[error("{} is not a Parquet file", redact_path(path))]
    #[non_exhaustive]
    NotParquet {
        /// The file.
        path: PathBuf,
    },
    /// The file's footer is malformed.
    #[error("{}: {reason}", redact_path(path))]
    #[non_exhaustive]
    Footer {
        /// The file.
        path: PathBuf,
        /// What is wrong with it.
        reason: String,
    },
    /// The file is Parquet but not GeoParquet: its footer has no `geo` key.
    #[error(
        "{} has no \"geo\" footer metadata, which a baked file needs; rewrite it with gpio",
        redact_path(path)
    )]
    #[non_exhaustive]
    NotGeoParquet {
        /// The file.
        path: PathBuf,
    },
    /// The file already holds a baked archive.
    #[error(
        "{} already holds a baked PMTiles archive; strip it first with `tylertoo bake --strip`",
        redact_path(path)
    )]
    #[non_exhaustive]
    AlreadyBaked {
        /// The file.
        path: PathBuf,
    },
    /// The file holds no baked archive.
    #[error(
        "{} holds no baked PMTiles archive (no \"{BAKED_KEY}\" footer entry)",
        redact_path(path)
    )]
    #[non_exhaustive]
    NotBaked {
        /// The file.
        path: PathBuf,
    },
    /// The `geo:pmtiles` entry does not point at a PMTiles archive inside
    /// the file, as when a tool rewrote the data and copied the footer
    /// metadata.
    #[error(
        "{}: the \"{BAKED_KEY}\" footer entry does not point at a PMTiles archive ({reason}); \
         the file was probably rewritten after it was baked",
        redact_path(path)
    )]
    #[non_exhaustive]
    StaleEntry {
        /// The file.
        path: PathBuf,
        /// What does not hold.
        reason: String,
    },
    /// The archive to bake is not a readable PMTiles v3 archive.
    #[error(transparent)]
    Archive(#[from] crate::Error),
}

impl crate::error::Classify for BakeError {
    /// A file that is not GeoParquet, is baked already or not at all, or
    /// carries a stale entry is the caller's input; a failed read or write
    /// is a failed run.
    fn kind(&self) -> crate::error::ErrorKind {
        use crate::error::ErrorKind;
        match self {
            BakeError::Io { .. } | BakeError::Output(_) => ErrorKind::Runtime,
            BakeError::Archive(e) => e.kind(),
            BakeError::Config(e) => e.kind(),
            _ => ErrorKind::Input,
        }
    }
}

/// A Parquet file's footer: its thrift bytes and where they start.
struct Footer {
    thrift: Vec<u8>,
    start: u64,
}

/// Read the footer of a Parquet file of `len` bytes through `read_at`.
fn read_footer(
    path: &Path,
    len: u64,
    read_at: &mut dyn FnMut(u64, &mut [u8]) -> io::Result<()>,
) -> Result<Footer, BakeError> {
    let io = |error| BakeError::Io {
        path: path.to_path_buf(),
        error,
    };
    let not_parquet = || BakeError::NotParquet {
        path: path.to_path_buf(),
    };
    if len < 4 + TRAILER {
        return Err(not_parquet());
    }
    let mut head = [0u8; 4];
    read_at(0, &mut head).map_err(io)?;
    let mut tail = [0u8; 8];
    read_at(len - TRAILER, &mut tail).map_err(io)?;
    if &head != MAGIC || &tail[4..] != MAGIC {
        return Err(not_parquet());
    }
    let footer_len = u64::from(u32::from_le_bytes([tail[0], tail[1], tail[2], tail[3]]));
    let start = (len - TRAILER)
        .checked_sub(footer_len)
        .filter(|&s| s >= 4)
        .ok_or_else(|| BakeError::Footer {
            path: path.to_path_buf(),
            reason: format!(
                "the trailer declares a {footer_len}-byte footer, past the file's start"
            ),
        })?;
    let mut thrift = vec![0u8; footer_len as usize];
    read_at(start, &mut thrift).map_err(io)?;
    Ok(Footer { thrift, start })
}

fn key_values(
    path: &Path,
    thrift: &[u8],
) -> Result<Option<tylertoo_io::FooterKeyValues>, BakeError> {
    tylertoo_io::footer_key_values(thrift).map_err(|e| BakeError::Footer {
        path: path.to_path_buf(),
        reason: e.to_string(),
    })
}

/// The archive the `geo:pmtiles` entry `value` points at, checked against
/// the file: it ends at the footer and starts with a PMTiles v3 header whose
/// sections fit inside the declared length.
fn check_entry(
    path: &Path,
    value: &[u8],
    footer_start: u64,
    read_at: &mut dyn FnMut(u64, &mut [u8]) -> io::Result<()>,
) -> Result<BakedArchive, BakeError> {
    let stale = |reason: String| BakeError::StaleEntry {
        path: path.to_path_buf(),
        reason,
    };
    let json: serde_json::Value =
        serde_json::from_slice(value).map_err(|e| stale(format!("not JSON: {e}")))?;
    let spec = json
        .get("spec")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default();
    let version = crate::overview::levels::parse_version(spec)
        .ok_or_else(|| stale(format!("\"spec\" {spec:?} is not MAJOR.MINOR.PATCH")))?;
    if version[0] != 0 {
        return Err(BakeError::Footer {
            path: path.to_path_buf(),
            reason: format!(
                "\"{BAKED_KEY}\" version {spec:?} is not supported; this tylertoo reads 0.x"
            ),
        });
    }
    let field = |name: &str| {
        json.get(name)
            .and_then(serde_json::Value::as_u64)
            .ok_or_else(|| stale(format!("no integer \"{name}\"")))
    };
    let (offset, length) = (field("offset")?, field("length")?);
    if offset < 4 || offset.checked_add(length) != Some(footer_start) {
        return Err(stale(format!(
            "bytes {offset}+{length} do not end at the footer at {footer_start}"
        )));
    }
    if length < HEADER_BYTES as u64 {
        return Err(stale(format!(
            "{length} bytes cannot hold a PMTiles header"
        )));
    }
    let mut head = [0u8; HEADER_BYTES];
    read_at(offset, &mut head).map_err(|error| BakeError::Io {
        path: path.to_path_buf(),
        error,
    })?;
    let header = Header::from_bytes(&head).map_err(|e| stale(e.to_string()))?;
    check_sections(&header, length).map_err(stale)?;
    Ok(BakedArchive { offset, length })
}

/// Every section `header` declares ends within the archive's `length` bytes.
fn check_sections(header: &Header, length: u64) -> Result<(), String> {
    let sections = [
        (
            "root directory",
            header.root_dir_offset,
            header.root_dir_length,
        ),
        (
            "metadata",
            header.json_metadata_offset,
            header.json_metadata_length,
        ),
        (
            "leaf directories section",
            header.leaf_dirs_offset,
            header.leaf_dirs_length,
        ),
        (
            "tile data",
            header.tile_data_offset,
            header.tile_data_length,
        ),
    ];
    match sections
        .into_iter()
        .find(|(_, at, len)| at.checked_add(*len).is_none_or(|end| end > length))
    {
        Some((what, ..)) => Err(format!("the archive's {what} runs past its {length} bytes")),
        None => Ok(()),
    }
}

/// Where the baked archive of the Parquet file of `len` bytes read through
/// `read_at` sits: `None` when the footer has no `geo:pmtiles` entry.
pub(crate) fn locate_with(
    path: &Path,
    len: u64,
    read_at: &mut dyn FnMut(u64, &mut [u8]) -> io::Result<()>,
) -> Result<Option<BakedArchive>, BakeError> {
    let footer = read_footer(path, len, read_at)?;
    let Some(kv) = key_values(path, &footer.thrift)? else {
        return Ok(None);
    };
    kv.get(BAKED_KEY)
        .map(|value| check_entry(path, value, footer.start, read_at))
        .transpose()
}

fn open(path: &Path) -> Result<(File, u64), BakeError> {
    let io = |error| BakeError::Io {
        path: path.to_path_buf(),
        error,
    };
    let file = File::open(path).map_err(io)?;
    let len = file.metadata().map_err(io)?.len();
    Ok((file, len))
}

/// A positioned reader over `file`, for [`locate_with`].
fn reader(file: &File) -> impl FnMut(u64, &mut [u8]) -> io::Result<()> + '_ {
    move |offset, buf| {
        let mut f = file;
        f.seek(SeekFrom::Start(offset))?;
        f.read_exact(buf)
    }
}

/// A byte range of an open file, with its path for errors.
type Part<'a> = (&'a File, &'a Path, Range<u64>);

/// Copy `part` to `dst`, the file at `output`.
fn copy_part(
    (mut src, path, range): Part<'_>,
    dst: &mut impl Write,
    output: &Path,
) -> Result<(), BakeError> {
    let io = |error| BakeError::Io {
        path: path.to_path_buf(),
        error,
    };
    let n = range.end - range.start;
    src.seek(SeekFrom::Start(range.start)).map_err(io)?;
    let copied = io::copy(&mut src.take(n), dst).map_err(|error| {
        // The error does not say which side failed: a source that failed
        // fails the next read too.
        let path = if src.read(&mut [0]).is_ok() {
            output
        } else {
            path
        };
        BakeError::Io {
            path: path.to_path_buf(),
            error,
        }
    })?;
    if copied != n {
        return Err(io(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "the file shrank while read",
        )));
    }
    Ok(())
}

/// The permissions of `input` if `output` names that same file.
fn permissions_in_place(input: &File, output: &Path) -> io::Result<Option<std::fs::Permissions>> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let from = input.metadata()?;
        let same = |to: &std::fs::Metadata| (to.dev(), to.ino()) == (from.dev(), from.ino());
        Ok((std::fs::metadata(output).ok().filter(same)).map(|_| from.permissions()))
    }
    #[cfg(not(unix))]
    {
        let _ = (input, output);
        Ok(None)
    }
}

/// Write `data`, then `archive`, then `thrift` and the Parquet trailer, to
/// `output`, atomically.
fn write_output(
    output: &Path,
    data: Part<'_>,
    archive: Option<Part<'_>>,
    thrift: &[u8],
) -> Result<u64, BakeError> {
    let out_io = |error| BakeError::Io {
        path: output.to_path_buf(),
        error,
    };
    let footer_len = u32::try_from(thrift.len()).map_err(|_| BakeError::Footer {
        path: output.to_path_buf(),
        reason: "the rewritten footer exceeds 4 GiB".into(),
    })?;
    let permissions = permissions_in_place(data.0, output).map_err(out_io)?;
    let (file, pending) = crate::atomic_output::create_as(output, permissions).map_err(out_io)?;
    let mut w = io::BufWriter::with_capacity(1 << 20, file);
    let mut written = data.2.end + thrift.len() as u64 + TRAILER;
    copy_part(data, &mut w, output)?;
    if let Some(archive) = archive {
        written += archive.2.end - archive.2.start;
        copy_part(archive, &mut w, output)?;
    }
    w.write_all(thrift).map_err(out_io)?;
    w.write_all(&footer_len.to_le_bytes()).map_err(out_io)?;
    w.write_all(MAGIC).map_err(out_io)?;
    let file = w.into_inner().map_err(|e| out_io(e.into_error()))?;
    // `output` may replace the only copy of the input. A device cannot sync.
    if file.metadata().map_err(out_io)?.is_file() {
        file.sync_all().map_err(out_io)?;
    }
    drop(file);
    pending.publish().map_err(out_io)?;
    Ok(written)
}

/// Open the GeoParquet file at `path` for [`bake`]: refused when it is not
/// GeoParquet or already holds an archive.
fn open_unbaked(path: &Path) -> Result<(File, Footer, tylertoo_io::FooterKeyValues), BakeError> {
    let (src, len) = open(path)?;
    let footer = read_footer(path, len, &mut reader(&src))?;
    let kv = key_values(path, &footer.thrift)?
        .filter(|kv| kv.get("geo").is_some())
        .ok_or_else(|| BakeError::NotGeoParquet {
            path: path.to_path_buf(),
        })?;
    if let Some(value) = kv.get(BAKED_KEY) {
        match check_entry(path, value, footer.start, &mut reader(&src)) {
            Ok(_) => {
                return Err(BakeError::AlreadyBaked {
                    path: path.to_path_buf(),
                })
            }
            Err(BakeError::StaleEntry { .. }) => {}
            Err(e) => return Err(e),
        }
    }
    Ok((src, footer, kv))
}

/// Whether [`bake`] would take `path` as its GeoParquet input, for a caller
/// that builds the archive first.
pub(crate) fn check_input(path: &Path) -> Result<(), BakeError> {
    open_unbaked(path).map(drop)
}

/// Bake the PMTiles archive at `archive` into a copy of `geoparquet`.
///
/// The copy, written to `output`, is the input's bytes up to its footer,
/// then the archive, then the input's footer with a `geo:pmtiles` entry
/// appended. A stale `geo:pmtiles` entry (one that points at no archive) is
/// replaced. `archive` may be a baked file: only the archive in it is copied.
/// `output` may be `geoparquet` itself, which [`strip`] gives back.
///
/// # Errors
///
/// Returns an error if `output` cannot be written or is `archive`, if
/// `geoparquet` is not GeoParquet or already holds a baked archive, or if `archive` is not a
/// readable PMTiles v3 archive.
///
/// # Example
///
/// ```no_run
/// let report = tylertoo_core::bake("parcels.parquet", "parcels.pmtiles", "baked.parquet")?;
/// println!("archive at byte {}", report.archive.offset);
/// # Ok::<(), tylertoo_core::BakeError>(())
/// ```
pub fn bake(
    geoparquet: impl AsRef<Path>,
    archive: impl AsRef<Path>,
    output: impl AsRef<Path>,
) -> Result<BakeReport, BakeError> {
    let (geoparquet, archive, output) = (geoparquet.as_ref(), archive.as_ref(), output.as_ref());
    // `geoparquet` is not here: a bake into its own input loses nothing.
    crate::path_roles::PathRoles::default()
        .reads("ARCHIVE", [archive])
        .writes("--output", [output])
        .check()?;
    crate::atomic_output::check_writable(output)?;
    let index = crate::archive_index::ArchiveIndex::open(archive)?;
    bake_index(geoparquet, &index, output)
}

/// [`bake`] from the archive `index` holds open: its path may name a newer
/// file by now, which the index's window does not fit.
fn bake_index(
    geoparquet: &Path,
    index: &crate::archive_index::ArchiveIndex,
    output: &Path,
) -> Result<BakeReport, BakeError> {
    let archive = index.path();
    // `archive` may itself be a baked file: the window is the archive in it.
    let (archive_start, archive_len) = index.window();
    check_sections(index.header(), archive_len).map_err(|reason| {
        crate::Error::from(crate::ArchiveError::Header(format!(
            "{}: {reason}",
            redact_path(archive)
        )))
    })?;
    let (src, footer, kv) = open_unbaked(geoparquet)?;
    let baked = BakedArchive {
        offset: footer.start,
        length: archive_len,
    };
    let value = serde_json::json!({
        "spec": BAKED_SPEC,
        "offset": baked.offset,
        "length": baked.length,
    })
    .to_string();
    let thrift = kv.rewrite(
        &footer.thrift,
        |e| e.key != BAKED_KEY,
        &[(BAKED_KEY, value.as_bytes())],
    );
    let output_bytes = write_output(
        output,
        (&src, geoparquet, 0..footer.start),
        Some((
            index.file(),
            archive,
            archive_start..archive_start + archive_len,
        )),
        &thrift,
    )?;
    Ok(BakeReport {
        archive: baked,
        output_bytes,
    })
}

/// Write the GeoParquet file at `baked` without its baked archive to `output`.
///
/// The output is the bytes before the archive, then the footer without its
/// `geo:pmtiles` entry: for a file [`bake`] wrote, the original file, byte
/// for byte.
///
/// # Errors
///
/// Returns an error if `output` cannot be written, if `baked` holds no
/// baked archive, or if its `geo:pmtiles` entry is stale.
///
/// # Example
///
/// ```no_run
/// tylertoo_core::strip("baked.parquet", "plain.parquet")?;
/// # Ok::<(), tylertoo_core::BakeError>(())
/// ```
pub fn strip(baked: impl AsRef<Path>, output: impl AsRef<Path>) -> Result<BakeReport, BakeError> {
    let (baked, output) = (baked.as_ref(), output.as_ref());
    crate::atomic_output::check_writable(output)?;
    let (src, len) = open(baked)?;
    let footer = read_footer(baked, len, &mut reader(&src))?;
    let kv = key_values(baked, &footer.thrift)?;
    let not_baked = || BakeError::NotBaked {
        path: baked.to_path_buf(),
    };
    let kv = kv.ok_or_else(not_baked)?;
    let value = kv.get(BAKED_KEY).ok_or_else(not_baked)?;
    let archive = check_entry(baked, value, footer.start, &mut reader(&src))?;
    let thrift = kv.rewrite(&footer.thrift, |e| e.key != BAKED_KEY, &[]);
    let output_bytes = write_output(output, (&src, baked, 0..archive.offset), None, &thrift)?;
    Ok(BakeReport {
        archive,
        output_bytes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn locate_baked(path: &Path) -> Result<Option<BakedArchive>, BakeError> {
        let (file, len) = open(path)?;
        let mut read_at = reader(&file);
        locate_with(path, len, &mut read_at)
    }

    /// A GeoParquet file of `n` points.
    fn geoparquet(dir: &Path, n: usize) -> PathBuf {
        let path = dir.join("points.parquet");
        let geoms: Vec<Option<geo::Geometry<f64>>> = (0..n)
            .map(|i| {
                Some(geo::Geometry::Point(geo::Point::new(
                    -74.0 + (i % 40) as f64 * 0.01,
                    40.6 + (i / 40) as f64 * 0.01,
                )))
            })
            .collect();
        crate::overview::testutil::write_input(&path, &geoms, false, None);
        path
    }

    /// A small PMTiles archive of point tiles at zoom 5.
    fn archive(dir: &Path) -> PathBuf {
        use crate::pmtiles_writer::StreamingPmtilesWriter;
        // One point at (1, 1) in layer "t", extent 4096.
        const POINT_TILE: &[u8] = &[
            0x1a, 0x0f, 0x78, 0x02, 0x0a, 0x01, 0x74, 0x28, 0x80, 0x20, 0x12, 0x03, 0x09, 0x02,
            0x02,
        ];
        let path = dir.join("tiles.pmtiles");
        let mut writer = StreamingPmtilesWriter::new(crate::Compression::Gzip).unwrap();
        writer.set_layer_name("t");
        for i in 0..8 {
            writer.add_tile(5, i, 7, POINT_TILE).unwrap();
        }
        writer.finalize(&path).unwrap();
        path
    }

    fn keys(path: &Path) -> Vec<String> {
        let bytes = std::fs::read(path).unwrap();
        let n = bytes.len();
        let len = u32::from_le_bytes(bytes[n - 8..n - 4].try_into().unwrap()) as usize;
        tylertoo_io::footer_key_values(&bytes[n - 8 - len..n - 8])
            .unwrap()
            .unwrap()
            .entries
            .into_iter()
            .map(|e| e.key)
            .collect()
    }

    #[test]
    fn bake_then_strip_gives_back_the_original_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let (gpq, tiles) = (geoparquet(dir.path(), 200), archive(dir.path()));
        let baked = dir.path().join("baked.parquet");
        let report = bake(&gpq, &tiles, &baked).unwrap();
        let original = std::fs::read(&gpq).unwrap();
        let archive_bytes = std::fs::read(&tiles).unwrap();
        let out = std::fs::read(&baked).unwrap();
        assert_eq!(report.output_bytes, out.len() as u64);
        // The data before the archive is the original's, byte for byte.
        let at = report.archive.offset as usize;
        assert_eq!(&out[..at], &original[..at]);
        assert_eq!(&out[at..at + archive_bytes.len()], &archive_bytes[..]);
        assert_eq!(keys(&baked).last().map(String::as_str), Some(BAKED_KEY));
        assert_eq!(locate_baked(&baked).unwrap(), Some(report.archive));

        let plain = dir.path().join("plain.parquet");
        strip(&baked, &plain).unwrap();
        assert_eq!(std::fs::read(&plain).unwrap(), original);
        assert_eq!(locate_baked(&plain).unwrap(), None);
    }

    #[test]
    fn a_baked_file_reads_as_the_original_geoparquet() {
        let dir = tempfile::tempdir().unwrap();
        let (gpq, tiles) = (geoparquet(dir.path(), 500), archive(dir.path()));
        let baked = dir.path().join("baked.parquet");
        bake(&gpq, &tiles, &baked).unwrap();
        let rows = |p: &Path| -> usize {
            let source = crate::input_set::ConvertSource::resolve_path(p).unwrap();
            let plan = crate::input_set::ReadPlan {
                batch_size: 1 << 16,
                projection: None,
                row_groups: None,
            };
            source
                .open_stream(&plan)
                .unwrap()
                .map(|b| b.unwrap().num_rows())
                .sum()
        };
        assert_eq!(rows(&baked), 500);
        assert_eq!(rows(&baked), rows(&gpq));
    }

    #[test]
    fn the_archive_reader_opens_a_baked_file() {
        let dir = tempfile::tempdir().unwrap();
        let (gpq, tiles) = (geoparquet(dir.path(), 10), archive(dir.path()));
        let baked = dir.path().join("baked.parquet");
        bake(&gpq, &tiles, &baked).unwrap();
        let plain = crate::archive_index::ArchiveIndex::open(&tiles).unwrap();
        let inside = crate::archive_index::ArchiveIndex::open(&baked).unwrap();
        assert_eq!(inside.entries().len(), plain.entries().len());
        assert_eq!(inside.metadata_json(), plain.metadata_json());
        let a: Vec<_> = plain
            .tiles()
            .map(|t| plain.read_range(t.unwrap().range).unwrap())
            .collect();
        let b: Vec<_> = inside
            .tiles()
            .map(|t| inside.read_range(t.unwrap().range).unwrap())
            .collect();
        assert_eq!(a, b);
        assert_eq!(a.len(), 8);
    }

    #[test]
    fn the_archive_reader_refuses_plain_geoparquet_by_name() {
        let dir = tempfile::tempdir().unwrap();
        let gpq = geoparquet(dir.path(), 10);
        let err = crate::archive_index::ArchiveIndex::open(&gpq)
            .err()
            .unwrap();
        assert!(err.to_string().contains(BAKED_KEY), "{err}");
    }

    #[test]
    fn baking_twice_is_refused_and_plain_parquet_is_not_geoparquet() {
        let dir = tempfile::tempdir().unwrap();
        let (gpq, tiles) = (geoparquet(dir.path(), 10), archive(dir.path()));
        let baked = dir.path().join("baked.parquet");
        bake(&gpq, &tiles, &baked).unwrap();
        let again = dir.path().join("again.parquet");
        assert!(matches!(
            bake(&baked, &tiles, &again),
            Err(BakeError::AlreadyBaked { .. })
        ));
        assert!(matches!(
            strip(&gpq, &again),
            Err(BakeError::NotBaked { .. })
        ));
        assert!(matches!(
            bake(&tiles, &tiles, &again),
            Err(BakeError::NotParquet { .. })
        ));
        assert!(!again.exists());
    }

    #[test]
    fn a_stale_entry_is_reported_and_replaced_by_a_new_bake() {
        let dir = tempfile::tempdir().unwrap();
        let (gpq, tiles) = (geoparquet(dir.path(), 10), archive(dir.path()));
        // A rewrite that kept the footer metadata: the entry points into
        // the data, where no archive is.
        let bytes = std::fs::read(&gpq).unwrap();
        let n = bytes.len();
        let len = u32::from_le_bytes(bytes[n - 8..n - 4].try_into().unwrap()) as usize;
        let thrift = &bytes[n - 8 - len..n - 8];
        let kv = tylertoo_io::footer_key_values(thrift).unwrap().unwrap();
        let entry = format!(
            "{{\"spec\":\"0.1.0\",\"offset\":4,\"length\":{}}}",
            HEADER_BYTES
        );
        let footer = kv.rewrite(thrift, |_| true, &[(BAKED_KEY, entry.as_bytes())]);
        let mut stale = bytes[..n - 8 - len].to_vec();
        stale.extend_from_slice(&footer);
        stale.extend_from_slice(&(footer.len() as u32).to_le_bytes());
        stale.extend_from_slice(b"PAR1");
        let stale_path = dir.path().join("stale.parquet");
        std::fs::write(&stale_path, &stale).unwrap();

        assert!(matches!(
            locate_baked(&stale_path),
            Err(BakeError::StaleEntry { .. })
        ));
        let rebaked = dir.path().join("rebaked.parquet");
        let report = bake(&stale_path, &tiles, &rebaked).unwrap();
        assert_eq!(locate_baked(&rebaked).unwrap(), Some(report.archive));
        let ks = keys(&rebaked);
        assert_eq!(ks.iter().filter(|k| *k == BAKED_KEY).count(), 1);
    }

    #[test]
    fn entries_outside_the_file_or_not_pointing_at_pmtiles_are_stale() {
        let dir = tempfile::tempdir().unwrap();
        let (gpq, tiles) = (geoparquet(dir.path(), 10), archive(dir.path()));
        let baked = dir.path().join("baked.parquet");
        let report = bake(&gpq, &tiles, &baked).unwrap();
        let (file, len) = open(&baked).unwrap();
        let footer = read_footer(&baked, len, &mut reader(&file)).unwrap();
        let check = |v: &str| check_entry(&baked, v.as_bytes(), footer.start, &mut reader(&file));
        let a = report.archive;
        assert_eq!(
            check(&format!(
                "{{\"spec\":\"0.1.0\",\"offset\":{},\"length\":{}}}",
                a.offset, a.length
            ))
            .unwrap(),
            a
        );
        for bad in [
            "not json".to_owned(),
            format!(
                "{{\"spec\":\"0.1\",\"offset\":{},\"length\":{}}}",
                a.offset, a.length
            ),
            format!("{{\"offset\":{},\"length\":{}}}", a.offset, a.length),
            "{\"spec\":\"0.1.0\",\"offset\":4}".to_owned(),
            format!(
                "{{\"spec\":\"0.1.0\",\"offset\":{},\"length\":{}}}",
                a.offset,
                a.length + 1
            ),
            format!(
                "{{\"spec\":\"0.1.0\",\"offset\":0,\"length\":{}}}",
                a.length
            ),
            format!(
                "{{\"spec\":\"0.1.0\",\"offset\":{},\"length\":{}}}",
                a.offset + 1,
                a.length - 1
            ),
            format!(
                "{{\"spec\":\"0.1.0\",\"offset\":{},\"length\":{}}}",
                u64::MAX,
                2
            ),
            format!(
                "{{\"spec\":\"0.1.0\",\"offset\":{},\"length\":100}}",
                a.offset
            ),
        ] {
            assert!(
                matches!(check(&bad), Err(BakeError::StaleEntry { .. })),
                "{bad}"
            );
        }
        // A later major version may give `offset` another meaning.
        let next = format!(
            "{{\"spec\":\"1.0.0\",\"offset\":{},\"length\":{}}}",
            a.offset, a.length
        );
        assert!(matches!(check(&next), Err(BakeError::Footer { .. })));
    }

    /// A tool that appends rows writes them, and a new footer that keeps the
    /// entry, after the archive, which no longer matches the data.
    #[test]
    fn an_archive_with_data_after_it_is_stale() {
        let dir = tempfile::tempdir().unwrap();
        let (gpq, tiles) = (geoparquet(dir.path(), 10), archive(dir.path()));
        let baked = dir.path().join("baked.parquet");
        let report = bake(&gpq, &tiles, &baked).unwrap();
        let mut bytes = std::fs::read(&baked).unwrap();
        let end = (report.archive.offset + report.archive.length) as usize;
        bytes.splice(end..end, [7; 100]);
        let appended = dir.path().join("appended.parquet");
        std::fs::write(&appended, bytes).unwrap();
        let out = dir.path().join("out.parquet");
        for stale in [
            locate_baked(&appended).map(drop),
            strip(&appended, &out).map(drop),
        ] {
            assert!(matches!(stale, Err(BakeError::StaleEntry { .. })));
        }
        let report = bake(&appended, &tiles, &out).unwrap();
        assert_eq!(locate_baked(&out).unwrap(), Some(report.archive));
    }

    #[test]
    fn a_failed_copy_names_the_side_that_failed() {
        let dir = tempfile::tempdir().unwrap();
        let (from, to) = (dir.path().join("from"), dir.path().join("to"));
        std::fs::write(&from, [7; 100]).unwrap();
        std::fs::write(&to, []).unwrap();
        let readable = || File::open(&from).unwrap();
        let writable = || File::options().write(true).open(&to).unwrap();
        for (src, mut dst, failed) in [
            (writable(), writable(), &from),
            (readable(), readable(), &to),
        ] {
            let err = copy_part((&src, &from, 0..100), &mut dst, &to).unwrap_err();
            assert!(
                matches!(&err, BakeError::Io { path, .. } if path == failed),
                "{err}"
            );
        }
    }

    /// A rebuild may rename a new archive into place while `bake` runs.
    #[test]
    fn an_archive_replaced_while_baking_is_copied_as_opened() {
        let dir = tempfile::tempdir().unwrap();
        let (gpq, tiles) = (geoparquet(dir.path(), 10), archive(dir.path()));
        let old = std::fs::read(&tiles).unwrap();
        let index = crate::archive_index::ArchiveIndex::open(&tiles).unwrap();
        let newer = dir.path().join("newer.pmtiles");
        std::fs::write(&newer, vec![7; old.len() * 2]).unwrap();
        std::fs::rename(&newer, &tiles).unwrap();
        let out = dir.path().join("baked.parquet");
        let at = bake_index(&gpq, &index, &out).unwrap().archive.offset as usize;
        assert_eq!(std::fs::read(&out).unwrap()[at..at + old.len()], old);
    }

    /// Native geometry columns tile without `geo` metadata, but §14.1 of the
    /// spec needs it in a baked file.
    #[test]
    fn a_file_without_geo_metadata_is_refused_by_that_name() {
        let dir = tempfile::tempdir().unwrap();
        let native = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/invariants/geoparquet2-native.parquet");
        let err = bake(native, archive(dir.path()), dir.path().join("o")).unwrap_err();
        assert!(matches!(err, BakeError::NotGeoParquet { .. }), "{err}");
        assert!(err.to_string().contains("no \"geo\" footer metadata"));
    }

    /// `ArchiveIndex` opens a baked file as the archive it carries, so `bake`
    /// takes one too, and must copy that archive, not the whole Parquet file.
    #[test]
    fn baking_from_a_baked_file_copies_only_its_archive() {
        let dir = tempfile::tempdir().unwrap();
        let (gpq, tiles) = (geoparquet(dir.path(), 200), archive(dir.path()));
        let baked = dir.path().join("baked.parquet");
        bake(&gpq, &tiles, &baked).unwrap();
        let again = dir.path().join("again.parquet");
        bake(&gpq, &baked, &again).unwrap();
        assert_eq!(
            std::fs::read(&again).unwrap(),
            std::fs::read(&baked).unwrap()
        );
    }

    proptest::proptest! {
        #![proptest_config(proptest::prelude::ProptestConfig::with_cases(128))]

        /// Whatever `bake` accepts, readers find: a truncated archive or one
        /// with a damaged header is refused, and leaves no output.
        #[test]
        fn a_baked_archive_is_always_readable(
            section in 0usize..8,
            value in proptest::prelude::prop_oneof![
                0u64..4096,
                proptest::prelude::any::<u64>(),
            ],
            damage in proptest::prelude::any::<bool>(),
            keep in proptest::prelude::any::<proptest::sample::Index>(),
            truncate in proptest::prelude::any::<bool>(),
        ) {
            let dir = tempfile::tempdir().unwrap();
            let (gpq, tiles) = (geoparquet(dir.path(), 10), archive(dir.path()));
            let mut bytes = std::fs::read(&tiles).unwrap();
            if damage {
                let at = 8 + 8 * section;
                bytes[at..at + 8].copy_from_slice(&value.to_le_bytes());
            }
            if truncate {
                bytes.truncate(keep.index(bytes.len()));
            }
            std::fs::write(&tiles, &bytes).unwrap();
            let out = dir.path().join("baked.parquet");
            match bake(&gpq, &tiles, &out) {
                Ok(report) => {
                    let found = locate_baked(&out);
                    proptest::prop_assert_eq!(found.unwrap(), Some(report.archive));
                    let whole = std::fs::read(&out).unwrap();
                    let at = report.archive.offset as usize;
                    proptest::prop_assert_eq!(&whole[at..at + bytes.len()], &bytes[..]);
                }
                Err(_) => {
                    proptest::prop_assert!(!out.exists());
                    proptest::prop_assert!(damage || truncate, "an intact archive was refused");
                }
            }
        }
    }
}
