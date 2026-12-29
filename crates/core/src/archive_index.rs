//! Read a PMTiles v3 archive without loading it: header + directories only,
//! tile bodies fetched by offset on demand.
//!
//! A shard of a sharded build (#498) can be tens of gigabytes, but an archive's
//! *directories* stay small whatever the archive weighs, and #417's ceilings
//! bound even a hostile one. So the index is read eagerly and everything else
//! is a positioned read.
//!
//! [`ArchiveIndex`] is that reader. It owns the `File`, the parsed
//! [`Header`], the fully expanded directory entries (root, with leaf
//! directories resolved inline), and the archive's raw metadata block — and
//! nothing else. Tiles come out through [`ArchiveIndex::tiles`] in ascending
//! tile-id order, as `(id, z, x, y, byte range)`; the bytes themselves are
//! read when a caller asks for them, so a merge can index several archives at
//! once and still touch each tile body exactly once.
//!
//! Every resource ceiling and error message of the archive readers (#417) lives
//! here, so each reader inherits them rather than re-deriving them.

use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::fs::File;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::atomic::{self, Ordering};

use crate::compression::{self, MAX_INTERNAL_BYTES};
use crate::pmtiles_writer::{
    max_addressable_tiles, max_expanded_entries, read_all_entries_from, tile_address_space,
    tile_id_to_zxy, ArchiveBytes, DirEntry, Header, HEADER_BYTES,
};
use crate::tile::TileBounds;
use crate::{Error, Result};

/// Why a PMTiles archive could not be read (#438). Reaches callers as
/// [`Error::Archive`], which prefixes "Failed to read PMTiles: ".
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum ArchiveError {
    /// The archive file could not be opened.
    #[error("failed to open {}: {error}", crate::input::redact_path(path))]
    #[non_exhaustive]
    Open {
        /// The archive.
        path: PathBuf,
        /// The I/O error.
        error: std::io::Error,
    },
    /// The archive file could not be read.
    #[error("failed to read {}: {error}", crate::input::redact_path(path))]
    #[non_exhaustive]
    Read {
        /// The archive.
        path: PathBuf,
        /// The I/O error.
        error: std::io::Error,
    },
    /// The 127-byte header is short, not PMTiles v3, or out of spec.
    #[error("{0}")]
    Header(String),
    /// The root or a leaf directory is malformed.
    #[error("{0}")]
    Directory(String),
    /// A directory section did not decompress.
    #[error("failed to decompress {what} at byte offset {offset} ({length} bytes): {error}")]
    #[non_exhaustive]
    DirectoryDecompress {
        /// `root directory` or `leaf directory`.
        what: &'static str,
        /// The section's absolute byte offset.
        offset: u64,
        /// The section's stored length.
        length: u64,
        /// The decompressor's error.
        error: std::io::Error,
    },
    /// The header claims more metadata than the internal-section ceiling.
    #[error(
        "{}: metadata claims {claimed} bytes, which exceeds the {ceiling}-byte \
         ceiling on an archive's internal sections",
        crate::input::redact_path(path)
    )]
    #[non_exhaustive]
    MetadataTooLarge {
        /// The archive.
        path: PathBuf,
        /// The metadata length the header claims.
        claimed: u64,
        /// The ceiling.
        ceiling: u64,
    },
    /// The header's metadata section runs past the end of the file.
    #[error("metadata past end of {}", crate::input::redact_path(path))]
    #[non_exhaustive]
    MetadataPastEnd {
        /// The archive.
        path: PathBuf,
    },
    /// The metadata section did not decompress within the ceiling.
    #[error("{}: metadata: {error}", crate::input::redact_path(path))]
    #[non_exhaustive]
    Metadata {
        /// The archive.
        path: PathBuf,
        /// The decompressor's error.
        error: std::io::Error,
    },
    /// A directory entry addresses bytes outside the tile-data section, or
    /// a range outside the file.
    #[error("tile data past end of {}", path.as_deref().map_or_else(|| "archive".to_owned(), crate::input::redact_path))]
    #[non_exhaustive]
    TileDataPastEnd {
        /// The archive, when the reader knows it.
        path: Option<PathBuf>,
    },
    /// A tile body did not decompress or decode as MVT.
    #[error("tile at byte offset {offset} ({length} bytes): {error}")]
    #[non_exhaustive]
    Tile {
        /// The body's offset in the tile-data section.
        offset: u64,
        /// The body's stored length.
        length: u64,
        /// What went wrong.
        error: String,
    },
    /// A directory entry's run of tile ids overflows the id space.
    #[error("tile id past end of range")]
    TileIdOverflow,
    /// A tile id beyond the zoom-31 address space.
    #[error("tile id {id} exceeds the zoom 31 address space")]
    #[non_exhaustive]
    TileIdOutOfRange {
        /// The tile id.
        id: u64,
    },
    /// A directory entry's run length exceeds what the archive could address
    /// (#417).
    #[error(
        "directory entry for tile id {tile_id} claims a run of {run} tiles, past this \
         archive's run-length expansion limit of {limit} tiles"
    )]
    #[non_exhaustive]
    RunTooLong {
        /// The entry's first tile id.
        tile_id: u64,
        /// The run length it claims.
        run: u64,
        /// The archive's expansion limit.
        limit: u64,
    },
}

impl crate::error::Classify for ArchiveError {
    /// A file that cannot be read as an archive is a failed run, as decode
    /// has always reported a damaged archive.
    fn kind(&self) -> crate::error::ErrorKind {
        crate::error::ErrorKind::Runtime
    }
}

/// The bounds an archive actually claims, or `None`.
///
/// A writer that was never given bounds stores `TileBounds::empty()`, whose
/// infinities saturate to ±214.7° on the way into the header and read back
/// inverted (min > max). Unioning that swallows every real input, so an
/// unusable box is dropped rather than folded in. A zero-area box is kept: it
/// cannot poison a union, and a single-tile archive legitimately has one.
pub fn usable_bounds(header: &Header) -> Option<TileBounds> {
    let b = TileBounds::new(
        header.min_lon,
        header.min_lat,
        header.max_lon,
        header.max_lat,
    );
    let finite = b.lng_min.is_finite()
        && b.lat_min.is_finite()
        && b.lng_max.is_finite()
        && b.lat_max.is_finite();
    if finite && b.is_valid() {
        Some(b)
    } else {
        None
    }
}

/// A `File` read by absolute offset, counting every byte it hands back.
///
/// The counter is what lets a test assert the "streaming" claim without
/// measuring RSS (flaky everywhere, hopeless in CI): after `open`, an
/// archive's `bytes_read` is its header plus its directories plus its
/// metadata, and nothing about the file's total size moves it.
///
/// `decode` reads its input through this too (#462), so neither PMTiles
/// reader holds more of an archive than its directories and one tile.
#[expect(
    clippy::disallowed_types,
    reason = "#779: per-archive byte accounting shared by positioned readers"
)]
pub(crate) struct FileBytes {
    file: File,
    /// Where the archive starts in the file: 0 for a PMTiles file, the
    /// `geo:pmtiles` offset for an archive baked into GeoParquet.
    base: u64,
    /// The archive's length, which is the file's for a PMTiles file.
    len: u64,
    bytes_read: atomic::AtomicU64,
}

impl FileBytes {
    /// Open `path` for positioned reads; nothing is read yet.
    #[expect(
        clippy::disallowed_types,
        reason = "#779: per-archive byte accounting shared by positioned readers"
    )]
    pub(crate) fn open(path: &Path) -> std::io::Result<Self> {
        let file = File::open(path)?;
        let len = file.metadata()?.len();
        let (base, len) = match baked_window(&file, path, len)? {
            Some(archive) => (archive.offset, archive.length),
            None => (0, len),
        };
        Ok(FileBytes {
            file,
            base,
            len,
            bytes_read: atomic::AtomicU64::new(0),
        })
    }

    pub(crate) fn file(&self) -> &File {
        &self.file
    }

    /// Where the archive sits in the file: `(offset, length)`.
    pub(crate) fn window(&self) -> (u64, u64) {
        (self.base, self.len)
    }
}

/// The archive baked into `file` when it is Parquet (it starts with `PAR1`,
/// which no PMTiles archive does), else `None`: every PMTiles reader in the
/// crate opens through [`FileBytes`], so each reads a baked GeoParquet file
/// like the archive it carries.
fn baked_window(
    file: &File,
    path: &Path,
    len: u64,
) -> std::io::Result<Option<crate::baked::BakedArchive>> {
    let mut magic = [0u8; 4];
    if len < 4 || read_exact_at(file, &mut magic, 0).is_err() || &magic != b"PAR1" {
        return Ok(None);
    }
    let mut read_at = |offset, buf: &mut [u8]| read_exact_at(file, buf, offset);
    match crate::baked::locate_with(path, len, &mut read_at) {
        Ok(Some(archive)) => Ok(Some(archive)),
        Ok(None) => Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!(
                "a Parquet file without a baked PMTiles archive (no \"{}\" footer entry); \
                 bake one with `tylertoo bake`",
                crate::baked::BAKED_KEY
            ),
        )),
        Err(e) => Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            e.to_string(),
        )),
    }
}

/// One positioned read, without disturbing any file cursor another reader
/// might hold.
///
/// `read_exact_at` (Unix) and `seek_read` (Windows) both take `&self` and are
/// atomic with respect to the file offset, so an `ArchiveIndex` is shareable.
/// The portable fallback seeks `&File` — `Read`/`Seek` are implemented for
/// `&File` — which is correct for one reader at a time and is only reached on
/// targets that have neither of the positioned APIs.
fn read_exact_at(file: &File, buf: &mut [u8], offset: u64) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileExt;
        file.read_exact_at(buf, offset)
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::FileExt;
        let mut done = 0usize;
        while done < buf.len() {
            // `seek_read` is a single positioned ReadFile: it may come back
            // short, so it is driven to completion like `read_exact` does.
            let n = file.seek_read(&mut buf[done..], offset + done as u64)?;
            if n == 0 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "failed to fill whole buffer",
                ));
            }
            done += n;
        }
        Ok(())
    }
    #[cfg(not(any(unix, windows)))]
    {
        use std::io::{Read, Seek, SeekFrom};
        let mut f = file;
        f.seek(SeekFrom::Start(offset))?;
        f.read_exact(buf)
    }
}

impl ArchiveBytes for FileBytes {
    fn total_len(&self) -> u64 {
        self.len
    }

    fn read_range(&self, offset: usize, len: usize) -> Result<std::borrow::Cow<'_, [u8]>> {
        let mut buf = vec![0u8; len];
        read_exact_at(&self.file, &mut buf, self.base + offset as u64)?;
        self.bytes_read.fetch_add(len as u64, Ordering::Relaxed);
        Ok(std::borrow::Cow::Owned(buf))
    }
}

/// One tile a [`TileIter`] found: its id, its coordinates, and where its
/// still-compressed body lives in the file.
///
/// The range is absolute (file offsets, not tile-data-section offsets), so it
/// can be handed straight to [`ArchiveIndex::read_range`] — or stashed and
/// read later, which is what a k-way merge across several archives does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TileRef {
    pub id: u64,
    pub z: u8,
    pub x: u32,
    pub y: u32,
    pub range: Range<usize>,
}

/// A run of consecutive tile ids sharing one body, as
/// [`ArchiveIndex::runs`] yields it: a directory entry's run, cut at zoom
/// boundaries so every tile in it shares `z`. `(z, x, y)` is the first tile.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TileRun {
    pub id: u64,
    /// Number of tiles in the run, at least 1.
    pub len: u32,
    pub z: u8,
    pub x: u32,
    pub y: u32,
    pub range: Range<usize>,
}

/// What [`MergedTiles`] orders its sources' items by.
pub(crate) trait FirstTileId {
    fn first_tile_id(&self) -> u64;
}

impl FirstTileId for TileRef {
    fn first_tile_id(&self) -> u64 {
        self.id
    }
}

impl FirstTileId for TileRun {
    fn first_tile_id(&self) -> u64 {
        self.id
    }
}

/// A PMTiles v3 archive opened for reading: header, directories and metadata
/// resident, tile bodies on demand.
///
/// See the module docs for why this is not a `std::fs::read`.
pub struct ArchiveIndex {
    src: FileBytes,
    path: PathBuf,
    header: Header,
    /// Root entries with every leaf pointer already resolved. Run lengths are
    /// left intact; expansion happens per tile in [`Self::tiles`].
    entries: Vec<DirEntry>,
    /// The archive's metadata block exactly as stored — still under
    /// `header.internal_compression`. Kept raw so a caller that wants a
    /// different parse than [`Self::metadata_json`] can have one.
    metadata_raw: Vec<u8>,
    bounds: Option<TileBounds>,
}

/// The raw metadata section `header` points at, still under its internal
/// compression: the one place an archive's metadata bytes are read, shared
/// by [`ArchiveIndex::open`] and [`ArchiveIndex::read_metadata_only`].
fn read_metadata_raw(src: &FileBytes, header: &Header, path: &Path) -> Result<Vec<u8>> {
    // Capped before the allocation, like `ArchiveIndex::open`'s directory reads
    // (#417/#510): `json_metadata_length` is archive-supplied and bounded only
    // by the file. `metadata_json` decompresses it under the same ceiling, so a
    // larger compressed block cannot be legitimate metadata.
    if header.json_metadata_length > MAX_INTERNAL_BYTES {
        return Err(ArchiveError::MetadataTooLarge {
            path: path.to_path_buf(),
            claimed: header.json_metadata_length,
            ceiling: MAX_INTERNAL_BYTES,
        }
        .into());
    }
    let meta_end = header
        .json_metadata_offset
        .checked_add(header.json_metadata_length)
        .filter(|&e| e <= src.len)
        .ok_or_else(|| ArchiveError::MetadataPastEnd {
            path: path.to_path_buf(),
        })?;
    Ok(src
        .read_range(
            header.json_metadata_offset as usize,
            (meta_end - header.json_metadata_offset) as usize,
        )
        .map_err(|e| Error::at(path, e))?
        .into_owned())
}

impl ArchiveIndex {
    /// Open `path`: header, directories and metadata, nothing else.
    ///
    /// Bytes read here are bounded by the archive's directory size, not by
    /// its total size — see [`Self::bytes_read`].
    ///
    /// # Errors
    ///
    /// Returns an error if the file cannot be opened or read, if the header
    /// fails validation, if a directory cannot be read, or if the header claims
    /// more metadata than the internal-section ceiling allows.
    pub fn open(path: &Path) -> Result<Self> {
        let at = |e: Error| Error::at(path, e);
        let src = FileBytes::open(path).map_err(|error| ArchiveError::Open {
            path: path.to_path_buf(),
            error,
        })?;
        // The header is a fixed 127 bytes at offset 0; `Header::from_bytes`
        // validates magic, version and the fields #417 made load-bearing.
        let head = src
            .read_range(0, HEADER_BYTES.min(src.len as usize))
            .map_err(at)?;
        let header = Header::from_bytes(&head).map_err(at)?;

        let entries = read_all_entries_from(&src, &header).map_err(at)?;

        let metadata_raw = read_metadata_raw(&src, &header, path)?;

        let bounds = usable_bounds(&header);
        Ok(ArchiveIndex {
            src,
            path: path.to_path_buf(),
            header,
            entries,
            metadata_raw,
            bounds,
        })
    }

    /// Where the archive sits in its file, as `(offset, length)`: `(0, file
    /// length)` for a PMTiles file, the `geo:pmtiles` entry's for an archive
    /// baked into GeoParquet.
    pub fn window(&self) -> (u64, u64) {
        self.src.window()
    }

    /// The open file the archive is read from.
    pub(crate) fn file(&self) -> &File {
        self.src.file()
    }

    /// The archive's path, for error messages.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The archive's parsed header.
    pub fn header(&self) -> &Header {
        &self.header
    }

    /// The directory entries, in ascending tile-id order, leaf directories
    /// already resolved inline. Run lengths are *not* expanded.
    pub fn entries(&self) -> &[DirEntry] {
        &self.entries
    }

    /// The metadata block as stored (still under
    /// `header().internal_compression`).
    pub fn metadata_raw(&self) -> &[u8] {
        &self.metadata_raw
    }

    /// The archive's header bounds, when they describe a real box — see
    /// [`usable_bounds`].
    pub fn bounds(&self) -> Option<TileBounds> {
        self.bounds
    }

    /// Total bytes this index has read from the file so far.
    ///
    /// After [`Self::open`] this is header + directories + metadata, which is
    /// the whole "streaming" claim in one number: a test can assert it
    /// against the file's size instead of trying to measure resident memory.
    /// It grows as tiles are fetched.
    pub fn bytes_read(&self) -> u64 {
        self.src.bytes_read.load(Ordering::Relaxed)
    }

    /// Whether the archive is variable-depth (#803): its tiles stop at
    /// different zooms, so it cannot be merged with another archive.
    pub fn is_variable_depth(&self) -> bool {
        self.metadata_json()
            .is_some_and(|m| m.get(crate::pmtiles_writer::VARIABLE_DEPTH_KEY).is_some())
    }

    /// The archive's metadata parsed as JSON, or `None` when it is absent or
    /// unparseable (which is not fatal: the tiles are still copyable, they
    /// just describe no fields).
    pub fn metadata_json(&self) -> Option<serde_json::Value> {
        let plain = compression::decompress_capped(
            &self.metadata_raw,
            self.header.internal_compression,
            MAX_INTERNAL_BYTES,
        )
        .ok()?;
        serde_json::from_slice(&plain).ok()
    }

    /// The decompressed metadata of the archive at `path`, read without its
    /// directories: the header, then the metadata section under the checks
    /// [`Self::open`] applies.
    ///
    /// For a caller that needs every input's metadata before walking any
    /// input's directories; `pyramid`'s disjoint-zoom merge opens one band
    /// at a time on purpose, and resolves its publication metadata from
    /// every band first.
    ///
    /// # Errors
    ///
    /// As [`Self::open`], less the directory reads, and if the metadata does
    /// not decompress within the internal-section ceiling.
    pub fn read_metadata_only(path: &Path) -> Result<Vec<u8>> {
        let at = |e: Error| Error::at(path, e);
        let src = FileBytes::open(path).map_err(|error| ArchiveError::Open {
            path: path.to_path_buf(),
            error,
        })?;
        let head = src
            .read_range(0, HEADER_BYTES.min(src.len as usize))
            .map_err(at)?;
        let header = Header::from_bytes(&head).map_err(at)?;
        let raw = read_metadata_raw(&src, &header, path)?;
        compression::decompress_capped(&raw, header.internal_compression, MAX_INTERNAL_BYTES)
            .map_err(|error| {
                ArchiveError::Metadata {
                    path: path.to_path_buf(),
                    error,
                }
                .into()
            })
    }

    /// Bytes at an absolute file range — a [`TileRef::range`], typically.
    ///
    /// # Errors
    ///
    /// Returns an error if `range` runs past the end of the file or is
    /// reversed, or if the read fails.
    pub fn read_range(&self, range: Range<usize>) -> Result<Vec<u8>> {
        if range.end > self.src.len as usize || range.start > range.end {
            return Err(ArchiveError::TileDataPastEnd {
                path: Some(self.path.clone()),
            }
            .into());
        }
        Ok(self
            .src
            .read_range(range.start, range.end - range.start)?
            .into_owned())
    }

    /// The absolute file range of `e`'s tile body, checked against the
    /// tile-data section and the file.
    fn entry_range(&self, e: &DirEntry) -> Result<Range<usize>> {
        // Offsets, lengths and ids are archive-supplied: every add is checked
        // so a corrupt directory reports rather than wraps.
        let past_end = || Error::from(ArchiveError::TileDataPastEnd { path: None });
        // Inside the declared tile-data section, not merely inside the
        // file: an entry aimed at the directories would otherwise be
        // handed to the MVT decoder as a tile (#417).
        match e.offset.checked_add(u64::from(e.length)) {
            Some(end) if end <= self.header.tile_data_length => {}
            _ => return Err(past_end()),
        }
        let start = self
            .header
            .tile_data_offset
            .checked_add(e.offset)
            .and_then(|s| usize::try_from(s).ok())
            .ok_or_else(past_end)?;
        let end = start
            .checked_add(e.length as usize)
            .filter(|&x| x as u64 <= self.src.len)
            .ok_or_else(past_end)?;
        Ok(start..end)
    }

    /// The absolute file range of tile `z/x/y`'s still-compressed body, or
    /// `None` when the archive does not address it: one binary search of the
    /// directory, for a caller that wants single tiles (`serve`, #825).
    ///
    /// # Errors
    ///
    /// Returns an error if the matching directory entry points outside the
    /// tile-data section or the file.
    pub fn find(&self, z: u8, x: u32, y: u32) -> Result<Option<Range<usize>>> {
        if z > crate::pmtiles_writer::MAX_TILE_ID_ZOOM || x >> z != 0 || y >> z != 0 {
            return Ok(None);
        }
        let id = crate::pmtiles_writer::tile_id(z, x, y);
        let i = self.entries.partition_point(|e| e.tile_id <= id);
        let Some(e) = i.checked_sub(1).map(|i| &self.entries[i]) else {
            return Ok(None);
        };
        if id - e.tile_id >= u64::from(e.run_length.max(1)) {
            return Ok(None);
        }
        self.entry_range(e).map(Some)
    }

    /// Every addressed tile, in ascending tile-id order, run lengths expanded.
    ///
    /// Yields `Err` and then stops on the first corrupt entry; the ceilings
    /// are spent per directory entry (before any of its run is emitted), so a
    /// hostile run length is refused rather than half-walked.
    pub fn tiles(&self) -> TileIter<'_> {
        let limit = max_expanded_entries(&self.header);
        TileIter {
            archive: self,
            entry: 0,
            run: 0,
            run_len: 0,
            range: 0..0,
            limit,
            budget: limit,
            done: false,
        }
    }

    /// Every addressed tile as runs of one shared body, in ascending tile-id
    /// order, run lengths kept rather than expanded: O(directory entries),
    /// not O(tiles). A directory entry's run is split only where it crosses
    /// a zoom boundary.
    ///
    /// Spends [`max_addressable_tiles`], not [`Self::tiles`]'
    /// [`max_expanded_entries`]: nothing here is materialized per tile, so
    /// the only thing to refuse is a run total no directory over this zoom
    /// range could hold. A planet land/ocean shard at z14 legitimately
    /// addresses more tiles than the per-tile cap.
    ///
    /// Yields `Err` and then stops on the first corrupt entry, before any of
    /// its run is emitted.
    pub fn runs(&self) -> RunIter<'_> {
        let limit = max_addressable_tiles(&self.header);
        RunIter {
            archive: self,
            entry: 0,
            next_id: 0,
            remaining: 0,
            range: 0..0,
            limit,
            budget: limit,
            done: false,
        }
    }

    /// The archive's expanded tile-id range, `None` when it holds no tiles.
    ///
    /// Derived from the directory alone — no tile body is read — which is
    /// what makes the merge's disjointness check cheap enough to run on every
    /// input up front.
    ///
    /// # Errors
    ///
    /// Returns an error if a directory entry's run length exceeds the archive's
    /// expansion limit, or if a run overflows the tile-id range.
    pub fn tile_id_range(&self) -> Result<Option<(u64, u64)>> {
        // The same run-length expansion budget [`Self::tiles`] spends, for
        // the same reason and with the same wording (#417/#510): without it,
        // one hostile `run_length` came back as a plausible multi-billion-id
        // range, and the merge reported that as an *overlap* — blaming an
        // innocent archive for a corrupt one's directory. Nothing is
        // expanded here, so the budget is the archive's address space, not
        // the per-tile expansion cap: a valid planet z14 shard with ocean
        // fill addresses more than 2^26 tiles.
        let limit = max_addressable_tiles(&self.header);
        let mut budget = limit;
        let mut range: Option<(u64, u64)> = None;
        for e in &self.entries {
            let last = last_of_run(e, limit, &mut budget)?;
            range = Some(match range {
                None => (e.tile_id, last),
                Some((lo, hi)) => (lo.min(e.tile_id), hi.max(last)),
            });
        }
        Ok(range)
    }

    /// The archive's actual zoom range -- the lowest and highest zoom among
    /// tiles the directory addresses -- `None` when the archive holds no
    /// tiles at all.
    ///
    /// This is the archive's *actual* content. tylertoo's own writer keeps the
    /// header honest and puts a wider declared range only in
    /// `vector_layers[].minzoom`/`maxzoom`, because `go-pmtiles verify` rejects
    /// a header wider than the archive's actual tiles. An externally produced
    /// archive can still carry a mismatched header, so the pyramid band
    /// contract (#514) keys off this method rather than `header()`.
    ///
    /// Free of any run-length-expansion cost beyond [`Self::tile_id_range`]:
    /// tile ids are Hilbert-curve blocks per zoom, monotonic in zoom, so the
    /// lowest and highest id decode straight to the archive's actual min and
    /// max zoom.
    ///
    /// # Errors
    ///
    /// Returns an error if [`Self::tile_id_range`] fails or a tile id does not
    /// decode to a zoom.
    pub fn actual_zoom_range(&self) -> Result<Option<(u8, u8)>> {
        let Some((lo, hi)) = self.tile_id_range()? else {
            return Ok(None);
        };
        let (lo_z, _, _) = tile_id_to_zxy(lo)?;
        let (hi_z, _, _) = tile_id_to_zxy(hi)?;
        Ok(Some((lo_z, hi_z)))
    }
}

/// [`ArchiveIndex::tiles`]'s iterator: directory entries expanded into
/// individual tile ids, with #417's ceilings enforced as it walks.
pub struct TileIter<'a> {
    archive: &'a ArchiveIndex,
    /// Index of the directory entry currently being expanded.
    entry: usize,
    /// How much of that entry's run has been emitted.
    run: u64,
    run_len: u64,
    /// That entry's absolute byte range, resolved once per entry.
    range: Range<usize>,
    limit: u64,
    budget: u64,
    done: bool,
}

impl Iterator for TileIter<'_> {
    type Item = Result<TileRef>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.done {
            return None;
        }

        while self.run >= self.run_len {
            let Some(e) = self.archive.entries.get(self.entry) else {
                self.done = true;
                return None;
            };
            self.entry += 1;
            match self.archive.entry_range(e) {
                Ok(r) => self.range = r,
                Err(e) => {
                    self.done = true;
                    return Some(Err(e));
                }
            }
            // Run lengths are archive-controlled u32s, and every expanded id
            // becomes a writer directory entry in a merge: one 0xFFFFFFFF run
            // is tens of gigabytes. Spend a budget of what this archive could
            // legitimately address, so many plausible runs cannot add up to
            // the same attack (#417). Spent before any of the run is emitted,
            // not after.
            let run = u64::from(e.run_length.max(1));
            let limit = self.limit;
            match self.budget.checked_sub(run) {
                Some(b) => self.budget = b,
                None => {
                    self.done = true;
                    return Some(Err(ArchiveError::RunTooLong {
                        tile_id: e.tile_id,
                        run,
                        limit,
                    }
                    .into()));
                }
            }
            self.run = 0;
            self.run_len = run;
            // A zero-length run cannot happen (`max(1)`), but looping rather
            // than indexing keeps that an invariant of this code, not of the
            // archive's.
        }

        let e = &self.archive.entries[self.entry - 1];
        let i = self.run;
        self.run += 1;
        let id = match e.tile_id.checked_add(i) {
            Some(id) => id,
            None => {
                self.done = true;
                return Some(Err(ArchiveError::TileIdOverflow.into()));
            }
        };
        match tile_id_to_zxy(id) {
            Ok((z, x, y)) => Some(Ok(TileRef {
                id,
                z,
                x,
                y,
                range: self.range.clone(),
            })),
            Err(err) => {
                self.done = true;
                Some(Err(err))
            }
        }
    }
}

/// [`ArchiveIndex::runs`]' iterator: directory entries as [`TileRun`]s,
/// split at zoom boundaries, with the address-space budget enforced per
/// entry.
pub struct RunIter<'a> {
    archive: &'a ArchiveIndex,
    /// Index of the next directory entry to start.
    entry: usize,
    /// First id of the current entry's unemitted remainder.
    next_id: u64,
    /// Tiles of the current entry not yet emitted.
    remaining: u64,
    range: Range<usize>,
    limit: u64,
    budget: u64,
    done: bool,
}

/// The last tile id of `e`'s run, spending the run from `budget`, whose
/// total is `limit`. Only the number of tiles is bounded: a run may end past
/// the header's maximum zoom, because other writers' archives can understate
/// it ([`ArchiveIndex::actual_zoom_range`] reads the zooms from the ids).
fn last_of_run(e: &DirEntry, limit: u64, budget: &mut u64) -> Result<u64> {
    let run = u64::from(e.run_length.max(1));
    *budget = budget.checked_sub(run).ok_or(ArchiveError::RunTooLong {
        tile_id: e.tile_id,
        run,
        limit,
    })?;
    e.tile_id
        .checked_add(run - 1)
        .ok_or_else(|| ArchiveError::TileIdOverflow.into())
}

impl Iterator for RunIter<'_> {
    type Item = Result<TileRun>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.done {
            return None;
        }
        let r = self.step();
        if !matches!(r, Some(Ok(_))) {
            self.done = true;
        }
        r
    }
}

impl RunIter<'_> {
    fn step(&mut self) -> Option<Result<TileRun>> {
        if self.remaining == 0 {
            let e = self.archive.entries.get(self.entry)?;
            self.entry += 1;
            match self.archive.entry_range(e) {
                Ok(r) => self.range = r,
                Err(err) => return Some(Err(err)),
            }
            let last = match last_of_run(e, self.limit, &mut self.budget) {
                Ok(last) => last,
                Err(err) => return Some(Err(err)),
            };
            // A valid last id vouches for every id in between.
            if let Err(err) = tile_id_to_zxy(last) {
                return Some(Err(err));
            }
            self.next_id = e.tile_id;
            self.remaining = last - e.tile_id + 1;
        }
        let id = self.next_id;
        let (z, x, y) = match tile_id_to_zxy(id) {
            Ok(zxy) => zxy,
            Err(err) => return Some(Err(err)),
        };
        // `tile_address_space(z)` is the first id of z + 1; the run is cut
        // there so every tile in a `TileRun` shares its zoom.
        let len = self
            .remaining
            .min(tile_address_space(z) - id)
            .min(u64::from(u32::MAX));
        self.next_id += len;
        self.remaining -= len;
        Some(Ok(TileRun {
            id,
            len: u32::try_from(len).expect("clamped to u32::MAX above"),
            z,
            x,
            y,
            range: self.range.clone(),
        }))
    }
}

/// A k-way merge of several ascending tile streams — typically one
/// [`ArchiveIndex::tiles`] per input archive.
///
/// Yields `(source, tile)` in ascending `(id, source)` order: globally
/// ascending ids, which is what makes a writer fed from it clustered by
/// construction, and an id several sources hold once per source, in source
/// order. A repeat inside one source is passed through, adjacent to its twin,
/// for the caller's duplicate check to refuse.
///
/// Holds one look-ahead tile per source and nothing else (#403), so it is
/// O(sources), not O(tiles). Sources are first pulled on the first
/// [`Iterator::next`].
///
/// An `Err` from a source is handed out with that source's index, after every
/// tile already popped, and ends the merge.
pub(crate) struct MergedTiles<I, T = TileRef> {
    iters: Vec<I>,
    heads: Vec<Option<T>>,
    heap: BinaryHeap<Reverse<(u64, usize)>>,
    /// An error a source returned while being advanced, handed out on the
    /// call after the tile popped alongside it.
    pending: Option<(usize, Error)>,
    primed: bool,
    done: bool,
}

impl<T: FirstTileId, I: Iterator<Item = Result<T>>> MergedTiles<I, T> {
    pub(crate) fn new(iters: Vec<I>) -> Self {
        let n = iters.len();
        MergedTiles {
            iters,
            heads: (0..n).map(|_| None).collect(),
            heap: BinaryHeap::with_capacity(n),
            pending: None,
            primed: false,
            done: false,
        }
    }

    /// Pull source `i`'s next tile into the heap. `Err` is that source's own
    /// error, which the caller hands out.
    fn advance(&mut self, i: usize) -> std::result::Result<(), Error> {
        match self.iters[i].next() {
            Some(Ok(t)) => {
                self.heap.push(Reverse((t.first_tile_id(), i)));
                self.heads[i] = Some(t);
                Ok(())
            }
            Some(Err(e)) => Err(e),
            None => Ok(()),
        }
    }
}

impl<T: FirstTileId, I: Iterator<Item = Result<T>>> Iterator for MergedTiles<I, T> {
    type Item = (usize, Result<T>);

    fn next(&mut self) -> Option<Self::Item> {
        if self.done {
            return None;
        }
        if let Some((i, e)) = self.pending.take() {
            self.done = true;
            return Some((i, Err(e)));
        }
        if !self.primed {
            self.primed = true;
            for i in 0..self.iters.len() {
                if let Err(e) = self.advance(i) {
                    self.done = true;
                    return Some((i, Err(e)));
                }
            }
        }
        let Reverse((_, i)) = self.heap.pop()?;
        let t = self.heads[i]
            .take()
            .expect("a heap entry always has its source's head");
        if let Err(e) = self.advance(i) {
            self.pending = Some((i, e));
        }
        Some((i, Ok(t)))
    }
}

/// Test-only: assert the `go-pmtiles verify` zoom invariants on an archive
/// (#529, #522). The header's `min_zoom`/`max_zoom` must equal the zooms the
/// directory actually addresses ([`ArchiveIndex::actual_zoom_range`]; z0..z0
/// for an archive with no tiles), and `center_zoom` must lie within them.
#[cfg(test)]
pub(crate) fn assert_header_zooms_match_tiles(path: &Path) {
    let idx = ArchiveIndex::open(path).expect("open archive");
    let h = idx.header();
    let actual = idx
        .actual_zoom_range()
        .expect("actual zoom range")
        .unwrap_or((0, 0));
    assert_eq!(
        (h.min_zoom, h.max_zoom),
        actual,
        "{}: header zoom range must equal the zooms that actually hold tiles \
         (go-pmtiles verify)",
        crate::input::redact_path(path)
    );
    assert!(
        h.min_zoom <= h.center_zoom && h.center_zoom <= h.max_zoom,
        "{}: center_zoom {} outside header z{}..z{}",
        crate::input::redact_path(path),
        h.center_zoom,
        h.min_zoom,
        h.max_zoom
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compression::Compression;
    use crate::pmtiles_writer::StreamingPmtilesWriter;

    /// A modest archive, written the way every other producer here writes one.
    fn write_archive(path: &Path, tiles: &[(u8, u32, u32)], payload_len: usize) {
        let mut w = StreamingPmtilesWriter::new(Compression::Gzip).unwrap();
        w.set_layer_name("l");
        w.set_bounds(&TileBounds::new(-1.0, -1.0, 1.0, 1.0));
        for (i, (z, x, y)) in tiles.iter().enumerate() {
            // Distinct per tile, or the writer's dedup collapses them all and
            // there is nothing to seek between.
            let mut payload = vec![0u8; payload_len];
            payload[0] = i as u8;
            payload[1] = (i >> 8) as u8;
            w.add_tile(*z, *x, *y, &payload).unwrap();
        }
        w.finalize(path).unwrap();
    }

    /// #825: `find` is a point lookup that agrees with the full walk for
    /// every stored tile, run members included, and misses absent ones.
    #[test]
    fn find_agrees_with_tiles_and_misses_absent() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.pmtiles");
        let mut w = StreamingPmtilesWriter::new(Compression::Gzip).unwrap();
        w.set_layer_name("l");
        w.set_bounds(&TileBounds::new(-1.0, -1.0, 1.0, 1.0));
        // Identical bodies on consecutive ids become one run entry.
        for (z, x, y) in [(0, 0, 0), (1, 0, 0), (1, 0, 1), (1, 1, 1), (3, 5, 2)] {
            let body = if z == 1 { vec![7u8; 32] } else { vec![z; 32] };
            w.add_tile(z, x, y, &body).unwrap();
        }
        w.finalize(&path).unwrap();
        let idx = ArchiveIndex::open(&path).unwrap();
        assert!(idx.entries().iter().any(|e| e.run_length > 1), "want a run");
        for t in idx.tiles() {
            let t = t.unwrap();
            assert_eq!(
                idx.find(t.z, t.x, t.y).unwrap(),
                Some(t.range.clone()),
                "{t:?}"
            );
        }
        for (z, x, y) in [(1, 1, 0), (2, 0, 0), (3, 5, 3), (20, 0, 0), (40, 0, 0)] {
            assert_eq!(idx.find(z, x, y).unwrap(), None, "z{z}/{x}/{y}");
        }
    }

    /// #438: a file that is not an archive is a read failure, named as one
    /// and attributed to its path once, not a "Failed to write PMTiles".
    #[test]
    fn a_non_archive_is_a_typed_read_failure() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("not.pmtiles");
        std::fs::write(&path, [0u8; 200]).unwrap();
        let err = ArchiveIndex::open(&path).map(|_| ()).unwrap_err();
        assert_eq!(
            err.to_string(),
            format!(
                "{}: Failed to read PMTiles: bad magic: not a PMTiles archive",
                path.display()
            )
        );
        let Error::At { error, .. } = &err else {
            panic!("{err:?}");
        };
        assert!(
            matches!(**error, Error::Archive(ArchiveError::Header(_))),
            "{err:?}"
        );
    }

    /// The whole point of the type: opening an archive reads its header,
    /// directories and metadata — not its tile data — and scattered tiles
    /// still come back byte-identical to a full read of the file.
    #[test]
    fn archive_index_reads_tiles_without_loading_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.pmtiles");
        let tiles: Vec<(u8, u32, u32)> = (0..64u32).map(|i| (6, i % 8, i / 8)).collect();
        // ~2 KiB of (incompressible) payload apiece, so tile data dwarfs the
        // directories by a wide enough margin that the assertion is not a
        // coin flip on gzip's mood.
        write_archive(&path, &tiles, 2048);

        let file_len = std::fs::metadata(&path).unwrap().len();
        let idx = ArchiveIndex::open(&path).unwrap();
        let after_open = idx.bytes_read();
        assert!(
            after_open < file_len / 4,
            "open read {after_open} of {file_len} bytes: that is not header + directories"
        );

        let refs: Vec<TileRef> = idx.tiles().map(|t| t.unwrap()).collect();
        assert_eq!(refs.len(), tiles.len());
        // Ascending tile id, which is what the merge's k-way ordering assumes.
        assert!(refs.windows(2).all(|w| w[0].id < w[1].id));

        // Scattered reads, against a baseline that slurps the file.
        let whole = std::fs::read(&path).unwrap();
        for i in [0usize, 7, 31, 63, 12] {
            let r = &refs[i];
            assert_eq!(
                idx.read_range(r.range.clone()).unwrap(),
                whole[r.range.clone()],
                "tile {}/{}/{} differs from the full-read baseline",
                r.z,
                r.x,
                r.y
            );
        }
        // Reading five tiles added five tiles' worth of bytes and no more.
        let fetched = idx.bytes_read() - after_open;
        let expected: usize = [0usize, 7, 31, 63, 12]
            .iter()
            .map(|&i| refs[i].range.len())
            .sum();
        assert_eq!(fetched, expected as u64);
    }

    /// A header that understates its zooms does not make a run corrupt; a
    /// run of more tiles than those zooms hold is.
    #[test]
    fn a_run_may_cross_an_understated_max_zoom() {
        use crate::pmtiles_writer::DirEntry;
        // Zooms 0 to 2 hold 21 tiles: ids 0 to 20.
        let last = |tile_id, run_length| {
            let e = DirEntry {
                tile_id,
                offset: 0,
                length: 8,
                run_length,
            };
            last_of_run(&e, 21, &mut 21)
        };
        assert_eq!(last(16, 6).unwrap(), 21);
        assert_eq!(last(21, 1).unwrap(), 21);
        let err = last(0, 22).unwrap_err().to_string();
        assert!(err.contains("limit of 21 tiles"), "{err}");
    }

    /// #510 review, S3-4: [`ArchiveIndex::tiles`] spends a run-length
    /// expansion budget so a hostile `run_length` is refused, but
    /// [`ArchiveIndex::tile_id_range`] expanded the same runs with no budget
    /// at all. A single `0xFFFFFFFF` run therefore came back as a plausible
    /// four-billion-id range — which the merge then reported as an *overlap*,
    /// blaming an innocent shard for a corrupt one's directory. Same budget,
    /// same wording, so the diagnosis is "this archive is corrupt".
    #[test]
    fn tile_id_range_spends_the_run_length_budget() {
        use crate::pmtiles_writer::{encode_directory, DirEntry, Header, HEADER_BYTES};

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.pmtiles");
        write_archive(&path, &[(5, 0, 0), (5, 1, 1)], 32);

        let bytes = std::fs::read(&path).unwrap();
        let mut header = Header::from_bytes(&bytes).unwrap();
        let entries = [DirEntry {
            tile_id: 1,
            offset: 0,
            length: 8,
            run_length: u32::MAX,
        }];
        let enc = compression::compress(&encode_directory(&entries), header.internal_compression)
            .unwrap();
        let mut out = bytes.clone();
        header.root_dir_offset = out.len() as u64;
        header.root_dir_length = enc.len() as u64;
        out.extend_from_slice(&enc);
        out[..HEADER_BYTES].copy_from_slice(&header.to_bytes());
        let hostile = dir.path().join("hostile-run.pmtiles");
        std::fs::write(&hostile, &out).unwrap();

        let idx = ArchiveIndex::open(&hostile).unwrap();
        let err = idx
            .tile_id_range()
            .expect_err("a 4-billion-tile run must be refused, not reported as a range")
            .to_string();
        assert!(
            err.contains("run-length expansion"),
            "the message must diagnose corruption, not an overlap: {err}"
        );
    }

    /// The directory alone answers "which ids does this archive hold?", which
    /// is what makes the merge's disjointness check free.
    #[test]
    fn tile_id_range_comes_from_the_directory() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.pmtiles");
        write_archive(&path, &[(3, 0, 0), (3, 1, 1), (3, 7, 7)], 32);

        let idx = ArchiveIndex::open(&path).unwrap();
        let before = idx.bytes_read();
        let (lo, hi) = idx.tile_id_range().unwrap().unwrap();
        assert_eq!(idx.bytes_read(), before, "the range must read no bytes");

        let ids: Vec<u64> = idx.tiles().map(|t| t.unwrap().id).collect();
        assert_eq!(lo, *ids.iter().min().unwrap());
        assert_eq!(hi, *ids.iter().max().unwrap());
    }

    /// #514: the pyramid band contract needs the archive's *actual* zoom
    /// range, not its (possibly widened) declared header range. This decodes
    /// straight from [`ArchiveIndex::tile_id_range`], with no extra cost.
    #[test]
    fn actual_zoom_range_spans_the_lowest_and_highest_tile_zoom() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.pmtiles");
        write_archive(&path, &[(5, 0, 0), (3, 1, 1), (7, 2, 2)], 32);

        let idx = ArchiveIndex::open(&path).unwrap();
        assert_eq!(idx.actual_zoom_range().unwrap(), Some((3, 7)));
    }

    /// An archive with no tiles at all has no actual zoom range -- `None`,
    /// not `(0, 0)`, so a caller cannot mistake "empty" for "z0 only".
    #[test]
    fn actual_zoom_range_is_none_for_an_empty_archive() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("empty.pmtiles");
        write_archive(&path, &[], 32);

        let idx = ArchiveIndex::open(&path).unwrap();
        assert_eq!(idx.actual_zoom_range().unwrap(), None);
    }

    /// A synthetic tile at `id` whose range names its source, so a test can
    /// tell which stream an emission came from.
    fn tref(id: u64, src: usize) -> TileRef {
        let (z, x, y) = tile_id_to_zxy(id).unwrap();
        TileRef {
            id,
            z,
            x,
            y,
            range: src..src + 1,
        }
    }

    fn stream(ids: &[u64], src: usize) -> std::vec::IntoIter<Result<TileRef>> {
        ids.iter()
            .map(|&id| Ok(tref(id, src)))
            .collect::<Vec<_>>()
            .into_iter()
    }

    fn drain<I: Iterator<Item = Result<TileRef>>>(m: MergedTiles<I>) -> Vec<(usize, u64)> {
        m.map(|(src, t)| (src, t.unwrap().id)).collect()
    }

    /// #403: interleaved ascending streams come out globally ascending —
    /// the order a `clustered` header promises.
    #[test]
    fn merged_tiles_emit_ascending_ids_across_interleaved_sources() {
        let m = MergedTiles::new(vec![stream(&[0, 3, 9], 0), stream(&[1, 2, 10], 1)]);
        assert_eq!(
            drain(m),
            vec![(0, 0), (1, 1), (1, 2), (0, 3), (0, 9), (1, 10)]
        );
    }

    /// An id several sources hold comes out once per source, in source
    /// order: the pyramid concatenates a shared tile's layers in band order.
    #[test]
    fn merged_tiles_emit_a_shared_id_once_per_source_in_source_order() {
        let m = MergedTiles::new(vec![
            stream(&[5], 0),
            stream(&[1, 5], 1),
            stream(&[5, 6], 2),
        ]);
        assert_eq!(drain(m), vec![(1, 1), (0, 5), (1, 5), (2, 5), (2, 6)]);
    }

    /// A spec-illegal repeat inside one source is not swallowed: both copies
    /// come out, adjacent, so the caller's duplicate check sees them.
    #[test]
    fn merged_tiles_keep_a_duplicate_id_within_one_source() {
        let m = MergedTiles::new(vec![stream(&[4, 4], 0), stream(&[2], 1)]);
        assert_eq!(drain(m), vec![(1, 2), (0, 4), (0, 4)]);
    }

    /// An error is handed out with the source it came from, after every tile
    /// that source yielded before it, and ends the merge.
    #[test]
    fn merged_tiles_report_an_error_with_its_source() {
        let bad = vec![
            Ok(tref(3, 1)),
            Err(ArchiveError::TileIdOverflow.into()),
            Ok(tref(8, 1)),
        ];
        let m = MergedTiles::new(vec![stream(&[1, 7], 0), bad.into_iter()]);
        let out: Vec<(usize, std::result::Result<u64, String>)> = m
            .map(|(src, t)| (src, t.map(|t| t.id).map_err(|e| e.to_string())))
            .collect();
        assert_eq!(out.len(), 3, "the error is the last item: {out:?}");
        assert_eq!(out[0], (0, Ok(1)));
        assert_eq!(out[1], (1, Ok(3)));
        assert_eq!(out[2].0, 1);
        assert!(out[2].1.as_ref().unwrap_err().contains("past end of range"));
    }

    /// #403's memory claim, as a checked fact rather than a comment: the merge
    /// holds one look-ahead per source, never a source's whole stream.
    #[test]
    fn merged_tiles_pull_at_most_one_tile_ahead_per_source() {
        use std::cell::Cell;
        use std::rc::Rc;

        struct Counted {
            inner: std::vec::IntoIter<Result<TileRef>>,
            pulls: Rc<Cell<usize>>,
        }
        impl Iterator for Counted {
            type Item = Result<TileRef>;
            fn next(&mut self) -> Option<Self::Item> {
                self.pulls.set(self.pulls.get() + 1);
                self.inner.next()
            }
        }

        let ids: [Vec<u64>; 3] = [
            (0..100).map(|i| i * 3).collect(),
            (0..100).map(|i| i * 3 + 1).collect(),
            (0..100).map(|i| i * 3 + 2).collect(),
        ];
        let pulls: Vec<Rc<Cell<usize>>> = (0..3).map(|_| Rc::new(Cell::new(0))).collect();
        let sources = ids
            .iter()
            .enumerate()
            .map(|(s, v)| Counted {
                inner: stream(v, s),
                pulls: Rc::clone(&pulls[s]),
            })
            .collect();
        let mut m = MergedTiles::new(sources);

        let total = |p: &[Rc<Cell<usize>>]| p.iter().map(|c| c.get()).sum::<usize>();
        assert_eq!(
            total(&pulls),
            0,
            "nothing is pulled before the first next()"
        );
        for yielded in 1..=300 {
            m.next().expect("300 tiles").1.unwrap();
            // Each source has been pulled for what it already yielded plus
            // one look-ahead; nothing more is ever buffered.
            assert!(
                total(&pulls) <= yielded + pulls.len(),
                "after {yielded} tile(s), {} pulls",
                total(&pulls)
            );
        }
    }
}
