//! PMTiles v3 writer implementation.
//!
//! Implements the PMTiles v3 spec: <https://github.com/protomaps/PMTiles/blob/main/spec/v3/spec.md>
//!
//! Key design decisions:
//! - Uses Hilbert curve ordering for tile IDs (spatial locality)
//! - Delta-encoded directories for better compression
//! - Configurable compression (gzip, brotli, zstd) for both directories and tiles
//! - Clustered mode for efficient sequential reads

use crate::archive_index::ArchiveError;
use crate::compression::{self, Compression, MAX_INTERNAL_BYTES};
use crate::pmtiles_metadata::TilesetMetadata;
use crate::tile::TileBounds;
use crate::tile::MAX_LATITUDE;
use crate::{Error, Result};
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{BufWriter, Read, Seek, SeekFrom, Write};
use std::path::Path;

/// Why writing a PMTiles archive failed (#438). Reaches callers as
/// [`Error::Write`], which prefixes "Failed to write PMTiles: ".
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum WriteError {
    /// An I/O step of the write failed.
    #[error("Failed to {step}: {error}")]
    #[non_exhaustive]
    Io {
        /// The step, as "flush temp file" or "create output file PATH".
        step: String,
        /// The I/O error.
        error: std::io::Error,
    },
    /// The metadata JSON is over the limit this crate's readers accept.
    #[error(
        "metadata JSON is {bytes} bytes, over the {cap}-byte limit readers accept; \
         shorten the name, description or attribution"
    )]
    #[non_exhaustive]
    MetadataTooLarge {
        /// The JSON's length.
        bytes: u64,
        /// The limit.
        cap: u64,
    },
    /// The compressed metadata section is over the readers' limit.
    #[error("metadata section is {bytes} bytes stored, over the {cap}-byte limit readers accept")]
    #[non_exhaustive]
    StoredMetadataTooLarge {
        /// The stored section's length.
        bytes: u64,
        /// The limit.
        cap: u64,
    },
    /// Renaming the finished tail-layout archive over the output failed; the
    /// complete archive is left at `kept`.
    #[error(
        "Failed to publish archive: {error}; the complete archive was written to {} \
         -- rename it manually",
        kept.display()
    )]
    #[non_exhaustive]
    Publish {
        /// The rename's error.
        error: std::io::Error,
        /// Where the complete archive is.
        kept: std::path::PathBuf,
    },
    /// A tail-layout writer was asked to publish an output other than the
    /// one it reserved its prefix in.
    #[error(
        "tail-layout writer reserved its prefix in {} but was asked to write {}; \
         a tail-layout writer can only publish the output it was created for",
        reserved.display(),
        requested.display()
    )]
    #[non_exhaustive]
    WrongOutput {
        /// The `.partial` file the writer reserved.
        reserved: std::path::PathBuf,
        /// The output it was asked to write.
        requested: std::path::PathBuf,
    },
    /// The writer was used after `finalize`.
    #[error("Writer already finalized")]
    Finalized,
}

impl WriteError {
    /// [`WriteError::Io`] for `step`.
    pub(crate) fn io(step: impl Into<String>, error: std::io::Error) -> Self {
        WriteError::Io {
            step: step.into(),
            error,
        }
    }
}

impl crate::error::Classify for WriteError {
    fn kind(&self) -> crate::error::ErrorKind {
        crate::error::ErrorKind::Runtime
    }
}

/// PMTiles v3 magic number
const PMTILES_MAGIC: &[u8; 7] = b"PMTiles";
const PMTILES_VERSION: u8 = 3;

/// Tile type enumeration (byte 99 in header)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
#[non_exhaustive]
pub enum TileType {
    Unknown = 0,
    Mvt = 1,
    Png = 2,
    Jpeg = 3,
    Webp = 4,
    Avif = 5,
    /// MapLibre Tile (#823).
    Mlt = 6,
}

// Compression enum is now imported from crate::compression

/// The PMTiles v3 header's fixed on-disk size.
///
/// A reader that fetches the header before it knows anything else about the
/// archive — e.g. [`crate::archive_index::ArchiveIndex`] — needs exactly this
/// many bytes. See [`Header`] for the layout.
pub const HEADER_BYTES: usize = 127;

/// PMTiles v3 header (127 bytes)
///
/// Layout follows the spec exactly:
/// - Bytes 0-6: Magic "PMTiles"
/// - Byte 7: Version (3)
/// - Bytes 8-95: Offsets and lengths (8 u64s)
/// - Bytes 96-99: Flags (clustered, compression, type)
/// - Bytes 100-101: Zoom levels
/// - Bytes 102-117: Bounds (`min_lon`, `min_lat`, `max_lon`, `max_lat` as i32 * `10_000_000`)
/// - Bytes 118-126: Center (zoom, lon, lat)
///
/// Its on-disk size is fixed: [`HEADER_BYTES`].
#[derive(Debug, Clone)]
pub struct Header {
    pub root_dir_offset: u64,
    pub root_dir_length: u64,
    pub json_metadata_offset: u64,
    pub json_metadata_length: u64,
    pub leaf_dirs_offset: u64,
    pub leaf_dirs_length: u64,
    pub tile_data_offset: u64,
    pub tile_data_length: u64,
    pub addressed_tiles_count: u64,
    pub tile_entries_count: u64,
    pub tile_contents_count: u64,
    pub clustered: bool,
    pub internal_compression: Compression,
    pub tile_compression: Compression,
    pub tile_type: TileType,
    pub min_zoom: u8,
    pub max_zoom: u8,
    pub min_lon: f64,
    pub min_lat: f64,
    pub max_lon: f64,
    pub max_lat: f64,
    pub center_zoom: u8,
    pub center_lon: f64,
    pub center_lat: f64,
}

impl Default for Header {
    fn default() -> Self {
        Self {
            root_dir_offset: 127, // Immediately after header
            root_dir_length: 0,
            json_metadata_offset: 0,
            json_metadata_length: 0,
            leaf_dirs_offset: 0,
            leaf_dirs_length: 0,
            tile_data_offset: 0,
            tile_data_length: 0,
            addressed_tiles_count: 0,
            tile_entries_count: 0,
            tile_contents_count: 0,
            clustered: true,
            internal_compression: Compression::Gzip,
            tile_compression: Compression::Gzip,
            tile_type: TileType::Mvt,
            min_zoom: 0,
            max_zoom: 14,
            min_lon: -180.0,
            min_lat: -85.0,
            max_lon: 180.0,
            max_lat: 85.0,
            center_zoom: 0,
            center_lon: 0.0,
            center_lat: 0.0,
        }
    }
}

impl Header {
    /// Serialize header to exactly 127 bytes
    ///
    /// Position encoding follows the spec: multiply by 10,000,000 and store as i32 LE
    pub fn to_bytes(&self) -> [u8; 127] {
        let mut buf = [0u8; 127];

        // Magic (7 bytes) + Version (1 byte)
        buf[0..7].copy_from_slice(PMTILES_MAGIC);
        buf[7] = PMTILES_VERSION;

        // Offsets and lengths (8 bytes each, little-endian)
        buf[8..16].copy_from_slice(&self.root_dir_offset.to_le_bytes());
        buf[16..24].copy_from_slice(&self.root_dir_length.to_le_bytes());
        buf[24..32].copy_from_slice(&self.json_metadata_offset.to_le_bytes());
        buf[32..40].copy_from_slice(&self.json_metadata_length.to_le_bytes());
        buf[40..48].copy_from_slice(&self.leaf_dirs_offset.to_le_bytes());
        buf[48..56].copy_from_slice(&self.leaf_dirs_length.to_le_bytes());
        buf[56..64].copy_from_slice(&self.tile_data_offset.to_le_bytes());
        buf[64..72].copy_from_slice(&self.tile_data_length.to_le_bytes());

        // Tile counts
        buf[72..80].copy_from_slice(&self.addressed_tiles_count.to_le_bytes());
        buf[80..88].copy_from_slice(&self.tile_entries_count.to_le_bytes());
        buf[88..96].copy_from_slice(&self.tile_contents_count.to_le_bytes());

        // Clustered flag
        buf[96] = if self.clustered { 1 } else { 0 };

        // Compression and type
        buf[97] = self.internal_compression as u8;
        buf[98] = self.tile_compression as u8;
        buf[99] = self.tile_type as u8;

        // Zoom levels
        buf[100] = self.min_zoom;
        buf[101] = self.max_zoom;

        // Bounds: lon/lat as i32 * 10,000,000 (spec-compliant encoding)
        let encode_coord = |v: f64| -> [u8; 4] { ((v * 10_000_000.0) as i32).to_le_bytes() };

        buf[102..106].copy_from_slice(&encode_coord(self.min_lon));
        buf[106..110].copy_from_slice(&encode_coord(self.min_lat));
        buf[110..114].copy_from_slice(&encode_coord(self.max_lon));
        buf[114..118].copy_from_slice(&encode_coord(self.max_lat));

        // Center: zoom + lon/lat
        buf[118] = self.center_zoom;
        buf[119..123].copy_from_slice(&encode_coord(self.center_lon));
        buf[123..127].copy_from_slice(&encode_coord(self.center_lat));

        buf
    }
}

impl TileType {
    /// Parse a PMTiles spec byte code back into a tile type (byte 99).
    ///
    /// Returns `None` for codes outside the PMTiles v3 spec (0-6).
    #[doc(hidden)]
    pub fn from_code(code: u8) -> Option<Self> {
        match code {
            0 => Some(TileType::Unknown),
            1 => Some(TileType::Mvt),
            2 => Some(TileType::Png),
            3 => Some(TileType::Jpeg),
            4 => Some(TileType::Webp),
            5 => Some(TileType::Avif),
            6 => Some(TileType::Mlt),
            _ => None,
        }
    }
}

impl Header {
    /// Parse a PMTiles v3 header from the first 127 bytes of an archive.
    ///
    /// Inverse of [`Header::to_bytes`]; the read side of the pipeline (issue
    /// #112) uses this to locate directories and tile data. Fails on short
    /// input, bad magic, unsupported version, or out-of-spec compression /
    /// tile-type codes.
    ///
    /// # Errors
    ///
    /// Returns [`ArchiveError::Header`] in each of the cases above.
    ///
    /// # Panics
    ///
    /// Does not panic: every fixed-width field is read only after the length
    /// check has confirmed all 127 header bytes are present.
    pub fn from_bytes(bytes: &[u8]) -> Result<Header> {
        let err = |msg: String| Error::from(ArchiveError::Header(msg));
        if bytes.len() < 127 {
            return Err(err(format!(
                "file too short for PMTiles header: {} bytes (need 127)",
                bytes.len()
            )));
        }
        if &bytes[0..7] != PMTILES_MAGIC {
            return Err(err("bad magic: not a PMTiles archive".to_string()));
        }
        if bytes[7] != PMTILES_VERSION {
            return Err(err(format!(
                "unsupported PMTiles version {} (only v3 is supported)",
                bytes[7]
            )));
        }

        let read_u64 =
            |at: usize| u64::from_le_bytes(bytes[at..at + 8].try_into().expect("8-byte slice"));
        let read_coord = |at: usize| {
            f64::from(i32::from_le_bytes(
                bytes[at..at + 4].try_into().expect("4-byte slice"),
            )) / 10_000_000.0
        };

        // ---- Semantic validation (#417) -----------------------------------
        // Everything below drives later slices, tile-id math and allocation
        // sizes, and all of it is attacker-controlled in a foreign archive.
        // Nonsense is rejected here, once, rather than defended against at
        // every use. What is merely *sloppy* — a field nothing downstream
        // reads — is repaired and logged: rejecting it would lock out real
        // archives without protecting anything.
        // Code 0 is in the spec's range: it tells the reader to sniff the
        // codec from the bytes. No codec call here can do that, so refuse it
        // with a message that says the archive is legal, not corrupt (#396).
        let compression = |code: u8, field: &str| match Compression::from_code(code) {
            Some(Compression::Unknown) => Err(err(format!(
                "archive declares {field} compression 0 (unknown); \
                 tylertoo does not sniff compression"
            ))),
            Some(c) => Ok(c),
            None => Err(err(format!("invalid {field} compression code {code}"))),
        };
        let internal_compression = compression(bytes[97], "internal")?;
        let tile_compression = compression(bytes[98], "tile")?;
        let tile_type = TileType::from_code(bytes[99])
            .ok_or_else(|| err(format!("invalid tile type code {}", bytes[99])))?;

        let (raw_min_zoom, max_zoom, raw_center_zoom) = (bytes[100], bytes[101], bytes[118]);
        // `max_zoom` is load-bearing: `max_expanded_entries` sizes the
        // directory-walk budget from it, and a zoom past z31 has no tile-id
        // space at all. That one is an error.
        if max_zoom > MAX_TILE_ID_ZOOM {
            return Err(err(format!(
                "max zoom {max_zoom} is past z{MAX_TILE_ID_ZOOM}, \
                 the deepest zoom a PMTiles tile id can address"
            )));
        }
        // `min_zoom` and `center_zoom` are not: nothing in the decode,
        // pyramid-merge or export path reads either. They are display
        // metadata, and plenty of real archives carry a sloppy value for
        // them (a merged or hand-edited header, a `min_zoom` left at the
        // source's rather than the archive's). Clamp and say so.
        let min_zoom = if raw_min_zoom > max_zoom {
            log::warn!(
                "PMTiles header declares min zoom {raw_min_zoom} deeper than max zoom \
                 {max_zoom}; reading it as z{max_zoom}"
            );
            max_zoom
        } else {
            raw_min_zoom
        };
        // A center *deeper* than the archive goes nowhere; a center zoom of 0
        // is the near-universal "unset" value even in archives that start at
        // z5, so only the upper end is touched.
        let center_zoom = if raw_center_zoom > max_zoom {
            log::warn!(
                "PMTiles header declares center zoom {raw_center_zoom} deeper than max zoom \
                 {max_zoom}; reading it as z{max_zoom}"
            );
            max_zoom
        } else {
            raw_center_zoom
        };

        // Section bounds. How they compare to the *file* size is checked by
        // the callers that know it (a header may legitimately be parsed from
        // the first 127 bytes of a range request); what can be said here is
        // that no section may wrap u64.
        let root_dir_offset = read_u64(8);
        let root_dir_length = read_u64(16);
        let json_metadata_offset = read_u64(24);
        let json_metadata_length = read_u64(32);
        let leaf_dirs_offset = read_u64(40);
        let leaf_dirs_length = read_u64(48);
        let tile_data_offset = read_u64(56);
        let tile_data_length = read_u64(64);
        for (what, offset, length) in [
            ("root directory", root_dir_offset, root_dir_length),
            ("JSON metadata", json_metadata_offset, json_metadata_length),
            ("leaf directories", leaf_dirs_offset, leaf_dirs_length),
            ("tile data", tile_data_offset, tile_data_length),
        ] {
            if offset.checked_add(length).is_none() {
                return Err(err(format!(
                    "{what} section at offset {offset} with length {length} overflows u64"
                )));
            }
        }

        Ok(Header {
            root_dir_offset,
            root_dir_length,
            json_metadata_offset,
            json_metadata_length,
            leaf_dirs_offset,
            leaf_dirs_length,
            tile_data_offset,
            tile_data_length,
            addressed_tiles_count: read_u64(72),
            tile_entries_count: read_u64(80),
            tile_contents_count: read_u64(88),
            clustered: bytes[96] == 1,
            internal_compression,
            tile_compression,
            tile_type,
            min_zoom,
            max_zoom,
            min_lon: read_coord(102),
            min_lat: read_coord(106),
            max_lon: read_coord(110),
            max_lat: read_coord(114),
            center_zoom,
            center_lon: read_coord(119),
            center_lat: read_coord(123),
        })
    }
}

/// Highest zoom a `u64` PMTiles tile id can address.
///
/// The cumulative Hilbert id at zoom `z` needs `4^z` of headroom, so z31
/// (`4^31 = 2^62`) is the last zoom that fits (#371). This is the *addressing*
/// limit of the format, deliberately one notch above what tylertoo will write
/// ([`crate::tile::MAX_ZOOM`]): the writer's cap is a validation decision, this
/// one is arithmetic.
pub const MAX_TILE_ID_ZOOM: u8 = 31;

/// Convert tile coordinates (z, x, y) to a `TileID` for PMTiles
///
/// Uses Hilbert curve ordering for spatial locality. The tile ID is a cumulative
/// position on the series of Hilbert curves starting at zoom level 0.
///
/// Examples from spec:
/// - Z=0, X=0, Y=0 → TileID=0
/// - Z=1, X=0, Y=0 → TileID=1
/// - Z=1, X=0, Y=1 → TileID=2
/// - Z=1, X=1, Y=1 → TileID=3
/// - Z=1, X=1, Y=0 → TileID=4
/// - Z=2, X=0, Y=0 → TileID=5
pub fn tile_id(z: u8, x: u32, y: u32) -> u64 {
    if z == 0 {
        return 0;
    }
    // #371: the cumulative base is `sum(4^i for i in 0..z)`, and `4^z`
    // overflows u64 at z32 — a debug panic, a wrapped id in release. z32 is
    // also past what a u64 tile id can address at all, so an out-of-range zoom
    // returns a sentinel beyond the z31 address space rather than a plausible
    // but wrong id: `tile_id_to_zxy` rejects it. Write paths never reach this —
    // `tile::MAX_ZOOM` is enforced at options validation.
    if z > MAX_TILE_ID_ZOOM {
        return u64::MAX;
    }
    crate::tile::hilbert_zoom_base(z) + xy_to_hilbert(z, x, y)
}

/// [`tile_id`] for the writer paths: an out-of-range zoom is an error, not a
/// sentinel (#371).
///
/// `tile_id` returns `u64::MAX` past [`MAX_TILE_ID_ZOOM`] so that a *reading*
/// caller gets an id that cannot decode. A writer must not store that: every
/// tile added above the ceiling would collide on the same directory entry and
/// `finalize` would happily produce an archive addressing one impossible tile.
/// The `add_tile*` family already returns [`std::io::Result`], so the zoom is
/// rejected there — before the id is computed, before any bytes are written.
///
/// So is a tile outside its zoom's `2^z x 2^z` grid: the Hilbert index sizes
/// its curve from `x | y`, so such a tile gets the id of a tile at a deeper
/// zoom and would overwrite that tile's directory entry.
fn checked_tile_id(z: u8, x: u32, y: u32) -> std::io::Result<u64> {
    if z > MAX_TILE_ID_ZOOM {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!(
                "zoom {z} has no PMTiles tile id: the cumulative Hilbert id is u64, \
                 so z{MAX_TILE_ID_ZOOM} is the highest addressable zoom (tylertoo \
                 writes at most z{}) (#371)",
                crate::tile::MAX_ZOOM
            ),
        ));
    }
    if u64::from(x | y) >= 1u64 << z {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("tile {z}/{x}/{y} is outside the zoom {z} grid (x and y must be < 2^{z})"),
        ));
    }
    Ok(tile_id(z, x, y))
}

/// Hilbert index of tile `(x, y)` within zoom `z`: its position on that
/// zoom's curve, the order PMTiles numbers tiles in.
///
/// #371: both callers bound `z` before calling in (`tile_id` returns its
/// out-of-range sentinel first, and `crate::tile::node_id_range` (#506)
/// carries the same assert and clamp on its `target_z`). The assert restates
/// that contract here, and the clamp keeps a release build total rather than
/// handing `fast_hilbert` an order past the u64 address space.
pub(crate) fn xy_to_hilbert(z: u8, x: u32, y: u32) -> u64 {
    debug_assert!(z <= MAX_TILE_ID_ZOOM, "tile_id must bound z first (#371)");
    fast_hilbert::xy2h(x, y, z.min(MAX_TILE_ID_ZOOM))
}

/// Inverse of [`xy_to_hilbert`]: the tile at Hilbert index `d` within zoom
/// `z`.
fn hilbert_d2xy(z: u8, d: u64) -> (u32, u32) {
    fast_hilbert::h2xy(d, z)
}

/// Hard ceiling on how many tiles one directory walk may expand to (#417).
///
/// **The number this picks is a peak-memory target, not an address count.**
/// Each expanded entry costs tens of bytes of reader state — 32 bytes for a
/// `TileRef` in `crate::decode`, more for a `BTreeMap` node in the pyramid
/// merge — and both are held for the whole walk. 2^26 entries is therefore
/// about 2.1 GB of `TileRef` (more in the merge): heavy, but a bound a real
/// machine survives, chosen so that no header value can turn a kilobyte of
/// directory into tens of gigabytes of resident memory.
///
/// It deliberately does *not* track the archive's address space. A fully
/// dense z0-z14 pyramid addresses ~3.6e8 tiles, so `max_zoom = 14` — an
/// entirely ordinary header byte — would otherwise license 8.6 GB here. The
/// ceiling cannot be much tighter, though: a *legitimate* planet-scale band
/// (land-covering features at z13 is tens of millions of tiles) must still
/// merge, so the constant sits above real archives and below the attack.
///
/// [`max_expanded_entries`] takes this and the archive's own address space,
/// whichever is smaller.
pub const MAX_EXPANDED_TILE_ENTRIES: u64 = 1 << 26;

/// Bytes [`StreamingPmtilesWriter`]'s final packed assembly copies per step
/// when it consumes the spool back to front: the most the spool and the
/// output hold twice at any moment, and the copy's buffer in memory.
const SPOOL_COPY_CHUNK: u64 = 4 << 20;

/// Hard ceiling on how many leaf directories one walk may visit (#417).
///
/// [`MAX_EXPANDED_TILE_ENTRIES`] bounds the entries a walk accumulates, but
/// an empty leaf costs nothing against that budget while still costing a
/// bounded-but-real decompression (up to
/// [`crate::compression::MAX_INTERNAL_BYTES`]) and a transient `DirEntry`
/// allocation. A root full of pointers at the same leaf body is a ~50 KB
/// file that would otherwise keep a reader busy for as long as the pointers
/// last. One huge leaf and a million tiny ones are separate attacks, so this
/// is a separate cap.
///
/// 16384 tracks the entry budget: this writer partitions leaves at
/// `INITIAL_LEAF_SIZE` (4096) entries apiece, so 16384 leaves address the
/// same 67M tiles [`MAX_EXPANDED_TILE_ENTRIES`] admits — a sanely packed
/// archive exhausts both budgets together rather than tripping the leaf cap
/// while entries remain.
pub const MAX_LEAF_DIRECTORIES: usize = 16384;

/// Number of tile ids addressable at or above `max_zoom`'s pyramid: the sum
/// of `4^z` for `z` in `0..=max_zoom` (saturating at `u64::MAX`), which is
/// also the first tile id of zoom `max_zoom + 1`.
pub(crate) fn tile_address_space(max_zoom: u8) -> u64 {
    (0..=max_zoom.min(MAX_TILE_ID_ZOOM))
        .try_fold(0u64, |acc, z| acc.checked_add(1u64 << (2 * u32::from(z))))
        .unwrap_or(u64::MAX)
}

/// How many tiles a directory walk over `header`'s archive may expand to.
///
/// Two bounds, whichever is tighter: the archive cannot address more tiles
/// than its own zoom range holds, and no archive worth reading expands past
/// [`MAX_EXPANDED_TILE_ENTRIES`]. Both operands are derived from the header,
/// which [`Header::from_bytes`] has already range-checked.
///
/// Safe on a hand-built [`Header`] that never went through
/// [`Header::from_bytes`] as well: `tile_address_space` clamps `max_zoom`
/// to [`MAX_TILE_ID_ZOOM`] itself, and the `min` with
/// [`MAX_EXPANDED_TILE_ENTRIES`] means the result is bounded whatever
/// `max_zoom` says.
pub fn max_expanded_entries(header: &Header) -> u64 {
    tile_address_space(header.max_zoom).min(MAX_EXPANDED_TILE_ENTRIES)
}

/// How many tiles `header`'s archive can address at all: its zoom range's
/// whole address space, with no [`MAX_EXPANDED_TILE_ENTRIES`] cap.
///
/// The budget for a walk that keeps runs as runs (one directory entry costs
/// O(1) however many tiles it covers), such as [`ArchiveIndex::tile_id_range`]
/// and [`ArchiveIndex::runs`]. Disjoint runs inside the archive's zoom range
/// cannot sum past it, so a run total beyond it is a corrupt or hostile
/// directory. A walk that expands runs per tile spends
/// [`max_expanded_entries`] instead: a legitimate land/ocean archive at z14
/// addresses hundreds of millions of tiles, past that cap but well inside
/// this one.
///
/// [`ArchiveIndex::tile_id_range`]: crate::archive_index::ArchiveIndex::tile_id_range
/// [`ArchiveIndex::runs`]: crate::archive_index::ArchiveIndex::runs
pub fn max_addressable_tiles(header: &Header) -> u64 {
    tile_address_space(header.max_zoom)
}

/// Convert a PMTiles `TileID` back to tile coordinates (z, x, y).
///
/// Inverse of [`tile_id`]. Supports zoom levels 0-31 (the range a u64
/// cumulative Hilbert ID can address); returns an error for IDs beyond z31.
///
/// # Errors
///
/// Returns [`ArchiveError::TileIdOutOfRange`] if `id` lies beyond the zoom 31 address
/// space.
pub fn tile_id_to_zxy(id: u64) -> Result<(u8, u32, u32)> {
    let mut acc: u64 = 0;
    for z in 0u8..=MAX_TILE_ID_ZOOM {
        let num = 1u64 << (2 * u64::from(z));
        if id - acc < num {
            let (x, y) = hilbert_d2xy(z, id - acc);
            return Ok((z, x, y));
        }
        acc += num;
    }
    Err(ArchiveError::TileIdOutOfRange { id }.into())
}

// ============================================================================
// Task 8: Directory Encoding
// ============================================================================

/// A directory entry pointing to tile data
///
/// In PMTiles, directories are columnar: all `tile_ids` are stored together,
/// then all `run_lengths`, then all lengths, then all offsets.
#[derive(Debug, Clone)]
pub struct DirEntry {
    pub tile_id: u64,
    pub offset: u64,
    pub length: u32,
    pub run_length: u32, // Number of consecutive tiles with same data (0 = leaf directory)
}

/// Encode a u64 as a varint (protobuf-style, little-endian)
///
/// Each byte uses 7 bits for data, MSB indicates continuation.
pub fn encode_varint(mut value: u64, buf: &mut Vec<u8>) {
    while value >= 0x80 {
        buf.push((value as u8) | 0x80);
        value >>= 7;
    }
    buf.push(value as u8);
}

/// Decode a varint from bytes
///
/// Returns (value, `bytes_consumed`) or None if invalid/incomplete.
///
/// Only the canonical encoding is accepted (#417). A u64 varint is at most
/// ten bytes, and the tenth carries exactly one payload bit: `shift` is 63
/// there, so bits 1-6 of `byte & 0x7f` would be shifted straight out of the
/// register. Silently wrapping means an attacker picks any value they like
/// and the reader sees a plausible small one instead — an offset, a length
/// or a tile id that passed no check the caller believes it passed.
pub fn decode_varint(data: &[u8]) -> Option<(u64, usize)> {
    let mut result: u64 = 0;
    let mut shift = 0;
    for (i, &byte) in data.iter().enumerate() {
        if shift == 63 && byte & 0x7f > 1 {
            return None; // Non-canonical: the tenth byte's high bits do not fit a u64.
        }
        result |= ((byte & 0x7f) as u64) << shift;
        if byte & 0x80 == 0 {
            return Some((result, i + 1));
        }
        shift += 7;
        if shift >= 64 {
            return None; // Overflow
        }
    }
    None
}

/// Encode directory entries in PMTiles columnar format with delta encoding
///
/// Format: count, `delta_tile_ids`[], `run_lengths`[], lengths[], offsets[]
/// All values are varints. Tile IDs use simple delta encoding.
///
/// Offset encoding follows the PMTiles v3 spec:
/// - If offset equals expected position (contiguous), encode as 0
/// - Otherwise, encode as offset + 1
///
/// This allows efficient representation of contiguous tile data (common case).
pub fn encode_directory(entries: &[DirEntry]) -> Vec<u8> {
    let mut buf = Vec::new();

    // Number of entries
    encode_varint(entries.len() as u64, &mut buf);

    if entries.is_empty() {
        return buf;
    }

    // Delta-encoded tile IDs
    let mut last_id = 0u64;
    for entry in entries {
        encode_varint(entry.tile_id - last_id, &mut buf);
        last_id = entry.tile_id;
    }

    // Run lengths
    for entry in entries {
        encode_varint(entry.run_length as u64, &mut buf);
    }

    // Lengths
    for entry in entries {
        encode_varint(entry.length as u64, &mut buf);
    }

    // Offset encoding per PMTiles v3 spec:
    // - For contiguous entries (offset == expected_offset): encode 0
    // - Otherwise: encode offset + 1
    let mut expected_offset = 0u64;
    for (i, entry) in entries.iter().enumerate() {
        let is_contiguous = i > 0 && entry.offset == expected_offset;
        if is_contiguous {
            encode_varint(0, &mut buf);
        } else {
            encode_varint(entry.offset + 1, &mut buf);
        }

        // Update expected offset for next entry. The spec's contiguity rule
        // applies to every entry, leaf pointers (run_length == 0) included:
        // their `length` is the compressed leaf size and leaves are laid out
        // back to back in the leaf section (#377).
        expected_offset = entry.offset + entry.length as u64;
    }

    buf
}

/// Decode directory entries from PMTiles columnar format
///
/// This is the inverse of `encode_directory`, used for reading and testing.
pub fn decode_directory(data: &[u8]) -> Option<Vec<DirEntry>> {
    let mut offset = 0;

    // Number of entries
    let (count, consumed) = decode_varint(&data[offset..])?;
    offset += consumed;

    if count == 0 {
        return Some(Vec::new());
    }

    // The count is an archive-controlled varint and it sizes an allocation,
    // so it is checked against what the body could possibly hold rather than
    // trusted (#397): every entry contributes at least one varint byte to
    // each of the four columns.
    let count = usize::try_from(count).ok()?;
    if count > (data.len() - offset) / 4 {
        return None;
    }

    let mut entries = Vec::with_capacity(count);

    // Decode delta-encoded tile IDs
    let mut last_id = 0u64;
    for _ in 0..count {
        let (delta, consumed) = decode_varint(&data[offset..])?;
        offset += consumed;
        // Both operands come from the archive: a wrapping sum would land the
        // entry on an unrelated (and in-bounds-looking) tile id.
        last_id = last_id.checked_add(delta)?;
        entries.push(DirEntry {
            tile_id: last_id,
            offset: 0,
            length: 0,
            run_length: 0,
        });
    }

    // Decode run lengths
    for entry in entries.iter_mut() {
        let (run_length, consumed) = decode_varint(&data[offset..])?;
        offset += consumed;
        // Truncating here would turn a 2^32 run length into 0 — a *leaf
        // pointer* — and the walker would then slice tile bytes as a
        // directory.
        entry.run_length = u32::try_from(run_length).ok()?;
    }

    // Decode lengths
    for entry in entries.iter_mut() {
        let (length, consumed) = decode_varint(&data[offset..])?;
        offset += consumed;
        // Likewise: 2^32 + 10 must not quietly become a 10-byte read.
        entry.length = u32::try_from(length).ok()?;
    }

    // Decode offsets (with contiguous encoding)
    let mut expected_offset = 0u64;
    for (i, entry) in entries.iter_mut().enumerate() {
        let (encoded_offset, consumed) = decode_varint(&data[offset..])?;
        offset += consumed;

        if encoded_offset == 0 && i > 0 {
            // Contiguous: use expected offset
            entry.offset = expected_offset;
        } else {
            // Explicit offset (stored as offset + 1)
            entry.offset = encoded_offset.saturating_sub(1);
        }

        // Update expected offset for next entry — for leaf pointers too.
        // tippecanoe and go-pmtiles encode every leaf after the first as
        // contiguous; gating this on run_length > 0 resolved them all to
        // offset 0 and `decode` failed with "incomplete deflate stream" (#377).
        // Both operands come from the archive, so the sum is checked.
        expected_offset = entry.offset.checked_add(u64::from(entry.length))?;
    }

    Some(entries)
}

/// Read every addressed directory entry out of a PMTiles archive's raw
/// bytes: the root directory, with any leaf directory it points at expanded
/// inline.
///
/// Entries come back in the order the root directory stores them, which is
/// ascending tile id — the same order [`StreamingPmtilesWriter::entries_are_clustered`]
/// walks, so a caller comparing the two notions of "clustered" is comparing
/// like with like.
///
/// Bounded by two independent budgets (#417), mirroring the walk
/// [`crate::pyramid::BandArchive::open`] used to perform inline before this
/// was extracted: total expanded entries
/// ([`max_expanded_entries`]) and leaf-directory count
/// ([`MAX_LEAF_DIRECTORIES`]), since one huge leaf and a million tiny ones
/// are different attacks. Multi-level leaf directories (a leaf pointing at
/// another leaf) are rejected rather than silently mis-parsed as tiles — the
/// spec allows arbitrary depth, but no writer here produces more than one
/// level.
pub(crate) fn read_all_entries(bytes: &[u8], header: &Header) -> Result<Vec<DirEntry>> {
    read_all_entries_from(&bytes, header)
}

/// Where [`read_all_entries_from`] gets the bytes it needs.
///
/// A whole archive in memory (`&[u8]`) and a `File` read by offset
/// ([`crate::archive_index::ArchiveIndex`]) answer this identically, which is
/// the point: the directory walk — and every ceiling and error message #417
/// put on it — is written once and both readers inherit it. Only the *four*
/// ranges a walk actually touches (root dir, each leaf dir) are ever fetched,
/// so the file-backed source never materializes tile data.
///
/// Callers bounds-check `offset + len` against [`Self::total_len`] before
/// calling, so an implementation may assume the range is in bounds.
pub(crate) trait ArchiveBytes {
    /// The archive's total size in bytes.
    fn total_len(&self) -> u64;
    /// `len` bytes at `offset`, borrowed when the source already holds them.
    fn read_range(&self, offset: usize, len: usize) -> Result<std::borrow::Cow<'_, [u8]>>;
}

impl ArchiveBytes for &[u8] {
    fn total_len(&self) -> u64 {
        self.len() as u64
    }

    fn read_range(&self, offset: usize, len: usize) -> Result<std::borrow::Cow<'_, [u8]>> {
        Ok(std::borrow::Cow::Borrowed(&self[offset..offset + len]))
    }
}

/// Why [`walk_directories`] refused an archive's directories.
///
/// Structured so each reader reports in its own error type without a second
/// walk: [`read_all_entries_from`] folds it into [`Error`], and `decode`
/// keeps its typed `Decompress` / `InvalidArchive` errors.
#[derive(Debug)]
pub(crate) enum DirWalkError {
    /// A directory section did not decompress.
    Decompress {
        /// `root directory` or `leaf directory`.
        what: &'static str,
        /// The section's absolute byte offset.
        offset: u64,
        /// The section's stored length.
        length: u64,
        /// The decompressor's error.
        source: std::io::Error,
    },
    /// Reading a section from the source failed.
    Read(Error),
    /// Any other refusal, as a message.
    Invalid(String),
}

impl std::fmt::Display for DirWalkError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DirWalkError::Decompress {
                what,
                offset,
                length,
                source,
            } => write!(
                f,
                "failed to decompress {what} at byte offset {offset} ({length} bytes): {source}"
            ),
            DirWalkError::Read(e) => write!(f, "{e}"),
            DirWalkError::Invalid(m) => f.write_str(m),
        }
    }
}

/// [`read_all_entries`] over any [`ArchiveBytes`] source.
pub(crate) fn read_all_entries_from<S: ArchiveBytes + ?Sized>(
    src: &S,
    header: &Header,
) -> Result<Vec<DirEntry>> {
    walk_directories(src, header).map_err(|e| match e {
        DirWalkError::Read(e) => e,
        DirWalkError::Decompress {
            what,
            offset,
            length,
            source,
        } => ArchiveError::DirectoryDecompress {
            what,
            offset,
            length,
            error: source,
        }
        .into(),
        DirWalkError::Invalid(m) => ArchiveError::Directory(m).into(),
    })
}

/// The one PMTiles directory walk (#417, #510, #779): the root directory,
/// then each leaf it points at, into one list of entries in ascending
/// tile-id order, run lengths unexpanded.
///
/// Every reader goes through this — [`crate::archive_index::ArchiveIndex`]
/// (the pyramid merge), the in-memory band reader and `decode` — so each
/// ceiling and check is written once:
///
/// - a section's declared length is capped at [`MAX_INTERNAL_BYTES`] before
///   anything is allocated for it, and must lie inside the file;
/// - a leaf pointer must lie inside the leaf-directory section, not merely
///   inside the file;
/// - accumulated entries are bounded by [`max_expanded_entries`], and the
///   number of leaves visited by [`MAX_LEAF_DIRECTORIES`], since one huge
///   leaf and a million tiny ones are different attacks;
/// - a leaf pointing at another leaf is refused rather than read as a tile
///   (the spec allows deeper directories; no writer here produces them).
pub(crate) fn walk_directories<S: ArchiveBytes + ?Sized>(
    src: &S,
    header: &Header,
) -> std::result::Result<Vec<DirEntry>, DirWalkError> {
    let invalid = DirWalkError::Invalid;
    let section = |offset: u64,
                   length: u64,
                   what: &str|
     -> std::result::Result<std::borrow::Cow<'_, [u8]>, DirWalkError> {
        // #417, extended in #510: the declared length is checked against the
        // internal-section ceiling BEFORE anything is allocated. Bounding it
        // by the file's own length is no bound at all for a file-backed
        // source — a header claiming a 256 MiB root directory made a reader
        // allocate 256 MiB per archive, and a merge opens every shard at
        // once. The section is decompressed under the same ceiling anyway,
        // so a compressed body larger than it cannot be a directory.
        if length > MAX_INTERNAL_BYTES {
            return Err(invalid(format!(
                "{what} claims {length} bytes, which exceeds the {MAX_INTERNAL_BYTES}-byte \
                 ceiling on an archive's internal sections"
            )));
        }
        // Both come from the archive; an `as usize` truncation on a 32-bit
        // target would turn a wild offset into a plausible in-range one.
        let start =
            usize::try_from(offset).map_err(|_| invalid(format!("{what} offset overflow")))?;
        let len =
            usize::try_from(length).map_err(|_| invalid(format!("{what} length overflow")))?;
        start
            .checked_add(len)
            .filter(|&end| u64::try_from(end).is_ok_and(|end| end <= src.total_len()))
            .ok_or_else(|| invalid(format!("{what} extends past end of file")))?;
        src.read_range(start, len).map_err(DirWalkError::Read)
    };
    let directory = |offset: u64,
                     length: u64,
                     what: &'static str|
     -> std::result::Result<Vec<DirEntry>, DirWalkError> {
        let raw = section(offset, length, what)?;
        let plain =
            compression::decompress_capped(&raw, header.internal_compression, MAX_INTERNAL_BYTES)
                .map_err(|source| DirWalkError::Decompress {
                what,
                offset,
                length,
                source,
            })?;
        decode_directory(&plain).ok_or_else(|| {
            invalid(format!(
                "undecodable {what} at byte offset {offset} ({length} bytes)"
            ))
        })
    };
    // An entry's range must lie inside the section it is relative to, not
    // merely inside the file: a leaf pointer aimed at the tile data would
    // otherwise be parsed as a directory (#417).
    let within =
        |offset: u64, length: u64, section_len: u64, what: &str| match offset.checked_add(length) {
            Some(end) if end <= section_len => Ok(()),
            _ => Err(invalid(format!(
                "{what} at {offset} ({length} bytes) extends past its {section_len}-byte section"
            ))),
        };

    let root = directory(
        header.root_dir_offset,
        header.root_dir_length,
        "root directory",
    )?;
    let entry_limit = max_expanded_entries(header);
    let mut entry_budget = entry_limit;
    let mut leaves_visited = 0usize;
    let too_many_entries = || {
        invalid(format!(
            "directory entries across this archive's directories exceed its limit of \
             {entry_limit} entries"
        ))
    };

    let mut entries = Vec::new();
    for e in root {
        if e.run_length != 0 {
            entry_budget = entry_budget.checked_sub(1).ok_or_else(too_many_entries)?;
            entries.push(e);
            continue;
        }
        leaves_visited += 1;
        if leaves_visited > MAX_LEAF_DIRECTORIES {
            return Err(invalid(format!(
                "archive's root directory points at more than {MAX_LEAF_DIRECTORIES} leaf \
                 directories"
            )));
        }
        within(
            e.offset,
            u64::from(e.length),
            header.leaf_dirs_length,
            "leaf directory",
        )?;
        // Base and entry offset both come from the archive, so the sum is
        // checked rather than wrapped into a plausible-looking one.
        let leaf_at = header
            .leaf_dirs_offset
            .checked_add(e.offset)
            .ok_or_else(|| invalid("leaf directory offset overflow".to_string()))?;
        let leaf = directory(leaf_at, u64::from(e.length), "leaf directory")?;
        // Spent before the entries are kept, not after: a root full of
        // pointers at one 16 MiB leaf body is a ~50 KB file that would
        // otherwise accumulate entries until the process died.
        entry_budget = entry_budget
            .checked_sub(leaf.len() as u64)
            .ok_or_else(too_many_entries)?;
        // run_length 0 inside a leaf is a second-level leaf pointer. The spec
        // allows arbitrarily deep directories; this reader handles one level,
        // and falling through would emit directory bytes as a tile.
        if leaf.iter().any(|inner| inner.run_length == 0) {
            return Err(invalid(
                "multi-level leaf directories are not supported".to_string(),
            ));
        }
        entries.extend(leaf);
    }

    Ok(entries)
}

/// Whether directory entries, in the order a reader walks them (ascending
/// tile id), obey the PMTiles v3 "clustered" contract.
///
/// Enforces the rule go-pmtiles' `verify` *intends* for a clustered archive:
/// walking entries in order with a high-water mark on how far into the
/// tile-data section has been read, each entry's offset must either extend
/// that mark (`offset == end`, a freshly written tile) or exactly match an
/// offset already seen earlier in the walk *with the same length* (a
/// deduplication back-reference to a whole prior tile — legal in a
/// clustered archive, since a reader that already streamed those bytes can
/// just reuse them verbatim). Anything else — an offset ahead of the mark,
/// a back-reference into the *middle* of an earlier tile rather than its
/// exact start, or one that claims a different number of bytes than the
/// tile it points at — means a client streaming tile data in directory
/// order would have to seek backwards past unread bytes, forwards over a
/// gap, or land mid-tile or past a tile's end, which is exactly what
/// "clustered" promises never happens.
///
/// # Relationship to go-pmtiles
///
/// The shipped go-pmtiles clustered check is **inert**: `pmtiles/verify.go:111`
/// does `offsets.Add(e.Offset)` for *every* entry before the
/// `!offsets.Contains(e.Offset)` test at `pmtiles/verify.go:126-133`, so by
/// the time the guarded branch is reached the current entry's own offset is
/// always already in the set and the `e.Offset != currentOffset` complaint
/// can never fire. Even if it did, it is a `logger.Printf` warning, not an
/// error. So this predicate is not a port of what go-pmtiles *does* — it is
/// the rule go-pmtiles is written to express, actually enforced.
///
/// The seen-set is also populated differently on purpose: go-pmtiles adds
/// every entry's offset, this adds only fresh appends. The two are
/// equivalent for the test that matters, because a legal back-reference
/// points at an offset that was already appended (and therefore already
/// seen), and an illegal one is exactly the case go-pmtiles' unconditional
/// `Add` masks.
pub(crate) fn offsets_are_clustered(entries: impl IntoIterator<Item = (u64, u64)>) -> bool {
    let mut end = 0u64;
    // offset -> length of the tile appended at that offset. The length is
    // tracked, not just the offset, so a back-reference must name a whole
    // prior tile rather than a prefix or an overrun of one.
    let mut seen: HashMap<u64, u64> = HashMap::new();
    for (offset, length) in entries {
        if offset == end {
            seen.insert(offset, length);
            end = end.saturating_add(length);
        } else if seen.get(&offset) == Some(&length) {
            // dedup back-reference to an exact previously-seen entry offset
            // *and* its exact length; `end` unchanged
        } else {
            return false;
        }
    }
    true
}

/// Whether the PMTiles archive at `path` is genuinely clustered, independent
/// of what its header claims.
///
/// Re-derives the same `offsets_are_clustered` predicate
/// `StreamingPmtilesWriter::entries_are_clustered` uses when it stamps the
/// header, but from the bytes actually on disk via `read_all_entries` —
/// so a writer bug that sets the flag wrong cannot also fool this check by
/// sharing its assumptions. Intended for tests and tooling (a go-pmtiles
/// `verify`-alike), not the write path itself.
///
/// On top of the ordering predicate this also checks the two archive-level
/// invariants go-pmtiles `verify` enforces around it, because an archive
/// that fails either is one the tool rejects outright:
///
/// * every entry lies inside the tile-data section —
///   `offset + length <= header.tile_data_length` (`pmtiles/verify.go:122-124`);
/// * `header.tile_contents_count` equals the number of *distinct* offsets
///   the directory references (`pmtiles/verify.go:148-150`, a hard error
///   there). This is what catches a writer that stored the same content
///   twice and left one copy unreferenced.
///
/// # Errors
///
/// Returns an error if the file cannot be read, its header does not parse, or
/// its directories cannot be read.
pub fn verify_clustered(path: &Path) -> Result<bool> {
    let bytes = std::fs::read(path).map_err(|error| ArchiveError::Read {
        path: path.to_path_buf(),
        error,
    })?;
    let header = Header::from_bytes(&bytes)?;
    let entries = read_all_entries(&bytes, &header)?;

    // Every entry must lie wholly inside the tile-data section. `checked_add`
    // so an offset/length pair that wraps u64 fails rather than aliasing a
    // small in-range end.
    for e in &entries {
        match e.offset.checked_add(u64::from(e.length)) {
            Some(end) if end <= header.tile_data_length => {}
            _ => return Ok(false),
        }
    }

    // The header's stored-blob count must match the directory's distinct
    // referenced offsets: a mismatch means bytes in the tile-data section
    // that nothing points at (or a miscount), which go-pmtiles hard-errors.
    let distinct_offsets: HashSet<u64> = entries.iter().map(|e| e.offset).collect();
    if distinct_offsets.len() as u64 != header.tile_contents_count {
        return Ok(false);
    }

    Ok(offsets_are_clustered(
        entries.iter().map(|e| (e.offset, u64::from(e.length))),
    ))
}

// ============================================================================
// Leaf Directory Support (Issue #88)
// ============================================================================

/// Maximum size for root directory to fit in initial 16KB HTTP range request.
/// PMTiles header is 127 bytes, leaving 16384 - 127 = 16257 bytes for root directory.
const MAX_ROOT_DIR_BYTES: usize = 16384 - 127;

/// Bytes a **tail-layout** archive reserves up front for its header and root
/// directory (#459), zero-padded to the boundary.
///
/// 16,384 is not a round number picked for looks. It is the initial range
/// request every PMTiles client makes, the budget `MAX_ROOT_DIR_BYTES`
/// already sizes the root against — and, decisively, the *only* padding
/// go-pmtiles' `verify` tolerates. `verify.go` (v1.31.2, L84-89) accepts a
/// file whose length equals either
///
/// ```text
/// 127 + root + metadata + leaves + tile_data        // the packed layout
/// 16384     + metadata + leaves + tile_data         // this one
/// ```
///
/// and rejects everything else, so an archive may have slack *here* and
/// nowhere else. That is what makes the tail layout possible: tile data can
/// start at a fixed offset known before the first tile is written, which is
/// what lets a checkpoint rewrite only the prefix and the tail instead of
/// re-copying every tile byte.
pub const TAIL_LAYOUT_PREFIX_BYTES: u64 = 16384;

/// How many bodies past the first one [`StreamingPmtilesWriter`] keeps
/// offering for dedup under one hash (#531).
///
/// A hash hit costs a byte compare against each body stored under that hash
/// with the candidate's length, and a compare can cost a spool read. Chance
/// collisions never come near this bound. A shard author who builds xxh3-64
/// collisions on purpose could otherwise make each new body scan every
/// earlier one, so N crafted tiles would cost N² reads. A body past the bound
/// is stored, and its repeats are stored again rather than deduplicated.
const MAX_COLLIDING_BODIES: usize = 8;

/// Initial leaf size when partitioning entries (matches tippecanoe)
const INITIAL_LEAF_SIZE: usize = 4096;

/// Result of building root and leaf directories
#[derive(Debug)]
pub struct DirectoryLayout {
    /// Compressed root directory (may contain leaf pointers or direct tile entries)
    pub root_bytes: Vec<u8>,
    /// Compressed leaf directories concatenated (empty if no leaves needed)
    pub leaves_bytes: Vec<u8>,
    /// Number of leaf directories (0 if all entries fit in root)
    pub num_leaves: usize,
}

/// Build leaf directories by partitioning entries into chunks.
///
/// Each chunk becomes a leaf directory. The root directory contains
/// pointers to these leaves (entries with `run_length=0`).
///
/// # Arguments
/// * `entries` - All tile directory entries
/// * `leaf_size` - Number of entries per leaf directory
/// * `compression` - Compression algorithm to use
fn build_root_leaves(
    entries: &[DirEntry],
    leaf_size: usize,
    compression: Compression,
) -> std::io::Result<DirectoryLayout> {
    let mut root_entries = Vec::new();
    let mut leaves_bytes = Vec::new();
    let mut num_leaves = 0;

    // Partition entries into leaf directories
    for chunk in entries.chunks(leaf_size) {
        num_leaves += 1;

        // Serialize and compress this leaf
        let leaf_encoded = encode_directory(chunk);
        let leaf_compressed = compression::compress(&leaf_encoded, compression)?;

        // Root entry points to this leaf:
        // - tile_id = first tile ID in this leaf
        // - offset = position within leaves_bytes
        // - length = size of compressed leaf
        // - run_length = 0 (indicates leaf pointer, not tile entry)
        root_entries.push(DirEntry {
            tile_id: chunk[0].tile_id,
            offset: leaves_bytes.len() as u64,
            length: leaf_compressed.len() as u32,
            run_length: 0, // CRITICAL: 0 means this is a leaf pointer
        });

        leaves_bytes.extend(leaf_compressed);
    }

    // Serialize and compress root directory
    let root_encoded = encode_directory(&root_entries);
    let root_compressed = compression::compress(&root_encoded, compression)?;

    Ok(DirectoryLayout {
        root_bytes: root_compressed,
        leaves_bytes,
        num_leaves,
    })
}

/// Create optimized directory structure, using leaf directories if needed.
///
/// Follows the tippecanoe algorithm:
/// 1. Try to fit all entries in a single root directory
/// 2. If root exceeds `MAX_ROOT_DIR_BYTES`, partition into leaf directories
/// 3. If root still exceeds limit, double `leaf_size` and retry
///
/// This ensures the root directory always fits in the initial HTTP range request,
/// which is critical for pmtiles-js and other clients that fetch 16KB initially.
///
/// # Arguments
/// * `entries` - All tile directory entries (must be sorted by `tile_id`)
/// * `compression` - Compression algorithm to use
///
/// # Errors
///
/// Returns an I/O error if compressing a directory fails.
pub fn make_root_leaves(
    entries: &[DirEntry],
    compression: Compression,
) -> std::io::Result<DirectoryLayout> {
    // Try single directory first (no leaves)
    let single_encoded = encode_directory(entries);
    let single_compressed = compression::compress(&single_encoded, compression)?;

    if single_compressed.len() <= MAX_ROOT_DIR_BYTES {
        // Fits in root - no leaf directories needed
        return Ok(DirectoryLayout {
            root_bytes: single_compressed,
            leaves_bytes: Vec::new(),
            num_leaves: 0,
        });
    }

    // Need leaf directories - iterate with increasing leaf_size until root fits
    let mut leaf_size = INITIAL_LEAF_SIZE;

    loop {
        let layout = build_root_leaves(entries, leaf_size, compression)?;

        if layout.root_bytes.len() <= MAX_ROOT_DIR_BYTES {
            return Ok(layout);
        }

        // Root still too big - double leaf_size (fewer, larger leaves = smaller root)
        leaf_size *= 2;

        // Safety check: if leaf_size exceeds entry count, something is wrong
        if leaf_size > entries.len() * 2 {
            // Fall back to single leaf containing everything
            // (This shouldn't happen in practice)
            return build_root_leaves(entries, entries.len(), compression);
        }
    }
}

/// Compress data with gzip (backward compatibility wrapper)
///
/// # Errors
///
/// Returns an I/O error if the gzip encoder fails.
pub fn gzip_compress(data: &[u8]) -> std::io::Result<Vec<u8>> {
    compression::compress(data, Compression::Gzip)
}

// ============================================================================
// Task 9: Full PMTiles Writer
// ============================================================================

/// Quote `s` as a JSON string. Layer and field names come from the user
/// (`--layer-name`, the input file stem, Parquet column names), so they go
/// through `serde_json`, never between hand-written quotes. A plain name
/// comes out exactly as `format!("\"{s}\"")` would write it.
fn json_string(s: &str) -> String {
    // Serializing a `str` into a `String` cannot fail.
    serde_json::to_string(s).expect("JSON string serialization")
}

/// Render the single-layer `vector_layers` array the writer falls back to
/// when no explicit `vector_layers` JSON was supplied.
fn single_vector_layer_json(layer_name: &str, min_zoom: u8, max_zoom: u8, fields: &str) -> String {
    format!(
        r#"[{{"id":{},"minzoom":{},"maxzoom":{},"fields":{}}}]"#,
        json_string(layer_name),
        min_zoom,
        max_zoom,
        fields
    )
}

/// Render the TileJSON `fields` object for a layer.
///
/// Field names are sorted so the output is byte-for-byte deterministic.
fn fields_json(fields: &HashMap<String, String>) -> String {
    if fields.is_empty() {
        return "{}".to_string();
    }

    let mut field_pairs: Vec<_> = fields.iter().collect();
    field_pairs.sort_by_key(|(k, _)| *k);

    let field_strings: Vec<String> = field_pairs
        .iter()
        .map(|(name, type_str)| format!("{}:{}", json_string(name), json_string(type_str)))
        .collect();

    format!("{{{}}}", field_strings.join(","))
}

/// Render the TileJSON `tilestats` fragment, including its trailing comma,
/// from each layer's `(name, feature count, attribute count)`.
///
/// Returns an empty string when the archive holds no features, which keeps the
/// surrounding metadata object valid.
fn tilestats_json(layers: &[(String, u64, usize)]) -> String {
    if layers.iter().all(|(_, count, _)| *count == 0) {
        return String::new();
    }
    let entries: Vec<String> = layers
        .iter()
        .map(|(name, count, attributes)| {
            format!(
                r#"{{"layer":{},"count":{count},"attributeCount":{attributes}}}"#,
                json_string(name)
            )
        })
        .collect();
    format!(
        r#""tilestats":{{"layerCount":{},"layers":[{}]}},"#,
        layers.len(),
        entries.join(",")
    )
}

/// The top-level metadata key that marks a variable-depth archive (#803):
/// `{"enabled": true, "canonical_maxzoom": M}`. A tile missing below a
/// stored one is drawn by that ancestor, overzoomed.
pub(crate) const VARIABLE_DEPTH_KEY: &str = "tylertoo:variable_depth";

/// Assemble the archive's metadata JSON.
///
/// The structural keys keep their historical layout and order; publication
/// fields follow them, so an archive without publication metadata is
/// byte-identical to one written before those fields existed.
fn metadata_json(
    vector_layers: &str,
    tilestats_json: &str,
    publication: &TilesetMetadata,
    tile_type: TileType,
) -> String {
    let format = if tile_type == TileType::Mlt {
        "mlt"
    } else {
        "pbf"
    };
    let mut json = format!(
        r#"{{"vector_layers":{},{}"format":"{format}","generator":"tylertoo""#,
        vector_layers, tilestats_json
    );
    publication.append_json_fields(&mut json);
    json.push('}');
    json
}

/// Compress the metadata JSON for the archive's metadata section.
///
/// # Errors
///
/// Returns [`WriteError`] if compression fails, or if the raw JSON or
/// the stored section exceeds [`MAX_INTERNAL_BYTES`], the ceiling this
/// project's own readers apply to both.
fn encode_metadata(json: &str, compression: Compression) -> Result<Vec<u8>> {
    encode_metadata_capped(json, compression, MAX_INTERNAL_BYTES)
}

/// [`encode_metadata`] with the ceiling as a parameter, so tests can reach
/// both limits without building 16 MiB of metadata.
fn encode_metadata_capped(json: &str, compression: Compression, cap: u64) -> Result<Vec<u8>> {
    // Checked before compressing: the reader would refuse to decompress it,
    // so there is no point spending the time.
    if json.len() as u64 > cap {
        return Err(WriteError::MetadataTooLarge {
            bytes: json.len() as u64,
            cap,
        }
        .into());
    }
    let encoded = compression::compress(json.as_bytes(), compression)
        .map_err(|e| WriteError::io("compress metadata", e))?;
    // Compression can add framing; the reader caps the stored bytes too.
    if encoded.len() as u64 > cap {
        return Err(WriteError::StoredMetadataTooLarge {
            bytes: encoded.len() as u64,
            cap,
        }
        .into());
    }
    Ok(encoded)
}

// ============================================================================
// StreamingPmtilesWriter - Writes tile data to temp file immediately
// ============================================================================

use std::path::PathBuf;

/// Directory entry for streaming writer (minimal memory footprint).
/// Only stores what's needed for final directory encoding.
#[derive(Debug, Clone)]
struct StreamingDirEntry {
    tile_id: u64,
    offset: u64,
    length: u32,
    /// Consecutive tile ids from `tile_id` sharing this body. Adds that
    /// continue the previous entry's run with the same body extend it rather
    /// than push, so a long run of identical (ocean) tiles costs one entry
    /// here, not one per tile. Never 0.
    run_length: u32,
}

/// Statistics about streaming write operations.
#[derive(Debug, Clone, Default)]
pub struct StreamingWriteStats {
    /// Total tiles added (including duplicates)
    pub total_tiles: u64,
    /// Unique tiles written to disk
    pub unique_tiles: u64,
    /// Directory entries held in memory: one per run of consecutive tiles
    /// with the same body
    pub directory_entries: u64,
    /// Bytes written to temp file
    pub bytes_written: u64,
    /// Bytes saved by deduplication
    pub bytes_saved_dedup: u64,
    /// Bytes written by archive assembly — every `checkpoint` plus the
    /// closing `finalize` (#459).
    ///
    /// This is the I/O a salvageable run costs *on top of* `bytes_written`,
    /// and the number the tail layout exists to shrink. Under the packed
    /// layout it grows as `checkpoints × tile_data`; under the tail layout it
    /// grows as `checkpoints × (16 KiB + metadata + leaves)`, independent of
    /// how much tile data is on disk.
    pub checkpoint_bytes_written: u64,
}

impl StreamingWriteStats {
    /// Calculate memory used by directory entries (approximate).
    /// Each `StreamingDirEntry` is 24 bytes, and a run of tiles shares one.
    pub fn estimated_memory_bytes(&self) -> u64 {
        // Each entry: tile_id (8) + offset (8) + length (4) + run_length (4) = 24 bytes
        // Plus HashMap entry overhead for dedup cache: ~40 bytes per unique
        // Plus Vec overhead: ~8 bytes
        self.directory_entries * 24 + self.unique_tiles * 40
    }
}

/// PMTiles writer that streams tile data to disk immediately.
///
/// Compressed tile data goes to a temp file (or the output's tail) as tiles
/// are added. Only the small directory entries (~32 bytes each) are kept in
/// memory: about 2-3 MB for 30,000 tiles.
///
/// # Example
///
/// ```no_run
/// use tylertoo_core::internal::pmtiles_writer::StreamingPmtilesWriter;
/// use tylertoo_core::internal::compression::Compression;
/// use std::path::Path;
///
/// let mut writer = StreamingPmtilesWriter::new(Compression::Gzip).unwrap();
/// writer.add_tile(0, 0, 0, &[0x1a, 0x00]).unwrap();
/// writer.add_tile(1, 0, 0, &[0x1a, 0x01]).unwrap();
/// writer.finalize(Path::new("output.pmtiles")).unwrap();
/// ```
pub struct StreamingPmtilesWriter {
    /// Buffered writer for temp file (tile data written immediately)
    temp_file: Option<BufWriter<File>>,
    /// Path to temp file (for cleanup and final assembly)
    temp_path: PathBuf,
    /// Directory entries (minimal memory: ~32 bytes each)
    entries: Vec<StreamingDirEntry>,
    /// Deduplication: hash → (offset, length) of the first body stored under
    /// that hash. A hit is only a candidate: the bytes are compared before a
    /// tile aliases it ([`Self::find_stored`], #531).
    dedup_cache: HashMap<u64, (u64, u32)>,
    /// Further bodies stored under a hash already in `dedup_cache`, whose
    /// bytes differ from it (#531). Empty unless xxh3-64 collided, or a
    /// caller of [`Self::add_tile_precompressed`] passed one hash for two
    /// bodies; it keeps the common case at one map entry per body. At most
    /// [`MAX_COLLIDING_BODIES`] per hash.
    dedup_collisions: HashMap<u64, Vec<(u64, u32)>>,
    /// Read handle on the spool for verifying dedup hits, opened on the first
    /// hit. The spool's own handle cannot serve: under the tail layout it is
    /// write-only.
    spool_reader: Option<File>,
    /// Offset of the stored body that `verified_body` holds a copy of. A
    /// stored body never changes, so a later hit on the same body compares
    /// against the copy and skips the spool read.
    verified_offset: Option<u64>,
    /// The bytes of the body at `verified_offset`. Its allocation is reused
    /// as the read buffer for the next body read back from the spool.
    verified_body: Vec<u8>,
    /// Current write offset in temp file
    current_offset: u64,
    /// Min zoom level seen
    min_zoom: u8,
    /// Max zoom level seen
    max_zoom: u8,
    /// Minimum zoom the archive *declares* even when no tile exists there
    /// (#380). Widens `vector_layers[].minzoom` to `min(declared, seen)` —
    /// but never the PMTiles header (#529, #522): `go-pmtiles verify`
    /// requires the header's `min_zoom` to be the shallowest zoom that
    /// actually holds a tile, so the header always reports the observed
    /// value regardless of this field.
    declared_min_zoom: Option<u8>,
    /// Maximum zoom the archive *declares* even when no tile exists there —
    /// the mirror of `declared_min_zoom`, used by `tylertoo merge` to union
    /// the shards' declared ranges rather than the tiles' observed one. Like
    /// `declared_min_zoom`, this reaches `vector_layers[].maxzoom` only,
    /// never the header.
    declared_max_zoom: Option<u8>,
    /// #803: the canonical max zoom of a variable-depth archive.
    variable_depth: Option<u8>,
    /// Geographic bounds
    bounds: TileBounds,
    /// Layer name for metadata
    layer_name: String,
    /// Field metadata
    fields: HashMap<String, String>,
    /// Verbatim `vector_layers` array, when the archive holds more than the one
    /// layer `layer_name`/`fields` can describe (a merged band pyramid). When
    /// set it replaces the single-layer entry the writer would otherwise build.
    vector_layers_json: Option<String>,
    /// The header's tile type and the metadata's `format`: MVT unless set.
    tile_type: TileType,
    /// Per-layer `tilestats` entries that replace the single-layer one
    /// ([`Self::set_layer_stats`]).
    layer_stats: Option<Vec<(String, u64, usize)>>,
    /// Top-level publication metadata (`name`, `description`, `attribution`).
    metadata: TilesetMetadata,
    /// Compression for tile data
    tile_compression: Compression,
    /// Compression for internal data (directories, metadata)
    internal_compression: Compression,
    /// Statistics
    stats: StreamingWriteStats,
    /// Total feature count
    total_features: u64,
    /// Whether finalize has been called (prevents double cleanup)
    finalized: bool,
    /// Debug-only ordering contract (#506): when set, every `add_tile*` call
    /// `debug_assert!`s its tile id is strictly greater than the previous
    /// one. A caller that has arranged to add tiles in ascending PMTiles
    /// tile-id (Hilbert) order — the export path, after this PR — opts in so
    /// an ordering regression fails fast in a debug build instead of quietly
    /// shipping a `clustered: false` archive. Never checked in release (the
    /// `clustered` header byte is derived honestly regardless, via
    /// [`Self::entries_are_clustered`], so a violation here is a perf/quality
    /// regression, not a correctness bug worth a release-mode cost).
    expect_clustered: bool,
    /// Whether every `add_tile*` so far arrived with a strictly greater tile
    /// id than the one before it. Tracked unconditionally (unlike
    /// `expect_clustered`, which only *asserts* it) because it makes the
    /// header's `clustered` byte an O(1) determination on the production
    /// path: see [`Self::write_archive`].
    adds_ascending: bool,
    /// Where the tile spool lives and how assembly reaches the output (#459).
    layout: SpoolLayout,
    /// How many tail-layout checkpoints have landed. `Drop` keeps
    /// `<output>.partial` only once there is at least one — before that the
    /// file is a bare prefix of zeros plus loose tile bytes, not an archive
    /// anyone could salvage.
    tail_checkpoints: u64,
    /// Whether a tail-layout writer has fallen back to the packed layout (the
    /// root directory outgrew the reserved prefix). Latched, because the
    /// fallback publishes to the output path and there is no salvage artifact
    /// beside it any more.
    tail_fell_back: bool,
    /// Whether `<output>.partial`'s on-disk prefix currently describes
    /// something that is *not* a valid archive (#528 review, F1).
    ///
    /// The tail layout's whole point is that the next tile bytes land on top
    /// of the last checkpoint's metadata and leaf directories. The moment
    /// that happens the header still sitting in the prefix points at sections
    /// that no longer exist, so a reader following it resolves into tile
    /// bytes and hands back garbage *without noticing*. Rather than let the
    /// salvage artifact degrade from "valid" to "silently wrong", the first
    /// append after a checkpoint zeroes the prefix's magic first
    /// ([`Self::invalidate_tail_prefix_before_append`]); this flag is what
    /// keeps that to one syscall per checkpoint interval instead of one per
    /// tile. Starts `true` because a freshly reserved prefix is all zeros,
    /// which is already no archive at all.
    tail_dirty: bool,
    /// Test hook: pretend the root directory overran the 16 KiB prefix, to
    /// exercise the packed-layout fallback. `make_root_leaves` will not
    /// produce such a root in practice, and the fallback must still be
    /// covered.
    force_tail_root_overflow: bool,
    /// Set by [`Self::finalize`] for its one assembly: the packed layout may
    /// then consume the spool as it copies (see
    /// [`Self::copy_spool_consuming`]), since nothing reads it afterwards.
    /// A checkpoint leaves it `false`, because adds continue after one.
    consume_spool: bool,
    /// [`SPOOL_COPY_CHUNK`], smaller in tests so a small archive crosses
    /// several chunks.
    spool_copy_chunk: u64,
    /// The tail layout's background writeback ([`Writeback`]); `None` for
    /// the spooled layout and while stopped.
    writeback: Option<Writeback>,
    /// The first background sync error, latched: every later assembly
    /// reports it again rather than publishing tiles it may have lost.
    writeback_failed: Option<(std::io::ErrorKind, String)>,
    /// The writeback thread could not start; the run goes on without it.
    writeback_unavailable: bool,
}

/// Spool bytes appended between two background syncs of a tail-layout
/// archive.
const WRITEBACK_CHUNK_BYTES: u64 = 8 * 1024 * 1024;

/// A thread that `fdatasync`s the tail-layout spool while tiles still append,
/// so the kernel writes the archive during export instead of all at once in
/// `finalize`, whose sync then finds little dirty data. On `wideprops` the
/// final sync was 1.25 s of 6.1 s. Durability is unchanged:
/// `write_tail_archive` still syncs the tail and then the prefix, after this
/// thread stopped. A sync on the appending thread instead
/// (`sync_file_range`) blocked it in block-layer throttling, 0.2-1.2 s of
/// serial time; this thread costs the appender one `try_send` per chunk.
struct Writeback {
    /// One pending wake-up at most: a full channel means a sync is due anyway.
    wake: std::sync::mpsc::SyncSender<()>,
    /// Returns the number of syncs, or the first sync error.
    thread: std::thread::JoinHandle<std::io::Result<u64>>,
    /// Spool bytes on disk at the last wake-up.
    woken_at: u64,
}

impl Writeback {
    fn start(file: File) -> std::io::Result<Self> {
        let (wake, woken) = std::sync::mpsc::sync_channel::<()>(1);
        let thread = std::thread::Builder::new()
            .name("pmtiles-writeback".into())
            .spawn(move || {
                let mut syncs = 0;
                while woken.recv().is_ok() {
                    // Returned, not dropped: an fd that saw a writeback error
                    // consumes it, so the final sync might not report it.
                    file.sync_data()?;
                    syncs += 1;
                }
                Ok(syncs)
            })?;
        Ok(Self {
            wake,
            thread,
            woken_at: 0,
        })
    }
}

/// Where a [`StreamingPmtilesWriter`]'s tile spool lives, and therefore what
/// assembling an archive costs (#459).
#[derive(Debug, Clone)]
enum SpoolLayout {
    /// The spool is a scratch file in a temp directory, and the archive is
    /// assembled by writing header + directories + metadata and then copying
    /// the whole spool after them. Every checkpoint pays for the copy, so a
    /// run with *n* checkpoints writes the tile data *n+1* times.
    ///
    /// This is the original layout, kept verbatim for callers that hand the
    /// writer no output path up front (`tylertoo merge`, the pyramid builder,
    /// every existing test) and as the fallback if the root directory ever
    /// outgrows the tail layout's prefix.
    Spooled,
    /// The spool **is** the output's tile-data section: tiles append into
    /// `<output>.partial` from [`TAIL_LAYOUT_PREFIX_BYTES`] onward and are
    /// never copied again. Assembly rewrites the 16 KiB prefix (header + root
    /// directory) and re-appends metadata + leaf directories at the tail, so a
    /// checkpoint costs O(directory) rather than O(tile data).
    Tail {
        /// The output this writer was created for. Assembly refuses a
        /// different path: the prefix was reserved in *this* file, so writing
        /// elsewhere would mean copying after all.
        output_path: PathBuf,
    },
}

/// Everything an archive needs besides the tile bytes, built once per
/// assembly pass and placed by whichever layout is in use.
struct ArchiveSections {
    /// Compressed root directory (tile entries, or leaf pointers).
    root_bytes: Vec<u8>,
    /// Compressed leaf directories, concatenated; empty when none are needed.
    leaves_bytes: Vec<u8>,
    /// Compressed metadata JSON.
    metadata: Vec<u8>,
    /// Directory entries after run-length encoding — the header's
    /// `tile_entries_count`.
    dir_entry_count: u64,
    /// The honestly-derived `clustered` header flag.
    clustered: bool,
}

/// Which layout an assembly pass actually used.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ArchiveWriteMode {
    /// Prefix + tail rewritten in place in `<output>.partial`.
    Tail,
    /// Packed archive built elsewhere and renamed over the output.
    FullCopy,
}

/// `<output>.partial` — the sibling file archive assembly writes before
/// publishing. Under the tail layout it is also the live spool and the
/// mid-run salvage artifact.
fn partial_path_for(output_path: &Path) -> PathBuf {
    let mut os = output_path.as_os_str().to_owned();
    os.push(".partial");
    PathBuf::from(os)
}

/// `<output>.partial.prev` — where a *previous* run's salvage archive is
/// stepped aside to when a new tail-layout writer opens the same output
/// (#528 review, F2). At most one generation is kept, and a successful
/// `finalize` removes it.
fn prev_partial_path_for(output_path: &Path) -> PathBuf {
    let mut os = output_path.as_os_str().to_owned();
    os.push(".partial.prev");
    PathBuf::from(os)
}

impl StreamingPmtilesWriter {
    /// Create a new streaming writer with the specified compression.
    ///
    /// Creates a temp file in the system temp directory for tile data.
    ///
    /// # Errors
    ///
    /// Returns an I/O error if the spool file cannot be created in the system
    /// temp directory.
    pub fn new(compression: Compression) -> std::io::Result<Self> {
        Self::with_temp_dir(compression, std::env::temp_dir())
    }

    /// Create a new streaming writer with a custom temp directory.
    ///
    /// The spool is a `tempfile` (#427): created `O_EXCL` under a random
    /// name (`tylertoo-spool-<random>.tmp`), private to the owner on Unix,
    /// so two writers in the same directory can never share a file. It is
    /// removed when the writer is finalized or dropped; a run killed
    /// outright leaves it, like any spool.
    ///
    /// # Errors
    ///
    /// Returns an I/O error if the spool file cannot be created in `temp_dir`.
    pub fn with_temp_dir(compression: Compression, temp_dir: PathBuf) -> std::io::Result<Self> {
        let (file, temp_path) = tempfile::Builder::new()
            .prefix("tylertoo-spool-")
            .suffix(".tmp")
            .tempfile_in(&temp_dir)
            .map_err(|e| {
                std::io::Error::new(
                    e.kind(),
                    format!(
                        "cannot create the tile spool in {}: {e}",
                        temp_dir.display()
                    ),
                )
            })?
            .into_parts();
        // The writer's own `Drop`/`finalize` remove the spool; the guard
        // would only race them.
        let temp_path = temp_path.keep()?;
        let temp_file = BufWriter::with_capacity(64 * 1024, file); // 64KB buffer

        Ok(Self::from_spool(
            temp_file,
            temp_path,
            compression,
            SpoolLayout::Spooled,
        ))
    }

    /// Create a writer whose tile spool **is** the output archive (#459).
    ///
    /// Instead of spooling tiles to a scratch file and copying them into the
    /// output on every `checkpoint`, this opens `<output_path>.partial`,
    /// reserves the first [`TAIL_LAYOUT_PREFIX_BYTES`] for the header and root
    /// directory, and appends tile bytes straight after it. Assembly then
    /// rewrites only that prefix and re-appends metadata + leaf directories at
    /// the file's tail, so each checkpoint costs O(directory size) instead of
    /// O(tile data) — the difference between a planet-scale run re-copying
    /// tens of gigabytes per checkpoint and writing a few megabytes.
    ///
    /// Two consequences worth knowing:
    ///
    /// * **The spool lives next to the output, not in `TMPDIR`.** The target
    ///   filesystem needs room for the archive; a small `/tmp` no longer
    ///   matters.
    /// * **`<output>.partial` is the salvage artifact** ([`Self::salvage_path`]),
    ///   with exactly this guarantee: it is a complete, readable archive as
    ///   of the last checkpoint *if no tile has been appended since*, and
    ///   otherwise it is **detectably invalid** — never valid-looking and
    ///   wrong. The first append after a checkpoint overwrites the
    ///   metadata/leaf sections the prefix points at, so that append first
    ///   zeroes the prefix's magic
    ///   (`Self::invalidate_tail_prefix_before_append`) and every reader
    ///   rejects the file until the next checkpoint rebuilds the prefix and
    ///   tail from the (untouched) tile data. A crash mid-level therefore
    ///   salvages back to the last checkpoint, or to nothing — not to
    ///   plausible garbage.
    /// * **A previous run's `<output>.partial` is not destroyed.** If one is
    ///   found here it is moved to `<output>.partial.prev` before this run
    ///   reserves its prefix; a successful [`Self::finalize`] removes it.
    ///
    /// [`Self::checkpoint`] and [`Self::finalize`] must be called with the
    /// same `output_path`; a different one is an error, since the reservation
    /// was made in this file.
    ///
    /// Creating the writer touches the output's directory, so an unwritable or
    /// missing one fails *here* rather than after the run has done all its
    /// work. It does not create the directory: a typo in the path should stop
    /// the run, not invent a folder.
    ///
    /// # Errors
    ///
    /// Returns an I/O error if a previous `<output>.partial` cannot be moved
    /// aside, or if `<output>.partial` cannot be created or its prefix
    /// reserved, for example because the output directory is missing or not
    /// writable.
    pub fn with_tail_layout(output_path: &Path, compression: Compression) -> std::io::Result<Self> {
        let partial_path = partial_path_for(output_path);

        // A `<output>.partial` already sitting here is a previous run's
        // salvage archive — the thing #459 exists to leave behind. Creating
        // this writer truncates that file, so a scripted rerun would destroy
        // the crashed run's only recoverable output *before* producing
        // anything of its own (#528 review, F2). Step it aside instead. One
        // generation is kept; a successful `finalize` removes it. (The
        // alternative, opening the spool lazily, would mean `temp_file: None`
        // no longer meant "finalized" throughout the writer.)
        if std::fs::metadata(&partial_path).is_ok_and(|m| m.len() > 0) {
            let prev = prev_partial_path_for(output_path);
            match std::fs::rename(&partial_path, &prev) {
                Ok(()) => log::info!(
                    "[pmtiles] an earlier run left {}; moved to {} before starting",
                    partial_path.display(),
                    prev.display()
                ),
                Err(e) => log::warn!(
                    "[pmtiles] could not move the earlier {} aside ({e}); it will be overwritten",
                    partial_path.display()
                ),
            }
        }

        #[expect(
            clippy::disallowed_methods,
            reason = "#427: checkpoint writer owns the partial file, renamed only after finalization"
        )] // #779: .partial, renamed at finish
        let mut file = File::create(&partial_path).map_err(|e| {
            std::io::Error::new(
                e.kind(),
                format!("cannot create {}: {e}", partial_path.display()),
            )
        })?;
        // Reserve the prefix eagerly, as zeros. Writing it now (rather than
        // seeking past it) means the first checkpoint's padding is already
        // zero-filled and the file never contains a sparse hole whose
        // contents depend on the filesystem.
        file.write_all(&vec![0u8; TAIL_LAYOUT_PREFIX_BYTES as usize])?;
        let temp_file = BufWriter::with_capacity(64 * 1024, file);

        let mut writer = Self::from_spool(
            temp_file,
            partial_path,
            compression,
            SpoolLayout::Tail {
                output_path: output_path.to_path_buf(),
            },
        );
        writer.start_writeback();
        Ok(writer)
    }

    fn from_spool(
        temp_file: BufWriter<File>,
        temp_path: PathBuf,
        compression: Compression,
        layout: SpoolLayout,
    ) -> Self {
        Self {
            temp_file: Some(temp_file),
            temp_path,
            entries: Vec::new(),
            dedup_cache: HashMap::new(),
            dedup_collisions: HashMap::new(),
            spool_reader: None,
            verified_offset: None,
            verified_body: Vec::new(),
            current_offset: 0,
            min_zoom: 255,
            max_zoom: 0,
            declared_min_zoom: None,
            declared_max_zoom: None,
            variable_depth: None,
            bounds: TileBounds::empty(),
            layer_name: "layer".to_string(),
            fields: HashMap::new(),
            vector_layers_json: None,
            tile_type: TileType::Mvt,
            layer_stats: None,
            metadata: TilesetMetadata::default(),
            tile_compression: compression,
            internal_compression: compression,
            stats: StreamingWriteStats::default(),
            total_features: 0,
            finalized: false,
            expect_clustered: false,
            adds_ascending: true,
            layout,
            tail_checkpoints: 0,
            tail_fell_back: false,
            tail_dirty: true,
            force_tail_root_overflow: false,
            consume_spool: false,
            spool_copy_chunk: SPOOL_COPY_CHUNK,
            writeback: None,
            writeback_failed: None,
            writeback_unavailable: false,
        }
    }

    /// Start the [`Writeback`] thread on a second handle to the spool, on
    /// Linux only: elsewhere `sync_data` is a drive-cache flush (macOS
    /// `F_FULLFSYNC`, Windows `FlushFileBuffers`), too costly every 8 MiB
    /// and never measured. Writeback only saves time, so a thread that
    /// cannot start is logged once and the run goes on without it.
    fn start_writeback(&mut self) {
        if self.writeback_unavailable || !cfg!(target_os = "linux") {
            return;
        }
        if let Err(e) = self.try_start_writeback() {
            self.writeback_unavailable = true;
            log::warn!(
                "[pmtiles] background writeback unavailable ({e}); the final sync \
                 will write the whole archive"
            );
        }
    }

    fn try_start_writeback(&mut self) -> std::io::Result<()> {
        #[cfg(test)]
        if tests::FAIL_WRITEBACK_START.with(std::cell::Cell::get) {
            return Err(std::io::Error::other("injected writeback start failure"));
        }
        let Some(spool) = &self.temp_file else {
            return Ok(());
        };
        let mut writeback = Writeback::start(spool.get_ref().try_clone()?)?;
        writeback.woken_at = self.current_offset - spool.buffer().len() as u64;
        self.writeback = Some(writeback);
        Ok(())
    }

    /// Wake the [`Writeback`] thread once another [`WRITEBACK_CHUNK_BYTES`]
    /// of tile data has left the spool's buffer for the file.
    fn request_writeback(&mut self) {
        let (Some(writeback), Some(spool)) = (&mut self.writeback, &self.temp_file) else {
            return;
        };
        let on_disk = self.current_offset - spool.buffer().len() as u64;
        if on_disk - writeback.woken_at >= WRITEBACK_CHUNK_BYTES {
            writeback.woken_at = on_disk;
            // Full: a sync is already due and will cover these bytes too.
            let _ = writeback.wake.try_send(());
        }
    }

    /// Stop the [`Writeback`] thread after the sync it may be running, and
    /// return how many syncs it ran, or the first sync error of the run.
    /// Every archive assembly calls this first, so neither a checkpoint nor
    /// `finalize` declares bytes durable that a background sync failed on.
    fn stop_writeback(&mut self) -> std::io::Result<u64> {
        if let Some((kind, message)) = &self.writeback_failed {
            return Err(std::io::Error::new(*kind, message.clone()));
        }
        let Some(Writeback { wake, thread, .. }) = self.writeback.take() else {
            return Ok(0);
        };
        drop(wake);
        let syncs = thread
            .join()
            .unwrap_or_else(|_| Err(std::io::Error::other("writeback thread panicked")));
        if let Err(e) = &syncs {
            self.writeback_failed = Some((e.kind(), e.to_string()));
        }
        syncs
    }

    /// Where a mid-run salvage archive can be found, for a writer created with
    /// [`Self::with_tail_layout`]: `<output>.partial`, valid as of the last
    /// [`Self::checkpoint`] — provided no tile has been added since that
    /// checkpoint, in which case the file is instead *detectably* invalid.
    /// See [`Self::with_tail_layout`] for why the guarantee is stated that
    /// way.
    ///
    /// `None` for the spooled layout — and for a tail-layout writer that has
    /// fallen back to it — because those checkpoints publish to the output
    /// path itself.
    pub fn salvage_path(&self) -> Option<&Path> {
        match self.layout {
            SpoolLayout::Tail { .. } if !self.tail_fell_back => Some(&self.temp_path),
            _ => None,
        }
    }

    /// Test hook: pretend the root directory overran the reserved prefix, so
    /// the packed-layout fallback is reachable. `make_root_leaves` sizes the
    /// root against `16384 - 127` and will not produce an oversized one, which
    /// is exactly why the fallback needs a hook to cover.
    #[cfg(test)]
    fn force_tail_root_overflow(&mut self) {
        self.force_tail_root_overflow = true;
    }

    /// Opt into the debug-only ascending-tile-id assertion (#506): see the
    /// `expect_clustered` field doc for what it checks and why it is
    /// debug-only.
    pub fn set_expect_clustered(&mut self, expect: bool) {
        self.expect_clustered = expect;
    }

    /// Record that `id` is about to be added: maintain `adds_ascending`, and
    /// `debug_assert!` that `id` continues the ascending run this writer was
    /// told to expect (when `expect_clustered` is set), given the most
    /// recently added entry (if any).
    ///
    /// `adds_ascending` is maintained whether or not the caller opted into
    /// the assertion, because [`Self::write_archive`] uses it to skip the
    /// O(unique-offsets) clustered predicate entirely.
    #[inline]
    fn note_add(&mut self, id: u64) {
        let Some(last_id) = self
            .entries
            .last()
            .map(|e| e.tile_id + u64::from(e.run_length) - 1)
        else {
            return;
        };
        if id > last_id {
            return;
        }
        self.adds_ascending = false;
        debug_assert!(
            !self.expect_clustered,
            "expect_clustered: tile id {id} did not continue the ascending run \
             (last added was {last_id}); the caller opted into tile-id-ordered adds \
             but did not deliver them"
        );
    }

    /// Get the path to the temp file (for testing).
    pub fn temp_path(&self) -> &Path {
        &self.temp_path
    }

    /// Set the layer name for metadata.
    pub fn set_layer_name(&mut self, name: &str) {
        self.layer_name = name.to_string();
    }

    /// Declare a minimum zoom for the archive regardless of which zooms end
    /// up holding tiles (#380). The layer's `minzoom` in `vector_layers`
    /// becomes `min(declared, coarsest tile written)`: an empty zoom in a
    /// PMTiles archive is just an absent tile, so recording z0 over a
    /// pyramid whose coarsest level generalized to nothing is honest.
    ///
    /// This does NOT widen the PMTiles header's `min_zoom` (#529, #522):
    /// `go-pmtiles verify` requires the header to equal the shallowest zoom
    /// that actually holds a tile ("header `MinZoom` does not match min tile
    /// z"). The declaration is therefore informational only as far as
    /// renderers go: the pmtiles JS library builds TileJSON
    /// `minzoom`/`maxzoom` from the HEADER, and `vector_layers[].minzoom` is
    /// descriptive metadata it does not use to pick a request range. That is
    /// acceptable: the declared-but-empty zooms hold no tiles, so they render
    /// identically either way, and an honest header max lets MapLibre
    /// overzoom from the deepest real tile. The declared range still matters
    /// to tylertoo itself (`merge`'s union, the pyramid band check) and to
    /// anything that inspects `vector_layers`. A declared value finer than a
    /// written tile is ignored — the declaration can only widen
    /// `vector_layers`, never narrow it over real tiles.
    pub fn set_declared_min_zoom(&mut self, zoom: u8) {
        self.declared_min_zoom = Some(zoom);
    }

    /// Declare a maximum zoom for the archive regardless of which zooms end
    /// up holding tiles — the mirror of [`Self::set_declared_min_zoom`], for
    /// the same reason at the other end of the range. Like the minimum, this
    /// widens `vector_layers[].maxzoom` only, never the header's `max_zoom`
    /// (#529, #522).
    ///
    /// Informational for renderers in the same way (they read the header);
    /// see [`Self::set_declared_min_zoom`]. It has no effect when
    /// [`Self::set_vector_layers_json`] supplies the layers explicitly, as
    /// `merge` and the pyramid merge do (they carry declared ranges in their
    /// own `LayerMeta` instead). A declaration coarser than a written tile is
    /// ignored.
    pub fn set_declared_max_zoom(&mut self, zoom: u8) {
        self.declared_max_zoom = Some(zoom);
    }

    /// Mark the archive variable-depth (#803): the metadata carries
    /// [`VARIABLE_DEPTH_KEY`] with the canonical max zoom, so a reader knows
    /// a missing tile is drawn by its nearest stored ancestor.
    pub(crate) fn set_variable_depth(&mut self, canonical_max_zoom: u8) {
        self.variable_depth = Some(canonical_max_zoom);
    }

    /// The header's minimum zoom: the coarsest tile actually written, never
    /// widened by a declared minimum (#529, #522). `go-pmtiles verify`
    /// rejects a header whose `min_zoom` does not match the shallowest tile
    /// the directory addresses, so this — unlike [`Self::layer_min_zoom`] —
    /// ignores `declared_min_zoom` entirely. An archive with no tiles is
    /// z0..z0.
    fn actual_min_zoom(&self) -> u8 {
        if self.entries.is_empty() {
            0
        } else {
            self.min_zoom
        }
    }

    /// The header's maximum zoom: the deepest tile actually written, never
    /// widened by a declared maximum. See [`Self::actual_min_zoom`].
    fn actual_max_zoom(&self) -> u8 {
        if self.entries.is_empty() {
            0
        } else {
            self.max_zoom
        }
    }

    /// `vector_layers[].minzoom` (and the single-layer metadata fallback's
    /// minzoom): the coarsest tile written, widened by any declared minimum.
    /// Unlike [`Self::actual_min_zoom`], this is advertised metadata a
    /// renderer reads to decide what range to request — not a claim about
    /// which tiles physically exist in the directory — so #380 lets it be
    /// wider than the header. An archive with no tiles is z0..z0 whatever was
    /// declared — its max zoom collapses to 0, and a declared minimum above
    /// that would invert the range.
    fn layer_min_zoom(&self) -> u8 {
        if self.entries.is_empty() {
            return 0;
        }
        match self.declared_min_zoom {
            Some(d) => self.min_zoom.min(d),
            None => self.min_zoom,
        }
    }

    /// `vector_layers[].maxzoom`: the deepest tile written, widened by any
    /// declared maximum. See [`Self::layer_min_zoom`].
    fn layer_max_zoom(&self) -> u8 {
        if self.entries.is_empty() {
            return 0;
        }
        match self.declared_max_zoom {
            Some(d) => self.max_zoom.max(d),
            None => self.max_zoom,
        }
    }

    /// Set field metadata.
    pub fn set_fields(&mut self, fields: HashMap<String, String>) {
        self.fields = fields;
    }

    /// Set the archive's [`TilesetMetadata`], replacing any earlier value.
    ///
    /// These are the top-level `name`, `description` and `attribution`
    /// strings, separate from the layer metadata [`Self::set_fields`] and
    /// [`Self::set_layer_name`] describe.
    pub fn set_metadata(&mut self, metadata: TilesetMetadata) {
        self.metadata = metadata;
    }

    /// Set the tile type stamped in the header, and the metadata `format`
    /// that names it (`pbf` for MVT, `mlt` for MapLibre Tiles). Default
    /// [`TileType::Mvt`].
    pub fn set_tile_type(&mut self, tile_type: TileType) {
        self.tile_type = tile_type;
    }

    /// Replace the whole `vector_layers` array with a verbatim JSON array.
    ///
    /// A single-layer archive is described by `layer_name` + `fields`; a merged
    /// band pyramid has several layers, each with its own zoom range and field
    /// set, which that pair cannot express. Honoured by the one metadata
    /// assembler (`build_metadata_json`) both `checkpoint` and `finalize` use,
    /// so a checkpointed archive and the final one cannot disagree.
    pub fn set_vector_layers_json(&mut self, json: String) {
        self.vector_layers_json = Some(json);
    }

    /// Replace the single-layer `tilestats` with one entry per layer:
    /// `(name, feature count, attribute count)`, for a merged archive whose
    /// writer never saw the features (#821).
    pub fn set_layer_stats(&mut self, layers: Vec<(String, u64, usize)>) {
        self.layer_stats = Some(layers);
    }

    /// Set geographic bounds.
    ///
    /// Latitude values are clamped to the Web Mercator bound
    /// (`±`[`crate::tile::MAX_LATITUDE`]).
    pub fn set_bounds(&mut self, bounds: &TileBounds) {
        self.bounds = TileBounds::new(
            bounds.lng_min,
            bounds.lat_min.clamp(-MAX_LATITUDE, MAX_LATITUDE),
            bounds.lng_max,
            bounds.lat_max.clamp(-MAX_LATITUDE, MAX_LATITUDE),
        );
    }

    /// Get current statistics.
    pub fn stats(&self) -> &StreamingWriteStats {
        &self.stats
    }

    /// Whether [`Self::salvage_path`] is a readable archive now, which the next
    /// new tile ends.
    pub(crate) fn salvageable(&self) -> bool {
        self.tail_checkpoints > 0 && !self.tail_dirty
    }

    /// Make `<output>.partial` **detectably** invalid before the first tile
    /// byte that will overwrite a checkpoint's tail (#528 review, F1).
    ///
    /// Under the tail layout, metadata and leaf directories live immediately
    /// after the tile data, and the next append lands on top of them. Until
    /// that append the file is a valid archive as of the last checkpoint —
    /// the property #459 sells. The instant it happens, the header still in
    /// the prefix describes sections that are now tile bytes, and a reader
    /// walking its leaf pointers resolves into that garbage and returns wrong
    /// tiles rather than an error. "Valid, one level stale" silently becoming
    /// "readable and wrong" is the worst of the three outcomes, so we trade
    /// it for the third: zero the prefix's magic (and version) so every
    /// reader — ours, go-pmtiles, any salvage tool — rejects the file cleanly
    /// until the next checkpoint rewrites the whole prefix anyway.
    ///
    /// Ordering is the point: this write must land *before* the tile bytes,
    /// never after, or a crash in between is exactly the case it exists to
    /// prevent. It goes through its own handle, so it reaches the file while
    /// the tile bytes are still in the spool's `BufWriter`. It is not
    /// `fsync`ed: this guards process death (OOM kill, SIGINT, panic), where
    /// the page cache survives and write order is all that matters, and
    /// syncing would flush every dirty tile page in a multi-gigabyte file on
    /// what is meant to be a cheap path.
    ///
    /// `tail_dirty` keeps this to one `open`+`write` per checkpoint interval
    /// — once per zoom level in practice — rather than one per tile.
    fn invalidate_tail_prefix_before_append(&mut self) -> std::io::Result<()> {
        if self.tail_dirty {
            return Ok(());
        }
        if let SpoolLayout::Tail { .. } = self.layout {
            // Opening for write starts at offset 0; magic is bytes 0..7 and
            // the version byte is 7.
            File::options()
                .write(true)
                .open(&self.temp_path)?
                .write_all(&[0u8; 8])?;
        }
        self.tail_dirty = true;
        Ok(())
    }

    /// Add a tile (writes immediately to temp file if unique).
    ///
    /// Tiles are compressed and written immediately. Duplicate tiles
    /// (same content) are detected and not written again.
    ///
    /// # Errors
    ///
    /// Returns an I/O error in the cases [`Self::add_tile_with_count`] does.
    pub fn add_tile(&mut self, z: u8, x: u32, y: u32, data: &[u8]) -> std::io::Result<()> {
        self.add_tile_with_count(z, x, y, data, 0)
    }

    /// Add a tile with feature count.
    ///
    /// # Errors
    ///
    /// Returns an I/O error if `z` is above the highest zoom a PMTiles tile id
    /// can address, if the writer was already finalized, or if compressing or
    /// writing the tile fails.
    ///
    /// # Panics
    ///
    /// Does not panic: the spool file is used only after the finalized check
    /// has confirmed it is present.
    pub fn add_tile_with_count(
        &mut self,
        z: u8,
        x: u32,
        y: u32,
        data: &[u8],
        feature_count: usize,
    ) -> std::io::Result<()> {
        // Compressed before the dedup lookup, duplicate or not: a hash hit is
        // verified against the stored (compressed) bytes (#531). Compression
        // is deterministic, so equal tiles compress to equal bytes, and it is
        // injective, so unequal tiles never do.
        let compressed = compression::compress(data, self.tile_compression)?;
        self.add_tile_precompressed(
            crate::tile::TileCoord { z, x, y },
            crate::dedup::TileHasher::hash(data),
            &compressed,
            data.len(),
            feature_count,
        )
    }

    /// Add a tile whose bytes are **already compressed** with this writer's
    /// `tile_compression`.
    ///
    /// This is the parallel-friendly counterpart of [`Self::add_tile_with_count`]:
    /// the caller compresses tile bytes off-thread (e.g. inside a Rayon
    /// `par_iter`) and hands the finished bytes here so the serial ordering loop
    /// never runs gzip. To keep deduplication byte-for-byte identical to the
    /// serial path, `hash` must be the [`TileHasher::hash`](crate::dedup::TileHasher::hash) of the tile's
    /// **uncompressed** MVT bytes, and `raw_len` the uncompressed length (used
    /// only for the dedup byte-savings stat). Because compression is
    /// deterministic, identical uncompressed bytes give identical compressed
    /// bytes, so the archive is bit-identical to compressing serially.
    ///
    /// The one other sound keyspace is the hash of the **compressed** bytes,
    /// for a caller that copies tiles without ever decompressing them
    /// ([`crate::merge`], [`crate::pyramid`]). Whichever is used, every tile
    /// added to one writer must be keyed the same way: two keyspaces in one
    /// dedup cache never match each other, so identical bodies keyed
    /// differently are stored twice (#403).
    ///
    /// A `hash` hit is a candidate, not a verdict: the tile aliases a stored
    /// body only when `compressed` equals that body's bytes (#531). A caller
    /// that passes one hash for two different bodies gets both stored.
    ///
    /// # Errors
    ///
    /// Returns an I/O error if `z` is above the highest zoom a PMTiles tile id
    /// can address, if the writer was already finalized, or if writing the tile
    /// fails.
    ///
    /// # Panics
    ///
    /// Does not panic: the spool file is used only after the finalized check
    /// has confirmed it is present.
    pub fn add_tile_precompressed(
        &mut self,
        tile: crate::tile::TileCoord,
        hash: u64,
        compressed: &[u8],
        raw_len: usize,
        feature_count: usize,
    ) -> std::io::Result<()> {
        self.add_run_precompressed(tile, 1, hash, compressed, raw_len, feature_count)
    }

    /// [`Self::add_tile_precompressed`] for `run` consecutive tile ids
    /// starting at `tile`, all carrying the same body: the result is
    /// identical, byte for byte, to `run` single adds, but costs one body
    /// lookup and one directory entry instead of `run` of each. This is how
    /// `merge` copies an input's run-length-encoded ocean fill without
    /// expanding it per tile.
    ///
    /// `raw_len` and `feature_count` are per tile, as for a single add.
    ///
    /// # Errors
    ///
    /// As [`Self::add_tile_precompressed`], and an `InvalidInput` error if
    /// `run` is 0 or the run would leave `tile`'s zoom level.
    ///
    /// # Panics
    ///
    /// Does not panic: the spool file is used only after the finalized check
    /// has confirmed it is present.
    pub fn add_run_precompressed(
        &mut self,
        tile: crate::tile::TileCoord,
        run: u32,
        hash: u64,
        compressed: &[u8],
        raw_len: usize,
        feature_count: usize,
    ) -> std::io::Result<()> {
        let crate::tile::TileCoord { z, x, y } = tile;
        let id = checked_tile_id(z, x, y)?;
        if run == 0 || id + u64::from(run) > tile_address_space(z) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("a run of {run} tiles from z{z} tile id {id} must be non-empty and stay within z{z}"),
            ));
        }
        self.note_add(id);

        if self.temp_file.is_none() {
            return Err(std::io::Error::other("Writer already finalized"));
        }

        let n = u64::from(run);
        self.stats.total_tiles += n;
        self.total_features += feature_count as u64 * n;

        // Track zoom range
        self.min_zoom = self.min_zoom.min(z);
        self.max_zoom = self.max_zoom.max(z);

        // Dedup on the caller's hash, confirmed by the bytes (#531). A dedup
        // hit writes nothing, so it leaves any checkpointed archive intact;
        // only an append can clobber the tail, and only that path invalidates.
        if let Some((offset, length)) = self.find_stored(hash, compressed)? {
            self.push_entry(id, offset, length, run);
            self.stats.bytes_saved_dedup += raw_len as u64 * n;
            return Ok(());
        }

        // New unique tile - write the pre-compressed bytes verbatim.
        let compressed_len = compressed.len() as u32;
        self.invalidate_tail_prefix_before_append()?;
        self.temp_file
            .as_mut()
            .expect("checked above")
            .write_all(compressed)?;

        let offset = self.current_offset;
        match self.dedup_cache.entry(hash) {
            std::collections::hash_map::Entry::Vacant(slot) => {
                slot.insert((offset, compressed_len));
            }
            std::collections::hash_map::Entry::Occupied(_) => {
                let more = self.dedup_collisions.entry(hash).or_default();
                if more.len() < MAX_COLLIDING_BODIES {
                    more.push((offset, compressed_len));
                }
            }
        }
        self.push_entry(id, offset, compressed_len, run);

        self.current_offset += compressed_len as u64;
        self.stats.unique_tiles += 1;
        self.stats.bytes_written += compressed_len as u64;
        // The rest of the run is what single adds would have deduplicated.
        self.stats.bytes_saved_dedup += raw_len as u64 * (n - 1);
        self.request_writeback();

        Ok(())
    }

    /// Record `run` tiles from `tile_id` at `(offset, length)`, extending the
    /// last entry when this continues its run with the same body. Extending
    /// here and re-coalescing in [`Self::build_directory_entries`] produce
    /// the same directory as one entry per tile: tile ids are unique, so the
    /// sorted per-tile list is exactly the sorted runs expanded.
    fn push_entry(&mut self, tile_id: u64, offset: u64, length: u32, run: u32) {
        if let Some(last) = self.entries.last_mut() {
            if last.offset == offset
                && last.length == length
                && last.tile_id + u64::from(last.run_length) == tile_id
            {
                if let Some(extended) = last.run_length.checked_add(run) {
                    last.run_length = extended;
                    return;
                }
            }
        }
        self.entries.push(StreamingDirEntry {
            tile_id,
            offset,
            length,
            run_length: run,
        });
        self.stats.directory_entries += 1;
    }

    /// The stored body under `hash` whose bytes equal `compressed`, if any.
    ///
    /// xxh3-64 is fast, not collision-resistant: a birthday collision is
    /// ~3e-4 per archive at 10^8 unique tiles, and anyone who supplies the
    /// shards to `tylertoo merge` can build two bodies with one hash on
    /// purpose. Aliasing on the hash alone would serve one tile's bytes for
    /// the other with nothing downstream to notice (#531). So a hit costs one
    /// length compare and, when the lengths agree, one byte compare against
    /// the stored body ([`Self::spool_holds`]).
    fn find_stored(&mut self, hash: u64, compressed: &[u8]) -> std::io::Result<Option<(u64, u32)>> {
        let Some(&first) = self.dedup_cache.get(&hash) else {
            return Ok(None);
        };
        if self.spool_holds(first, compressed)? {
            return Ok(Some(first));
        }
        // Cloned only when a collision exists, which is close to never.
        for stored in self
            .dedup_collisions
            .get(&hash)
            .cloned()
            .unwrap_or_default()
        {
            if self.spool_holds(stored, compressed)? {
                return Ok(Some(stored));
            }
        }
        Ok(None)
    }

    /// Whether the spool holds exactly `candidate` at `(offset, length)`.
    ///
    /// The stored bytes are compared where they are, in the `BufWriter` not
    /// yet flushed or in the file, rather than flushed first: a flush per hit
    /// would turn the buffer into one small write per tile.
    ///
    /// The body last seen to match is kept in memory. Interior tiles of one
    /// large polygon recur all through a zoom level, with other tiles between
    /// them, and long after their body left the buffer. Without the copy,
    /// each repeat would cost a seek, a read and an allocation.
    fn spool_holds(
        &mut self,
        (offset, length): (u64, u32),
        candidate: &[u8],
    ) -> std::io::Result<bool> {
        if candidate.len() != length as usize {
            return Ok(false);
        }
        if self.verified_offset == Some(offset) {
            return Ok(self.verified_body == candidate);
        }
        let spool = self
            .temp_file
            .as_ref()
            .ok_or_else(|| std::io::Error::other("Writer already finalized"))?;
        let pending = spool.buffer();
        let flushed = self.current_offset - pending.len() as u64;
        if offset >= flushed {
            let start = (offset - flushed) as usize;
            if pending[start..start + candidate.len()] != *candidate {
                return Ok(false);
            }
            self.verified_body.clear();
            self.verified_body.extend_from_slice(candidate);
            self.verified_offset = Some(offset);
            return Ok(true);
        }
        // The body starts in the file, so it lies wholly there:
        // `BufWriter::write_all` either buffers a write whole or flushes the
        // buffer and then places the write whole. Only a flush that failed part
        // way can leave a body across both. Such a body reads back short or as
        // other bytes, so the add fails or stores the candidate anew. It never
        // aliases the candidate to the wrong bytes.
        let position = self.spool_data_start() + offset;
        let reader = match &mut self.spool_reader {
            Some(reader) => reader,
            slot @ None => slot.insert(File::open(&self.temp_path)?),
        };
        // Cleared first, so a failed read cannot leave the copy labelled
        // with the offset of the body it held before.
        self.verified_offset = None;
        self.verified_body.resize(candidate.len(), 0);
        reader.seek(SeekFrom::Start(position))?;
        reader.read_exact(&mut self.verified_body)?;
        self.verified_offset = Some(offset);
        Ok(self.verified_body == candidate)
    }

    /// Finalize the PMTiles file.
    ///
    /// Reads tile data from temp file and assembles the final PMTiles archive
    /// with header, directory, metadata, and tile data sections.
    ///
    /// The temp file is deleted after successful finalization.
    ///
    /// # Errors
    ///
    /// Returns an error if assembling or writing the archive fails, or if
    /// `output_path` differs from the one a tail-layout writer was created for.
    pub fn finalize(mut self, output_path: &Path) -> Result<StreamingWriteStats> {
        // Assemble the complete archive (byte-identical to the last checkpoint,
        // if any). This flushes the temp buffer in place but leaves the handle
        // open so we can close it deterministically below. Nothing is added
        // after this assembly, so a packed assembly may consume the spool.
        self.consume_spool = true;
        let mode = self.write_archive(output_path)?;

        // Close the spool handles before touching the file by path.
        drop(self.temp_file.take());
        drop(self.spool_reader.take());

        match mode {
            // Tail layout: the spool already *is* the finished archive, sitting
            // at `<output>.partial`. Publishing is one rename — no copy, and no
            // window in which the output exists but is incomplete.
            ArchiveWriteMode::Tail => {
                // A failed rename leaves a *complete, correct* archive at
                // `self.temp_path`. Say so in the error: the only other
                // mention of the path is a `log::info!` in `Drop`, which is a
                // no-op for Python callers and embedders with no log backend
                // installed (#528 review, F3).
                #[cfg(test)]
                crate::atomic_output::observe_rename_target(output_path);
                std::fs::rename(&self.temp_path, output_path).map_err(|error| {
                    WriteError::Publish {
                        error,
                        kept: self.temp_path.clone(),
                    }
                })?;
                // The output is now complete, so a previous run's salvage
                // copy of the same output is dead weight (#528 review, F2).
                let _ = std::fs::remove_file(prev_partial_path_for(output_path));
            }
            // Packed layout: the archive was assembled elsewhere and already
            // renamed over the output; the spool is now dead weight.
            ArchiveWriteMode::FullCopy => {
                let _ = std::fs::remove_file(&self.temp_path);
            }
        }

        // Mark as finalized so Drop doesn't try to clean up again
        self.finalized = true;

        Ok(self.stats.clone())
    }

    /// Write a valid, self-contained PMTiles archive containing every tile
    /// added so far, *without* consuming the writer or closing the temp file
    /// (Issue #229 — salvageable output).
    ///
    /// The export loop calls this after each finished level so an interrupted
    /// run still yields a valid archive capped at the last completed zoom
    /// instead of losing hours of compute. `finalize` routes through the same
    /// assembler, so the final archive is byte-identical whether or not any
    /// intermediate checkpoints were taken.
    ///
    /// Under the spooled layout the archive is written to a sibling
    /// `<output>.partial` file and then atomically renamed over `output_path`,
    /// so a kill mid-write never corrupts a previously-checkpointed archive.
    /// Under the tail layout (#459) `<output>.partial` *is* the live archive
    /// and is left in place — see [`Self::with_tail_layout`] and
    /// [`Self::salvage_path`].
    ///
    /// # Errors
    ///
    /// Returns an error if assembling or writing the archive fails, or if
    /// `output_path` differs from the one a tail-layout writer was created for.
    pub fn checkpoint(&mut self, output_path: &Path) -> Result<()> {
        // A checkpoint is salvage that may lack deeper branches, so it never
        // claims variable depth (#803).
        let variable_depth = self.variable_depth.take();
        let written = self.write_archive(output_path);
        self.variable_depth = variable_depth;
        // Assembly stopped the writeback thread; tiles keep coming.
        if written? == ArchiveWriteMode::Tail {
            self.start_writeback();
        }
        Ok(())
    }

    /// Shared archive assembler backing both [`checkpoint`](Self::checkpoint)
    /// and [`finalize`](Self::finalize). Flushes the temp buffer in place (the
    /// handle stays open so the writer remains usable), builds the header,
    /// directories and metadata, then hands them to whichever layout this
    /// writer uses. Returns the layout actually used, which is what tells
    /// `finalize` whether publishing is a rename or already done.
    fn write_archive(&mut self, output_path: &Path) -> Result<ArchiveWriteMode> {
        self.stop_writeback()
            .map_err(|e| WriteError::io("background writeback", e))?;
        let sections = self.build_sections(output_path)?;

        // The tail layout is legal only while header + root fit the reserved
        // prefix. `make_root_leaves` targets exactly that budget
        // (`MAX_ROOT_DIR_BYTES == 16384 - 127`) and spills into leaves to stay
        // under it, so this holds by construction. If it ever stops holding,
        // writing the root anyway would run it into the tile data: fall back to
        // the packed layout — a slow checkpoint beats a corrupt archive.
        let root_fits = !self.force_tail_root_overflow
            && (HEADER_BYTES as u64 + sections.root_bytes.len() as u64) <= TAIL_LAYOUT_PREFIX_BYTES;

        match &self.layout {
            SpoolLayout::Tail {
                output_path: reserved,
            } => {
                if reserved != output_path {
                    return Err(WriteError::WrongOutput {
                        reserved: partial_path_for(reserved),
                        requested: output_path.to_path_buf(),
                    }
                    .into());
                }
                if !root_fits {
                    log::error!(
                        "PMTiles writer: root directory ({} bytes) does not fit the \
                         {TAIL_LAYOUT_PREFIX_BYTES}-byte tail-layout prefix; falling back to \
                         the packed layout, which re-copies the tile data on every checkpoint",
                        sections.root_bytes.len()
                    );
                    self.tail_fell_back = true;
                    self.write_packed_archive(&sections, output_path)?;
                    return Ok(ArchiveWriteMode::FullCopy);
                }
                self.write_tail_archive(&sections)?;
                self.tail_checkpoints += 1;
                Ok(ArchiveWriteMode::Tail)
            }
            SpoolLayout::Spooled => {
                self.write_packed_archive(&sections, output_path)?;
                Ok(ArchiveWriteMode::FullCopy)
            }
        }
    }

    /// Flush the spool and build everything an archive needs besides the tile
    /// bytes: the root and leaf directories, the metadata JSON, and the
    /// honestly-derived `clustered` flag. Layout-independent, so both layouts
    /// write the same directories over the same tile bytes.
    fn build_sections(&mut self, output_path: &Path) -> Result<ArchiveSections> {
        // Flush buffered tile bytes to the spool on disk without consuming
        // the handle — the writer must stay usable after a checkpoint.
        match self.temp_file.as_mut() {
            Some(tf) => tf
                .flush()
                .map_err(|e| WriteError::io("flush temp file", e))?,
            None => return Err(WriteError::Finalized.into()),
        }

        // Sort entries by tile_id for clustered mode. Tile ids are unique, so
        // this is deterministic and idempotent — re-sorting between checkpoints
        // and later adds yields the same final ordering as sorting once.
        self.entries.sort_by_key(|e| e.tile_id);

        // Whether the directory this run is about to write is *actually*
        // clustered — sorting by tile_id (above) does not imply it. Callers
        // add tiles in whatever order they discover them (ascending tile id
        // for export, since #506; tile-id order for a pyramid merge), and the
        // offsets in `self.entries` reflect add order, not tile-id order.
        // Deriving the header flag from those offsets, after the sort, means
        // the flag can never claim more than the bytes on disk actually
        // deliver. Layout-independent: the tail layout shifts where tile
        // data *starts*, not the relative offsets these entries hold (#459).
        //
        // Fast path: ascending adds imply clustered by construction, so the
        // production case (#506 export, #510 merge) never pays for the
        // predicate. Each add either appends fresh bytes at `current_offset`
        // -- which is exactly the running end of the tile data -- or is a
        // dedup back-reference to the *exact* offset and length some earlier
        // add recorded in `dedup_cache`. Both are what
        // `offsets_are_clustered` accepts, and ascending adds mean the
        // tile_id sort above left the entries in add order, so walking the
        // directory walks the appends in the order they happened. The
        // predicate stays as the honest fallback for out-of-order callers
        // (and as what `verify_clustered` re-derives from disk), but it
        // allocates a hash map proportional to the unique-offset count --
        // measured ~2.4 GB steady at planet scale, at peak RSS -- so it must
        // not run when the answer is already known.
        let clustered = self.adds_ascending || self.entries_are_clustered();

        // `expect_clustered`'s `debug_assert!` (in `note_add`)
        // catches an ordering regression while adding tiles, but only in a
        // debug build — a release build silently ships a `clustered: false`
        // archive with no signal at all (#506 review, F6). This is the
        // release-mode fallback: the caller promised ascending adds and the
        // derived flag says the promise was not kept, so say so at `warn`
        // rather than staying silent. Not an error — the archive is still
        // valid, just not what the caller asked for.
        if self.expect_clustered && !clustered {
            log::warn!(
                "PMTiles writer: caller opted into ascending-tile-id adds \
                 (expect_clustered) for {}, but the written archive is not \
                 actually clustered -- an add arrived out of tile-id order \
                 and this build has debug assertions disabled, so the \
                 regression only surfaces here",
                output_path.display()
            );
        }

        // Build run-length encoded directory entries
        let dir_entries = self.build_directory_entries();

        // Build directory structure with leaf directories if needed (Issue #88)
        // This ensures root directory fits in the initial 16KB HTTP range request
        let dir_layout = make_root_leaves(&dir_entries, self.internal_compression)
            .map_err(|e| WriteError::io("build directory", e))?;

        // Build metadata JSON
        let metadata = self.build_metadata_json();
        let compressed_metadata = encode_metadata(&metadata, self.internal_compression)?;

        Ok(ArchiveSections {
            root_bytes: dir_layout.root_bytes,
            leaves_bytes: dir_layout.leaves_bytes,
            metadata: compressed_metadata,
            dir_entry_count: dir_entries.len() as u64,
            clustered,
        })
    }

    /// Stamp the header for a given section placement. The caller decides
    /// where the sections sit; everything else — counts, zoom range, bounds,
    /// compression — is the writer's state and is identical across layouts.
    fn build_header(
        &self,
        sections: &ArchiveSections,
        metadata_offset: u64,
        leaf_dirs_offset: u64,
        tile_data_offset: u64,
    ) -> Header {
        Header {
            root_dir_offset: HEADER_BYTES as u64,
            root_dir_length: sections.root_bytes.len() as u64,
            json_metadata_offset: metadata_offset,
            json_metadata_length: sections.metadata.len() as u64,
            // Always the section position, never 0.
            //
            // go-pmtiles REJECTS an archive whose leaf-directory offset is 0:
            //
            //     Failed to verify archive, Leaf directories offset=0 must not be 0
            //
            // Pointing it at the (empty) leaf section instead verifies clean.
            // Zeroing it affected every small archive written through this
            // path, which is the production one.
            leaf_dirs_offset,
            leaf_dirs_length: sections.leaves_bytes.len() as u64,
            tile_data_offset,
            tile_data_length: self.current_offset,
            addressed_tiles_count: self.stats.total_tiles,
            tile_entries_count: sections.dir_entry_count,
            tile_contents_count: self.stats.unique_tiles,
            clustered: sections.clustered,
            internal_compression: self.internal_compression,
            tile_compression: self.tile_compression,
            tile_type: self.tile_type,
            // DIVERGENCE FROM TIPPECANOE: header zoom range = actual tiles.
            // Tippecanoe stamps the requested -Z/-z range in the header even
            // when the coarse zooms are empty (golden
            // tests/fixtures/golden/open-buildings.pmtiles: header z0..z10).
            // We stamp the zooms that actually hold tiles because
            // `go-pmtiles verify` rejects a wider header (#529, #522); a
            // declared range (#380) lives only in `vector_layers`. Renderers
            // building TileJSON from the header see the narrower range --
            // the empty zooms render identically. See context/ARCHITECTURE.md.
            min_zoom: self.actual_min_zoom(),
            max_zoom: self.actual_max_zoom(),
            min_lon: self.bounds.lng_min,
            min_lat: self.bounds.lat_min,
            max_lon: self.bounds.lng_max,
            max_lat: self.bounds.lat_max,
            center_zoom: if self.entries.is_empty() {
                0
            } else {
                (self.actual_min_zoom() + self.actual_max_zoom()) / 2
            },
            center_lon: (self.bounds.lng_min + self.bounds.lng_max) / 2.0,
            center_lat: (self.bounds.lat_min + self.bounds.lat_max) / 2.0,
        }
    }

    /// Tail-directory assembly (#459): rewrite only the prefix and the tail.
    ///
    /// ```text
    /// [0]      header (127 B)
    /// [127]    root directory
    /// [..]     zero padding            <- the only slack go-pmtiles tolerates
    /// [16384]  tile data               <- written once, never copied
    /// [..]     json metadata           }  rebuilt each checkpoint;
    /// [..]     leaf directories        }  overwritten by the next tiles
    /// ```
    ///
    /// Order matters for crash-consistency: the tail is written and flushed
    /// *before* the prefix that points at it, and the prefix lives entirely
    /// below offset 16384, so a torn prefix write cannot touch a tile byte.
    /// The next checkpoint rebuilds both from the tile data, which is the only
    /// section this function never writes.
    fn write_tail_archive(&mut self, sections: &ArchiveSections) -> Result<()> {
        let data_end = TAIL_LAYOUT_PREFIX_BYTES + self.current_offset;
        let metadata_offset = data_end;
        let leaf_dirs_offset = metadata_offset + sections.metadata.len() as u64;
        let header = self.build_header(
            sections,
            metadata_offset,
            leaf_dirs_offset,
            TAIL_LAYOUT_PREFIX_BYTES,
        );

        // A second handle: the spool's own `BufWriter` keeps its cursor at the
        // tile-data end so the next `add_tile` appends straight over the tail
        // we are about to write, which is exactly what makes the tail cheap.
        let mut file = File::options()
            .write(true)
            .open(&self.temp_path)
            .map_err(|e| WriteError::io("reopen partial", e))?;

        // Drop the previous checkpoint's tail before appending this one, so the
        // file length is always exactly `16384 + tile + metadata + leaves` —
        // go-pmtiles' padded-length rule admits no other slack.
        file.set_len(data_end)
            .map_err(|e| WriteError::io("truncate tail", e))?;
        file.seek(SeekFrom::Start(data_end))
            .map_err(|e| WriteError::io("seek to tail", e))?;
        file.write_all(&sections.metadata)
            .map_err(|e| WriteError::io("write metadata", e))?;
        file.write_all(&sections.leaves_bytes)
            .map_err(|e| WriteError::io("write leaf directories", e))?;
        file.sync_data()
            .map_err(|e| WriteError::io("sync tail", e))?;

        // Publish by overwriting the prefix last, in one write: until the
        // header lands, the archive still describes the previous checkpoint.
        let mut prefix = vec![0u8; TAIL_LAYOUT_PREFIX_BYTES as usize];
        prefix[..HEADER_BYTES].copy_from_slice(&header.to_bytes());
        prefix[HEADER_BYTES..HEADER_BYTES + sections.root_bytes.len()]
            .copy_from_slice(&sections.root_bytes);
        file.seek(SeekFrom::Start(0))
            .map_err(|e| WriteError::io("seek to prefix", e))?;
        file.write_all(&prefix)
            .map_err(|e| WriteError::io("write prefix", e))?;
        file.sync_all()
            .map_err(|e| WriteError::io("sync archive", e))?;

        // The prefix on disk now describes this file exactly, so the file is
        // a valid archive again until the next append lands on the tail.
        self.tail_dirty = false;

        self.stats.checkpoint_bytes_written += prefix.len() as u64
            + sections.metadata.len() as u64
            + sections.leaves_bytes.len() as u64;

        Ok(())
    }

    /// Packed assembly: `Header | Root | Metadata | Leaves | Tile Data`, built
    /// in a sibling file and atomically renamed over `output_path`. Every call
    /// copies the whole tile spool, which is what #459 exists to avoid — this
    /// path remains for the spooled layout (callers that never hand the writer
    /// an output path up front) and as the tail layout's fallback.
    fn write_packed_archive(
        &mut self,
        sections: &ArchiveSections,
        output_path: &Path,
    ) -> Result<()> {
        let metadata_offset = HEADER_BYTES as u64 + sections.root_bytes.len() as u64;
        let leaf_dirs_offset = metadata_offset + sections.metadata.len() as u64;
        let tile_data_offset = leaf_dirs_offset + sections.leaves_bytes.len() as u64;
        let header = self.build_header(
            sections,
            metadata_offset,
            leaf_dirs_offset,
            tile_data_offset,
        );

        let partial_path = match &self.layout {
            SpoolLayout::Spooled => partial_path_for(output_path),
            // The tail layout's spool IS `<output>.partial`; assembling into it
            // would mean writing over the file we are reading the tile data
            // from. Use a distinct sibling for the (never-in-practice) fallback.
            SpoolLayout::Tail { .. } => {
                let mut os = output_path.as_os_str().to_owned();
                os.push(".partial-packed");
                PathBuf::from(os)
            }
        };

        #[expect(
            clippy::disallowed_methods,
            reason = "#427: checkpoint writer owns the partial file, renamed only after finalization"
        )] // #779: .partial, renamed at finish
        let output_file = File::create(&partial_path).map_err(|e| {
            WriteError::io(format!("create output file {}", partial_path.display()), e)
        })?;
        let mut writer = BufWriter::new(output_file);

        writer
            .write_all(&header.to_bytes())
            .map_err(|e| WriteError::io("write header", e))?;
        writer
            .write_all(&sections.root_bytes)
            .map_err(|e| WriteError::io("write root directory", e))?;
        writer
            .write_all(&sections.metadata)
            .map_err(|e| WriteError::io("write metadata", e))?;
        if !sections.leaves_bytes.is_empty() {
            writer
                .write_all(&sections.leaves_bytes)
                .map_err(|e| WriteError::io("write leaf directories", e))?;
        }

        // Copy tile data from the spool. Under the tail layout the tile bytes
        // start after the reserved prefix rather than at byte 0.
        let data_start = self.spool_data_start();
        // NTFS allocates a file up to its last byte unless marked sparse, so
        // on Windows a back-to-front copy would save no disk.
        if self.consume_spool && !cfg!(windows) {
            let output_file = writer
                .into_inner()
                .map_err(|e| WriteError::io("flush output", e.into_error()))?;
            self.copy_spool_consuming(&output_file, data_start, tile_data_offset)?;
            drop(output_file);
            return self.publish_packed(&partial_path, output_path, tile_data_offset);
        }
        let mut temp_reader =
            File::open(&self.temp_path).map_err(|e| WriteError::io("reopen temp file", e))?;
        if data_start > 0 {
            temp_reader
                .seek(SeekFrom::Start(data_start))
                .map_err(|e| WriteError::io("seek temp file", e))?;
        }
        std::io::copy(&mut temp_reader.take(self.current_offset), &mut writer)
            .map_err(|e| WriteError::io("copy tile data", e))?;

        writer
            .flush()
            .map_err(|e| WriteError::io("flush output", e))?;
        // Close the output handle before renaming so the bytes are fully on disk.
        drop(writer);
        self.publish_packed(&partial_path, output_path, tile_data_offset)
    }

    /// Atomically rename an assembled packed archive over `output_path`.
    fn publish_packed(
        &mut self,
        partial_path: &Path,
        output_path: &Path,
        tile_data_offset: u64,
    ) -> Result<()> {
        // Atomically publish the assembled archive.
        #[cfg(test)]
        crate::atomic_output::observe_rename_target(output_path);
        std::fs::rename(partial_path, output_path).map_err(|e| {
            WriteError::io(
                format!(
                    "publish archive {} over {}",
                    partial_path.display(),
                    output_path.display()
                ),
                e,
            )
        })?;

        self.stats.checkpoint_bytes_written += tile_data_offset + self.current_offset;

        Ok(())
    }

    /// Copy the spool's tile data into `output` at `tile_data_offset`,
    /// last chunk first, truncating the spool behind each chunk.
    ///
    /// A front-to-back copy holds the spool and the finished output on disk
    /// at once, so a packed assembly (merge, the pyramid build) peaked at
    /// inputs + spool + output, three times the archive. Copied back to
    /// front, the output is written sparsely from its end (unwritten bytes
    /// are holes on APFS, ext4 and XFS) and the spool shrinks as the
    /// output grows, so the two together never hold more than the tile data
    /// plus one [`SPOOL_COPY_CHUNK`]. The bytes written are the same, at the
    /// same offsets, as the forward copy's. On a filesystem without sparse
    /// files the result is still correct; only the saving is lost.
    ///
    /// Destroys the spool, so only [`Self::finalize`]'s assembly uses it: an
    /// error here leaves no archive to salvage, as a failed forward copy
    /// left none either.
    fn copy_spool_consuming(
        &mut self,
        output: &File,
        data_start: u64,
        tile_data_offset: u64,
    ) -> Result<()> {
        let mut spool = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&self.temp_path)
            .map_err(|e| WriteError::io("reopen temp file", e))?;
        let mut out = output;
        let chunk_len = self.spool_copy_chunk.min(self.current_offset).max(1);
        let mut buf = vec![0u8; usize::try_from(chunk_len).unwrap_or(usize::MAX)];
        let mut end = self.current_offset;
        while end > 0 {
            let start = end.saturating_sub(chunk_len);
            let piece = &mut buf[..usize::try_from(end - start).expect("at most one chunk")];
            spool
                .seek(SeekFrom::Start(data_start + start))
                .and_then(|_| spool.read_exact(piece))
                .map_err(|e| WriteError::io("read temp file", e))?;
            out.seek(SeekFrom::Start(tile_data_offset + start))
                .and_then(|_| out.write_all(piece))
                .map_err(|e| WriteError::io("copy tile data", e))?;
            spool
                .set_len(data_start + start)
                .map_err(|e| WriteError::io("truncate temp file", e))?;
            end = start;
        }
        Ok(())
    }

    /// Byte offset at which tile data begins inside this writer's spool file.
    fn spool_data_start(&self) -> u64 {
        match self.layout {
            SpoolLayout::Tail { .. } => TAIL_LAYOUT_PREFIX_BYTES,
            SpoolLayout::Spooled => 0,
        }
    }

    /// Whether `self.entries`, already sorted by `tile_id`, is genuinely
    /// clustered: see [`offsets_are_clustered`] for the predicate. Must be
    /// called after the `tile_id` sort in [`Self::write_archive`] — before it,
    /// `self.entries` is in add order, which is not necessarily tile-id order
    /// for every caller (a pyramid merge, say, may still add out of order),
    /// and the check would be meaningless. Export itself now adds in
    /// ascending tile-id order already (#506), but this function does not —
    /// and should not — assume that of every caller; it re-derives the truth
    /// from the sorted offsets regardless of how `self.entries` got here.
    fn entries_are_clustered(&self) -> bool {
        offsets_are_clustered(self.entries.iter().map(|e| (e.offset, u64::from(e.length))))
    }

    /// Build directory entries with run-length encoding for consecutive identical tiles.
    fn build_directory_entries(&self) -> Vec<DirEntry> {
        let mut dir_entries = Vec::new();

        for entry in &self.entries {
            // Check if this extends the previous entry's run
            if let Some(last) = dir_entries.last_mut() {
                let last_entry: &mut DirEntry = last;
                if last_entry.offset == entry.offset
                    && entry.tile_id == last_entry.tile_id + last_entry.run_length as u64
                {
                    if let Some(extended) = last_entry.run_length.checked_add(entry.run_length) {
                        last_entry.run_length = extended;
                        continue;
                    }
                }
            }

            dir_entries.push(DirEntry {
                tile_id: entry.tile_id,
                offset: entry.offset,
                length: entry.length,
                run_length: entry.run_length,
            });
        }

        dir_entries
    }

    /// Build metadata JSON string.
    fn build_metadata_json(&self) -> String {
        let min_z = self.layer_min_zoom();
        let max_z = self.layer_max_zoom();

        let tilestats_json = self.build_tilestats_json();
        let vector_layers = match &self.vector_layers_json {
            Some(json) => json.clone(),
            None => {
                single_vector_layer_json(&self.layer_name, min_z, max_z, &self.build_fields_json())
            }
        };

        let mut json = metadata_json(
            &vector_layers,
            &tilestats_json,
            &self.metadata,
            self.tile_type,
        );
        if let Some(max_zoom) = self.variable_depth {
            json.pop();
            json.push_str(&format!(
                r#","{VARIABLE_DEPTH_KEY}":{{"enabled":true,"canonical_maxzoom":{max_zoom}}}}}"#
            ));
        }
        json
    }

    fn build_fields_json(&self) -> String {
        fields_json(&self.fields)
    }

    fn build_tilestats_json(&self) -> String {
        match &self.layer_stats {
            Some(layers) => tilestats_json(layers),
            None => tilestats_json(&[(
                self.layer_name.clone(),
                self.total_features,
                self.fields.len(),
            )]),
        }
    }
}

impl Drop for StreamingPmtilesWriter {
    fn drop(&mut self) {
        // Not left syncing a file this drop may remove.
        let _ = self.stop_writeback();
        if self.finalized {
            return;
        }
        match self.layout {
            // A scratch file in TMPDIR: nothing to salvage, always remove it.
            SpoolLayout::Spooled => {
                let _ = std::fs::remove_file(&self.temp_path);
            }
            // `<output>.partial` is the salvage artifact (#459) — but only once
            // a checkpoint has made it an archive. Before that it is a prefix
            // of zeros plus loose tile bytes, which would just be litter beside
            // the user's output.
            SpoolLayout::Tail { .. } => {
                if self.tail_checkpoints == 0 {
                    let _ = std::fs::remove_file(&self.temp_path);
                } else if self.tail_dirty {
                    log::info!(
                        "[pmtiles] run ended without finalize, mid-level; {} holds the tile \
                         data but its header was invalidated by the tiles added after the \
                         last checkpoint, so it is not a readable archive",
                        self.temp_path.display()
                    );
                } else {
                    log::info!(
                        "[pmtiles] run ended without finalize; salvageable archive left at {}",
                        self.temp_path.display()
                    );
                }
            }
        }
    }
}

// ============================================================================
// Tests (TDD)
// ============================================================================

#[cfg(test)]
mod tests {

    /// #427: the packed-layout spool is a `tempfile` (`O_EXCL`, private,
    /// random name) in the requested directory, distinct per writer, and gone
    /// once the writer is dropped.
    #[test]
    fn spool_files_are_unique_private_and_removed_on_drop() {
        use super::StreamingPmtilesWriter;
        use crate::Compression;
        let dir = tempfile::tempdir().unwrap();
        let a = StreamingPmtilesWriter::with_temp_dir(Compression::Gzip, dir.path().to_path_buf())
            .unwrap();
        let b = StreamingPmtilesWriter::with_temp_dir(Compression::Gzip, dir.path().to_path_buf())
            .unwrap();
        assert_ne!(a.temp_path(), b.temp_path());
        for w in [&a, &b] {
            assert_eq!(w.temp_path().parent().unwrap(), dir.path());
            assert!(w.temp_path().exists());
            let name = w.temp_path().file_name().unwrap().to_string_lossy();
            assert!(
                name.starts_with("tylertoo-spool-") && name.ends_with(".tmp"),
                "spool name: {name}"
            );
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mode = std::fs::metadata(w.temp_path())
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777;
                assert_eq!(
                    mode, 0o600,
                    "spool must be private to the owner, got {mode:o}"
                );
            }
        }
        drop(a);
        drop(b);
        let left: Vec<_> = std::fs::read_dir(dir.path()).unwrap().collect();
        assert!(left.is_empty(), "spool files leaked: {left:?}");
    }

    /// An archive whose directory outgrows the spec's 16 KiB root budget must
    /// spill into leaf directories. Writing one oversized root instead makes a
    /// file readers reject: go-pmtiles reads the first 16 KiB of root and
    /// panics slicing past it ("slice bounds out of range [:48771] with
    /// capacity 16384" on a 23,559-tile pyramid). Only tiny archives were ever
    /// written through this path, so it stayed hidden.
    #[test]
    fn large_archive_spills_into_leaf_directories() {
        let mut writer = StreamingPmtilesWriter::new(Compression::Gzip).unwrap();
        // Matching the scale that exposed this: tens of thousands of tiles, so
        // the entry offsets and lengths do not delta-encode down to nothing.
        // z8 is 256x256, comfortably more than 24,000 addresses.
        // Gapped addresses, all distinct: a real pyramid's tiles are sparse, so
        // the tile-id deltas are large and the directory does not compress to
        // nothing the way a solid block of sequential ids would.
        // Irregular lengths from a tiny LCG, so the entry offsets are the
        // uneven numbers a real archive has. A regular pattern gzips down to
        // nothing and never reaches the budget this test is about.
        let mut rng = 0x2545_F491_4F6C_DD1Du64;
        for i in 0..40_000u32 {
            let (x, y) = ((i % 200) * 20, (i / 200) * 20);
            rng = rng
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            // Pre-compressed, the path a band merge uses: it also skips 40k
            // gzip calls that would make this test take half a minute.
            let len = 64 + (rng >> 33) as usize % 4096;
            let body = vec![(i % 251) as u8; len];
            let hash = crate::dedup::TileHasher::hash(&body);
            writer
                .add_tile_precompressed(crate::tile::TileCoord { z: 14, x, y }, hash, &body, len, 0)
                .unwrap();
        }
        let tmp = tempfile::NamedTempFile::new().unwrap();
        writer.finalize(tmp.path()).unwrap();

        let bytes = std::fs::read(tmp.path()).unwrap();
        let header = Header::from_bytes(&bytes).unwrap();
        assert!(
            header.root_dir_length <= 16384,
            "root directory must fit the spec budget, got {}",
            header.root_dir_length
        );
        assert!(
            header.leaf_dirs_length > 0,
            "an archive too big for one root must have leaf directories"
        );
        // Sections must not overlap: leaves sit between metadata and tile data.
        assert_eq!(
            header.leaf_dirs_offset,
            header.json_metadata_offset + header.json_metadata_length
        );
        assert_eq!(
            header.tile_data_offset,
            header.leaf_dirs_offset + header.leaf_dirs_length
        );

        // Structure is not the point -- READABILITY is. The bug this fixes
        // produced a file whose header looked perfectly reasonable, which is
        // exactly why it survived: a wrong leaf-offset base would satisfy every
        // assertion above and still hand a reader garbage. So walk the
        // directories the way a reader does and check the bytes come back.
        let read_dir = |raw: &[u8]| -> Vec<DirEntry> {
            let plain = compression::decompress_capped(
                raw,
                header.internal_compression,
                compression::MAX_INTERNAL_BYTES,
            )
            .unwrap();
            decode_directory(&plain).expect("directory must decode")
        };
        let root = read_dir(
            &bytes[header.root_dir_offset as usize
                ..(header.root_dir_offset + header.root_dir_length) as usize],
        );
        assert!(
            root.iter().any(|e| e.run_length == 0),
            "a spilled archive's root must contain at least one leaf pointer"
        );

        let mut found: HashMap<u64, Vec<u8>> = HashMap::new();
        for e in &root {
            let leaves = if e.run_length == 0 {
                // A leaf pointer: `offset` is relative to leaf_dirs_offset.
                let start = (header.leaf_dirs_offset + e.offset) as usize;
                read_dir(&bytes[start..start + e.length as usize])
            } else {
                vec![e.clone()]
            };
            for le in leaves {
                let start = (header.tile_data_offset + le.offset) as usize;
                found.insert(
                    le.tile_id,
                    bytes[start..start + le.length as usize].to_vec(),
                );
            }
        }
        assert_eq!(found.len(), 40_000, "every tile must be addressable");

        // Spot-check content at both ends and the middle. The payload is a run
        // of `(i % 251)` bytes, so a mis-resolved pointer gives a wrong byte.
        for i in [0u32, 1, 19_899, 39_998, 39_999] {
            let (x, y) = ((i % 200) * 20, (i / 200) * 20);
            let data = found
                .get(&tile_id(14, x, y))
                .unwrap_or_else(|| panic!("tile {i} (z14/{x}/{y}) not found"));
            let want = (i % 251) as u8;
            assert!(
                data.iter().all(|&b| b == want),
                "tile {i} (z14/{x}/{y}) resolved to the wrong bytes: \
                 expected all {want}, got {:?}..",
                &data[..data.len().min(8)]
            );
        }
    }
    use super::*;
    use std::fs;

    // -------------------------------------------------------------------------
    // Tail-directory layout (#459)
    // -------------------------------------------------------------------------

    /// A deterministic, dedup-proof tile payload: distinct bytes AND distinct
    /// length per index, so no two tiles collide in the dedup cache and a
    /// mis-resolved directory entry yields visibly wrong bytes.
    fn tail_payload(i: u32) -> Vec<u8> {
        vec![(i % 251) as u8 + 1; 200 + (i as usize % 97)]
    }

    /// `(z, x, y)` for the i-th tile of the tail-layout fixtures, ascending in
    /// PMTiles tile id so the writer's clustered contract holds.
    fn tail_coord(i: u32) -> (u8, u32, u32) {
        let (z, x, y) = tile_id_to_zxy(tile_id(8, 0, 0) + u64::from(i)).unwrap();
        (z, x, y)
    }

    /// Every tile an archive addresses, read the way a client does: parse the
    /// header, walk root + leaf directories, slice at `tile_data_offset`.
    fn read_archive_tiles(bytes: &[u8]) -> HashMap<u64, Vec<u8>> {
        let header = Header::from_bytes(bytes).expect("header must parse");
        let entries = read_all_entries(bytes, &header).expect("directories must decode");
        let mut out = HashMap::new();
        for e in &entries {
            for r in 0..u64::from(e.run_length.max(1)) {
                let start = (header.tile_data_offset + e.offset) as usize;
                let end = start + e.length as usize;
                assert!(end <= bytes.len(), "entry points past EOF");
                out.insert(e.tile_id + r, bytes[start..end].to_vec());
            }
        }
        out
    }

    /// Both layouts must produce the same *archive*, and the tail layout must
    /// produce the same bytes whether or not checkpoints ran along the way.
    /// The whole point of #459 is that checkpoints stop costing tile-data I/O —
    /// not that they change what lands on disk.
    #[test]
    fn tail_checkpoint_then_finalize_is_byte_identical() {
        let dir = tempfile::tempdir().unwrap();
        let with_ckpt = dir.path().join("with.pmtiles");
        let without = dir.path().join("without.pmtiles");

        for (out, checkpoints) in [(&with_ckpt, true), (&without, false)] {
            let mut w = StreamingPmtilesWriter::with_tail_layout(out, Compression::Gzip).unwrap();
            w.set_layer_name("tail");
            w.set_expect_clustered(true);
            for i in 0..40u32 {
                let (z, x, y) = tail_coord(i);
                w.add_tile(z, x, y, &tail_payload(i)).unwrap();
                if checkpoints && i % 7 == 0 {
                    w.checkpoint(out).unwrap();
                }
            }
            w.finalize(out).unwrap();
        }

        assert_eq!(
            fs::read(&with_ckpt).unwrap(),
            fs::read(&without).unwrap(),
            "checkpointing must not change the final archive"
        );
        // And the spool must be gone: `<output>.partial` is renamed into place.
        assert!(!with_ckpt.with_extension("pmtiles.partial").exists());
    }

    /// The tail layout hands appended tile bytes to background writeback as
    /// they reach the file, so `finalize`'s `fdatasync` no longer waits on
    /// the whole archive's dirty pages (0.47 s of a 4 s `lines` run). Pinned
    /// by the count of background syncs: one per [`WRITEBACK_CHUNK_BYTES`]
    /// flushed, coalesced while one is running, so at least one here.
    #[cfg(target_os = "linux")]
    #[test]
    fn tail_layout_writes_back_while_tiles_append() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("wb.pmtiles");
        let mut w = StreamingPmtilesWriter::with_tail_layout(&out, Compression::None).unwrap();
        let tile = 64 * 1024;
        let tiles = 3 * WRITEBACK_CHUNK_BYTES / tile;
        for i in 0..tiles as u32 {
            // Distinct bodies, so every tile is appended, none deduplicated.
            let mut body = vec![0u8; tile as usize];
            body[..4].copy_from_slice(&i.to_le_bytes());
            w.add_tile(14, i, 0, &body).unwrap();
        }
        assert!(w.stop_writeback().unwrap() >= 1, "no background sync ran");
        w.finalize(&out).unwrap();
        assert!(fs::metadata(&out).unwrap().len() > 3 * WRITEBACK_CHUNK_BYTES);
    }

    thread_local! {
        /// Makes this thread's next writeback starts fail, as a failed
        /// thread spawn or descriptor dup would.
        pub(super) static FAIL_WRITEBACK_START: std::cell::Cell<bool> =
            const { std::cell::Cell::new(false) };
    }

    /// Export checkpoints every minute and each one stops the writeback
    /// thread, so a checkpoint must restart it, or writeback would end
    /// after the first minute of a long run.
    #[cfg(target_os = "linux")]
    #[test]
    fn writeback_restarts_after_a_checkpoint() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("restart.pmtiles");
        let mut w = StreamingPmtilesWriter::with_tail_layout(&out, Compression::None).unwrap();
        w.add_tile(0, 0, 0, &tail_payload(0)).unwrap();
        w.checkpoint(&out).unwrap();
        let tile = 64 * 1024;
        for i in 0..(3 * WRITEBACK_CHUNK_BYTES / tile) as u32 {
            let mut body = vec![0u8; tile as usize];
            body[..4].copy_from_slice(&i.to_le_bytes());
            w.add_tile(14, i, 0, &body).unwrap();
        }
        assert!(
            w.stop_writeback().unwrap() >= 1,
            "no sync after the checkpoint"
        );
        w.finalize(&out).unwrap();
    }

    /// Writeback only saves time, so a writer whose thread cannot start
    /// (spawn or descriptor dup failing) carries on without it, at creation
    /// and at a checkpoint's restart alike.
    #[test]
    fn writeback_that_cannot_start_does_not_fail_the_run() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("nothread.pmtiles");
        FAIL_WRITEBACK_START.with(|f| f.set(true));
        let made = StreamingPmtilesWriter::with_tail_layout(&out, Compression::Gzip);
        let mut w = made.expect("a writer without writeback");
        assert!(w.writeback.is_none());
        w.add_tile(0, 0, 0, &tail_payload(0)).unwrap();
        w.checkpoint(&out).expect("a checkpoint without writeback");
        w.add_tile(1, 0, 0, &tail_payload(1)).unwrap();
        FAIL_WRITEBACK_START.with(|f| f.set(false));
        w.finalize(&out).unwrap();
        assert_eq!(&fs::read(&out).unwrap()[..7], b"PMTiles");
    }

    /// A background sync that failed must fail the next checkpoint, not
    /// wait for `finalize`: the checkpoint's own sync runs on another
    /// descriptor, which may not see a writeback error the worker's already
    /// consumed, and would mark tile bytes salvageable that never reached
    /// the disk. The error stays latched, so `finalize` fails too.
    #[test]
    fn a_failed_background_sync_fails_the_next_checkpoint() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("eio.pmtiles");
        let mut w = StreamingPmtilesWriter::with_tail_layout(&out, Compression::Gzip).unwrap();
        w.add_tile(0, 0, 0, &tail_payload(0)).unwrap();
        // Swap in a worker whose sync fails, as an EIO on writeback would.
        w.stop_writeback().unwrap();
        let (wake, woken) = std::sync::mpsc::sync_channel::<()>(1);
        let thread = std::thread::spawn(move || {
            let _ = woken.recv();
            Err(std::io::Error::other("injected writeback failure"))
        });
        w.writeback = Some(Writeback {
            wake,
            thread,
            woken_at: 0,
        });

        let err = w
            .checkpoint(&out)
            .expect_err("checkpoint hid the failed sync");
        assert!(
            err.to_string().contains("injected writeback failure"),
            "{err}"
        );
        assert_eq!(w.tail_checkpoints, 0, "no salvageable checkpoint claimed");
        assert!(w.finalize(&out).is_err(), "the error must stay latched");
    }

    /// The mid-run salvage artifact is `<output>.partial`, and it must be a
    /// *complete, readable* archive as of every checkpoint — not merely a file
    /// The salvage artifact must never degrade from "valid" to
    /// "valid-looking and wrong" (#528 review, F1).
    ///
    /// The first tile appended after a checkpoint lands on top of that
    /// checkpoint's metadata and leaf directories, while the header in the
    /// prefix still points at them. Without the invalidating write, a crash
    /// in that window leaves a file whose magic, header and root directory
    /// all parse, whose leaf pointers resolve into tile bytes, and which
    /// therefore hands back garbage tiles with no error anywhere. Two things
    /// are pinned here: the file is *rejected* in that window, and it is a
    /// real archive again once the next checkpoint lands.
    #[test]
    fn tail_partial_is_detectably_invalid_between_checkpoint_and_next_checkpoint() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("salvage.pmtiles");
        let partial = dir.path().join("salvage.pmtiles.partial");

        let mut w = StreamingPmtilesWriter::with_tail_layout(&out, Compression::Gzip).unwrap();
        w.set_layer_name("tail");

        for i in 0..6u32 {
            let (z, x, y) = tail_coord(i);
            w.add_tile(z, x, y, &tail_payload(i)).unwrap();
        }
        w.checkpoint(&out).unwrap();

        // Baseline: a checkpoint with nothing added after it IS a valid
        // archive -- the existing property, kept pinned right here so the
        // two halves of the guarantee cannot drift apart.
        let bytes = fs::read(&partial).unwrap();
        Header::from_bytes(&bytes).expect("checkpoint alone leaves a valid archive");
        assert_eq!(read_archive_tiles(&bytes).len(), 6);

        // One more add, no checkpoint: the tail is now being overwritten, so
        // the file must be rejected rather than read.
        let (z, x, y) = tail_coord(6);
        w.add_tile(z, x, y, &tail_payload(6)).unwrap();

        let bytes = fs::read(&partial).unwrap();
        assert_ne!(
            &bytes[0..7],
            b"PMTiles",
            "the first post-checkpoint add must invalidate the on-disk prefix"
        );
        assert!(
            Header::from_bytes(&bytes).is_err(),
            "a partial written past its last checkpoint must be detectably invalid, \
             not silently readable"
        );

        // Simulate the crash: drop without finalizing. The file stays (a
        // checkpoint landed, so there are tiles worth keeping) and stays
        // invalid -- nothing repairs it behind our back.
        drop(w);
        assert!(partial.exists(), "a checkpointed partial survives the drop");
        assert!(
            Header::from_bytes(&fs::read(&partial).unwrap()).is_err(),
            "dropping the writer must not resurrect a half-overwritten archive"
        );
    }

    /// The invalidation is one write on a cold path, and the next checkpoint
    /// undoes it: after checkpoint -> add -> checkpoint the partial is a
    /// valid archive holding *both* generations of tiles.
    #[test]
    fn tail_partial_becomes_valid_again_at_the_next_checkpoint() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("again.pmtiles");
        let partial = dir.path().join("again.pmtiles.partial");

        let mut w = StreamingPmtilesWriter::with_tail_layout(&out, Compression::Gzip).unwrap();
        w.set_layer_name("tail");

        for i in 0..4u32 {
            let (z, x, y) = tail_coord(i);
            w.add_tile(z, x, y, &tail_payload(i)).unwrap();
        }
        w.checkpoint(&out).unwrap();

        for i in 4..9u32 {
            let (z, x, y) = tail_coord(i);
            w.add_tile(z, x, y, &tail_payload(i)).unwrap();
        }
        assert!(
            Header::from_bytes(&fs::read(&partial).unwrap()).is_err(),
            "invalid while the tail is being overwritten"
        );

        w.checkpoint(&out).unwrap();
        let bytes = fs::read(&partial).unwrap();
        let tiles = read_archive_tiles(&bytes);
        assert_eq!(tiles.len(), 9, "both generations are addressable again");
        for j in 0..9u32 {
            let (z, x, y) = tail_coord(j);
            let raw = tiles.get(&tile_id(z, x, y)).expect("tile present");
            let plain =
                compression::decompress_capped(raw, Compression::Gzip, compression::MAX_TILE_BYTES)
                    .unwrap();
            assert_eq!(plain, tail_payload(j), "tile {j} bytes after re-checkpoint");
        }

        w.finalize(&out).unwrap();
        Header::from_bytes(&fs::read(&out).unwrap()).unwrap();
    }

    /// A duplicate tile writes no bytes, so it cannot clobber the tail and
    /// must leave the checkpointed archive readable. The invalidation belongs
    /// to the append path only.
    #[test]
    fn tail_partial_survives_a_dedup_only_add_after_a_checkpoint() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("dedup.pmtiles");
        let partial = dir.path().join("dedup.pmtiles.partial");

        let mut w = StreamingPmtilesWriter::with_tail_layout(&out, Compression::Gzip).unwrap();
        w.set_layer_name("tail");
        for i in 0..4u32 {
            let (z, x, y) = tail_coord(i);
            w.add_tile(z, x, y, &tail_payload(i)).unwrap();
        }
        w.checkpoint(&out).unwrap();

        // Same bytes as tile 0 -- a dedup hit: a directory entry, no append.
        let (z, x, y) = tail_coord(9);
        w.add_tile(z, x, y, &tail_payload(0)).unwrap();

        let bytes = fs::read(&partial).unwrap();
        Header::from_bytes(&bytes).expect("a dedup-only add writes nothing, so nothing is stale");
        assert_eq!(
            read_archive_tiles(&bytes).len(),
            4,
            "still the last checkpoint's archive, unharmed"
        );
    }

    /// Constructing a writer must not destroy the previous run's salvage
    /// archive (#528 review, F2). `<output>.partial` is stepped aside to
    /// `<output>.partial.prev` before the new run reserves its prefix.
    #[test]
    fn constructing_a_tail_writer_preserves_an_earlier_partial() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("rerun.pmtiles");
        let partial = dir.path().join("rerun.pmtiles.partial");
        let prev = dir.path().join("rerun.pmtiles.partial.prev");

        // A crashed run's salvage archive, left behind.
        {
            let mut w = StreamingPmtilesWriter::with_tail_layout(&out, Compression::Gzip).unwrap();
            w.set_layer_name("first");
            for i in 0..5u32 {
                let (z, x, y) = tail_coord(i);
                w.add_tile(z, x, y, &tail_payload(i)).unwrap();
            }
            w.checkpoint(&out).unwrap();
        }
        let salvaged = fs::read(&partial).unwrap();
        assert_eq!(read_archive_tiles(&salvaged).len(), 5);

        // The rerun.
        let mut w = StreamingPmtilesWriter::with_tail_layout(&out, Compression::Gzip).unwrap();
        assert!(
            prev.exists(),
            "the earlier salvage archive must be moved aside, not truncated"
        );
        assert_eq!(
            fs::read(&prev).unwrap(),
            salvaged,
            "moved aside byte-for-byte"
        );

        w.set_layer_name("second");
        for i in 0..3u32 {
            let (z, x, y) = tail_coord(i);
            w.add_tile(z, x, y, &tail_payload(i)).unwrap();
        }
        w.finalize(&out).unwrap();

        assert_eq!(read_archive_tiles(&fs::read(&out).unwrap()).len(), 3);
        assert!(
            !prev.exists(),
            "a successful finalize clears the superseded salvage copy"
        );
    }

    /// whose header parses.
    #[test]
    fn tail_checkpoint_partial_is_a_valid_archive_at_every_step() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("salvage.pmtiles");
        let partial = dir.path().join("salvage.pmtiles.partial");

        let mut w = StreamingPmtilesWriter::with_tail_layout(&out, Compression::Gzip).unwrap();
        w.set_layer_name("tail");
        w.set_expect_clustered(true);
        assert_eq!(w.salvage_path(), Some(partial.as_path()));

        for i in 0..24u32 {
            let (z, x, y) = tail_coord(i);
            w.add_tile(z, x, y, &tail_payload(i)).unwrap();
            w.checkpoint(&out).unwrap();

            let bytes = fs::read(&partial).unwrap();
            let tiles = read_archive_tiles(&bytes);
            assert_eq!(
                tiles.len(),
                i as usize + 1,
                "checkpoint {i}: every tile added so far must be addressable"
            );
            for j in 0..=i {
                let (z, x, y) = tail_coord(j);
                let raw = tiles.get(&tile_id(z, x, y)).expect("tile must be present");
                let plain = compression::decompress_capped(
                    raw,
                    Compression::Gzip,
                    compression::MAX_TILE_BYTES,
                )
                .unwrap();
                assert_eq!(plain, tail_payload(j), "checkpoint {i}: tile {j} bytes");
            }
            // Metadata must survive at the tail too, not just the directories.
            let header = Header::from_bytes(&bytes).unwrap();
            let meta = compression::decompress_capped(
                &bytes[header.json_metadata_offset as usize
                    ..(header.json_metadata_offset + header.json_metadata_length) as usize],
                header.internal_compression,
                compression::MAX_INTERNAL_BYTES,
            )
            .unwrap();
            assert!(String::from_utf8(meta)
                .unwrap()
                .contains("\"vector_layers\""));
        }
        w.finalize(&out).unwrap();
        assert!(!partial.exists(), "finalize renames the partial into place");
    }

    /// The layout contract go-pmtiles `verify` enforces (verify.go v1.31.2,
    /// L84-89): a file's length must equal either `127 + root + metadata +
    /// leaves + tile_data` or `16384 + metadata + leaves + tile_data`. The tail
    /// layout targets the second form, so the sections must be exactly
    /// contiguous from offset 16384 on, with the *only* slack being the
    /// zero-padding between the root directory and 16384.
    #[test]
    fn tail_layout_sections_are_contiguous_and_sum_to_file_len() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("contig.pmtiles");
        let mut w = StreamingPmtilesWriter::with_tail_layout(&out, Compression::Gzip).unwrap();
        w.set_layer_name("tail");
        w.set_expect_clustered(true);
        // Enough entries to spill into leaf directories, so the leaf section is
        // non-empty and its placement at the tail is actually exercised.
        let mut rng = 0x2545_F491_4F6C_DD1Du64;
        for i in 0..30_000u32 {
            rng = rng
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            let len = 64 + (rng >> 33) as usize % 512;
            let (z, x, y) = tile_id_to_zxy(tile_id(14, 0, 0) + u64::from(i) * 7).unwrap();
            w.add_tile_precompressed(
                crate::tile::TileCoord { z, x, y },
                u64::from(i),
                &vec![(i % 251) as u8; len],
                len,
                1,
            )
            .unwrap();
        }
        w.finalize(&out).unwrap();

        let bytes = fs::read(&out).unwrap();
        let h = Header::from_bytes(&bytes).unwrap();
        assert_eq!(h.root_dir_offset, HEADER_BYTES as u64);
        assert!(
            h.leaf_dirs_length > 0,
            "this fixture must spill into leaves"
        );
        assert!(
            h.root_dir_offset + h.root_dir_length <= TAIL_LAYOUT_PREFIX_BYTES,
            "root must fit the 16 KiB prefix"
        );
        assert_eq!(h.tile_data_offset, TAIL_LAYOUT_PREFIX_BYTES);
        assert_eq!(
            h.json_metadata_offset,
            h.tile_data_offset + h.tile_data_length
        );
        assert_eq!(
            h.leaf_dirs_offset,
            h.json_metadata_offset + h.json_metadata_length
        );
        assert_eq!(
            bytes.len() as u64,
            TAIL_LAYOUT_PREFIX_BYTES
                + h.json_metadata_length
                + h.leaf_dirs_length
                + h.tile_data_length,
            "file length must match go-pmtiles' padded-length formula"
        );
        // The padding between root and tile data must be zeros, not stale bytes.
        let pad_start = (h.root_dir_offset + h.root_dir_length) as usize;
        assert!(bytes[pad_start..TAIL_LAYOUT_PREFIX_BYTES as usize]
            .iter()
            .all(|&b| b == 0));
        assert!(h.clustered);
        assert!(verify_clustered(&out).unwrap());
        assert_eq!(read_archive_tiles(&bytes).len(), 30_000);
    }

    /// The tail layout is only legal while the root directory fits the 16 KiB
    /// prefix. `make_root_leaves` guarantees that today, but the tail writer
    /// must not corrupt an archive if it ever stops doing so: it falls back to
    /// the packed full-copy layout rather than overrunning the prefix.
    #[test]
    fn tail_root_overflow_falls_back_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("overflow.pmtiles");
        let mut w = StreamingPmtilesWriter::with_tail_layout(&out, Compression::Gzip).unwrap();
        w.set_layer_name("tail");
        w.force_tail_root_overflow();
        for i in 0..20u32 {
            let (z, x, y) = tail_coord(i);
            w.add_tile(z, x, y, &tail_payload(i)).unwrap();
        }
        w.checkpoint(&out).unwrap();
        // The fallback publishes to `output_path` itself (the packed layout
        // cannot be written over the spool it reads from), and leaves a valid
        // archive there.
        let ckpt = read_archive_tiles(&fs::read(&out).unwrap());
        assert_eq!(ckpt.len(), 20);
        assert_eq!(
            w.salvage_path(),
            None,
            "a fallen-back writer publishes to the output, so there is no \
             `.partial` to point a salvage at"
        );

        w.finalize(&out).unwrap();
        let bytes = fs::read(&out).unwrap();
        let h = Header::from_bytes(&bytes).unwrap();
        assert_ne!(
            h.tile_data_offset, TAIL_LAYOUT_PREFIX_BYTES,
            "the fallback must use the packed layout, not the tail layout"
        );
        assert_eq!(
            bytes.len() as u64,
            HEADER_BYTES as u64
                + h.root_dir_length
                + h.json_metadata_length
                + h.leaf_dirs_length
                + h.tile_data_length,
            "the fallback must produce a packed, gap-free archive"
        );
        let tiles = read_archive_tiles(&bytes);
        assert_eq!(tiles.len(), 20);
        for i in 0..20u32 {
            let (z, x, y) = tail_coord(i);
            let plain = compression::decompress_capped(
                &tiles[&tile_id(z, x, y)],
                Compression::Gzip,
                compression::MAX_TILE_BYTES,
            )
            .unwrap();
            assert_eq!(plain, tail_payload(i));
        }
        assert!(!out.with_extension("pmtiles.partial").exists());
    }

    /// The point of #459, measured: a checkpoint must cost O(directory), not
    /// O(tile spool). Under the old layout each checkpoint re-copied the whole
    /// spool, so N checkpoints over a G-byte spool wrote ~N*G bytes.
    #[test]
    fn tail_checkpoint_io_is_directory_sized_not_spool_sized() {
        let dir = tempfile::tempdir().unwrap();
        let tail_out = dir.path().join("tail.pmtiles");
        let packed_out = dir.path().join("packed.pmtiles");

        // ~4 MB of incompressible-ish tile data, checkpointed 8 times.
        let add_all = |w: &mut StreamingPmtilesWriter, out: &Path| {
            let mut rng = 0x9E37_79B9_7F4A_7C15u64;
            for i in 0..800u32 {
                rng = rng
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                let len = 4096 + (rng >> 33) as usize % 2048;
                let (z, x, y) = tile_id_to_zxy(tile_id(12, 0, 0) + u64::from(i)).unwrap();
                w.add_tile_precompressed(
                    crate::tile::TileCoord { z, x, y },
                    u64::from(i),
                    &vec![(i % 251) as u8; len],
                    len,
                    1,
                )
                .unwrap();
                if i % 100 == 99 {
                    w.checkpoint(out).unwrap();
                }
            }
        };

        let mut tail =
            StreamingPmtilesWriter::with_tail_layout(&tail_out, Compression::Gzip).unwrap();
        add_all(&mut tail, &tail_out);
        let tail_ckpt_bytes = tail.stats().checkpoint_bytes_written;
        let spool_bytes = tail.stats().bytes_written;
        tail.finalize(&tail_out).unwrap();

        // The legacy spooled layout, same tiles, for the before/after number.
        let mut packed = StreamingPmtilesWriter::new(Compression::Gzip).unwrap();
        add_all(&mut packed, &packed_out);
        let packed_ckpt_bytes = packed.stats().checkpoint_bytes_written;
        packed.finalize(&packed_out).unwrap();

        // 8 checkpoints over a spool that grows to ~4 MB. The packed layout
        // re-copies the whole spool every time, so it writes the triangular
        // sum `Σ k/8 · spool = 4.5 · spool` — the quadratic growth #459 is
        // about. The tail layout writes only the 16 KiB prefix + tail sections.
        assert!(
            packed_ckpt_bytes > 4 * spool_bytes,
            "packed checkpoints should re-copy the spool each time \
             (wrote {packed_ckpt_bytes} over a {spool_bytes}-byte spool)"
        );
        assert!(
            tail_ckpt_bytes < spool_bytes / 4,
            "tail checkpoints must be directory-sized, not spool-sized \
             (wrote {tail_ckpt_bytes} over a {spool_bytes}-byte spool)"
        );
        // Measured on this fixture: a 4,083,340-byte spool costs 18,399,629
        // bytes of packed checkpoint I/O and 132,263 bytes of tail checkpoint
        // I/O — 139x less, and the gap widens with every additional gigabyte
        // of tiles, because only one of the two scales with them.
        //
        // Same archive content either way.
        assert_eq!(
            read_archive_tiles(&fs::read(&tail_out).unwrap()),
            read_archive_tiles(&fs::read(&packed_out).unwrap()),
        );
    }

    /// A torn prefix write (killed between the tail write and the prefix
    /// write) must leave the tile data intact: the prefix is the only thing
    /// rewritten in place, and it lives entirely below offset 16384.
    #[test]
    fn tail_torn_prefix_leaves_tile_data_intact() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("torn.pmtiles");
        let partial = dir.path().join("torn.pmtiles.partial");
        let mut w = StreamingPmtilesWriter::with_tail_layout(&out, Compression::Gzip).unwrap();
        w.set_layer_name("tail");
        for i in 0..16u32 {
            let (z, x, y) = tail_coord(i);
            w.add_tile(z, x, y, &tail_payload(i)).unwrap();
        }
        w.checkpoint(&out).unwrap();
        let good = fs::read(&partial).unwrap();

        // Simulate the tear: scribble over the prefix, then re-checkpoint.
        {
            let mut f = fs::OpenOptions::new().write(true).open(&partial).unwrap();
            f.write_all(&[0xABu8; 4096]).unwrap();
        }
        w.checkpoint(&out).unwrap();
        assert_eq!(
            fs::read(&partial).unwrap(),
            good,
            "the next checkpoint must rebuild prefix and tail from intact tile data"
        );
    }

    // -------------------------------------------------------------------------
    // Task 7: Header and Structures Tests
    // -------------------------------------------------------------------------

    #[test]
    fn test_header_size_is_127_bytes() {
        let header = Header::default();
        let bytes = header.to_bytes();
        assert_eq!(
            bytes.len(),
            127,
            "PMTiles v3 header must be exactly 127 bytes"
        );
    }

    #[test]
    fn test_header_magic_and_version() {
        let header = Header::default();
        let bytes = header.to_bytes();
        assert_eq!(&bytes[0..7], b"PMTiles", "Magic number must be 'PMTiles'");
        assert_eq!(bytes[7], 3, "Version must be 3");
    }

    #[test]
    fn test_header_default_offsets() {
        let header = Header::default();
        let bytes = header.to_bytes();

        // Root directory offset should be 127 (immediately after header)
        let root_offset = u64::from_le_bytes(bytes[8..16].try_into().unwrap());
        assert_eq!(root_offset, 127);
    }

    #[test]
    fn test_header_bounds_encoding() {
        let header = Header {
            min_lon: -122.4194, // San Francisco
            min_lat: 37.7749,
            max_lon: -122.3894,
            max_lat: 37.8049,
            ..Default::default()
        };

        let bytes = header.to_bytes();

        // Decode min_lon (bytes 102-105)
        let min_lon_encoded = i32::from_le_bytes(bytes[102..106].try_into().unwrap());
        let min_lon_decoded = min_lon_encoded as f64 / 10_000_000.0;
        assert!(
            (min_lon_decoded - header.min_lon).abs() < 0.0001,
            "Lon encoding should preserve precision to ~0.0001 degrees"
        );
    }

    #[test]
    fn test_tile_id_zoom_0() {
        // At zoom 0, there's only one tile (0,0,0) with ID 0
        assert_eq!(tile_id(0, 0, 0), 0);
    }

    #[test]
    fn test_tile_id_zoom_1_matches_spec() {
        // From PMTiles spec examples:
        // Z=1, X=0, Y=0 → TileID=1
        // Z=1, X=0, Y=1 → TileID=2
        // Z=1, X=1, Y=1 → TileID=3
        // Z=1, X=1, Y=0 → TileID=4
        assert_eq!(tile_id(1, 0, 0), 1);
        assert_eq!(tile_id(1, 0, 1), 2);
        assert_eq!(tile_id(1, 1, 1), 3);
        assert_eq!(tile_id(1, 1, 0), 4);
    }

    #[test]
    fn test_tile_id_zoom_2_base() {
        // Z=2, X=0, Y=0 → TileID=5 (base for zoom 2)
        assert_eq!(tile_id(2, 0, 0), 5);
    }

    /// #371: the cumulative base is the closed form `(4^z - 1) / 3`
    /// ([`crate::tile::hilbert_zoom_base`]) instead of `sum(4^i for i in 0..z)`
    /// with `4u64.pow`, which overflowed u64 at z32. The two must agree
    /// everywhere the old one was defined.
    #[test]
    fn tile_id_base_closed_form_matches_the_summation() {
        for z in 0..=MAX_TILE_ID_ZOOM {
            let summed: u64 = (0..u32::from(z)).map(|i| 4u64.pow(i)).sum();
            assert_eq!(
                crate::tile::hilbert_zoom_base(z),
                summed,
                "base id mismatch at z{z}"
            );
        }
    }

    /// #371 boundary: exact tile ids at the write ceiling. Before the fix
    /// `xy_to_hilbert`'s `1u32 << z` was fine at z30 but the whole family of
    /// shifts was one zoom from masking; these values pin the arithmetic.
    #[test]
    fn tile_id_exact_values_at_max_zoom() {
        // base(30) = (4^30 - 4) / 3 = (2^60 - 4) / 3
        let base = ((1u64 << 60) - 4) / 3;
        assert_eq!(base, 384_307_168_202_282_324);
        assert_eq!(tile_id(30, 0, 0), base + 1);
        // The Hilbert curve at any zoom starts (0,0) and ends (n-1, 0).
        let n = crate::tile::max_tile_index(30);
        assert_eq!(n, (1u32 << 30) - 1);
        assert_eq!(tile_id(30, n, 0), base + 4u64.pow(30));
        // Every id at z30 lands inside z30's own block.
        for (x, y) in [(0u32, 0u32), (n, 0), (0, n), (n, n), (12_345, 678_910)] {
            let id = tile_id(30, x, y);
            assert!(
                id > base && id <= base + 4u64.pow(30),
                "z30 id {id} outside its block for ({x}, {y})"
            );
            assert_eq!(tile_id_to_zxy(id).unwrap(), (30, x, y));
        }
    }

    /// #371: past the u64 address space `tile_id` must not hand back a
    /// plausible-but-wrong id. In release `1u32 << 32` masked to `n = 1`,
    /// which silently collapsed every tile in the archive onto a few ids.
    #[test]
    fn tile_id_above_the_address_space_is_rejected_not_wrapped() {
        for z in [32u8, 33, 64, 255] {
            let id = tile_id(z, 0, 0);
            assert_eq!(id, u64::MAX, "z{z} must return the out-of-range sentinel");
            assert!(
                tile_id_to_zxy(id).is_err(),
                "the sentinel must not decode as a real tile"
            );
        }
    }

    /// #371: the sentinel is only useful if the writers refuse it. Before this
    /// check, `add_tile(32, ..)` stored a directory entry keyed `u64::MAX` —
    /// every tile past the ceiling collapsing onto one impossible id — and
    /// `finalize` succeeded, producing an archive no reader can address.
    #[test]
    fn writers_reject_a_zoom_with_no_tile_id() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rejected.pmtiles");
        let tile = [0x1a, 0x00];

        for z in [32u8, 33, 255] {
            let mut streaming = StreamingPmtilesWriter::new(Compression::Gzip).unwrap();
            streaming.set_layer_name("t");
            let err = streaming
                .add_tile(z, 0, 0, &tile)
                .expect_err("a zoom past the address space must be refused");
            assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
            assert!(
                err.to_string().contains(&format!("zoom {z}")),
                "error names the zoom: {err}"
            );
            assert!(streaming
                .add_tile_precompressed(
                    crate::tile::TileCoord { z, x: 0, y: 0 },
                    0,
                    &tile,
                    tile.len(),
                    0
                )
                .is_err());
        }

        // The ceiling itself is still writable, and the archive finalizes.
        let mut streaming = StreamingPmtilesWriter::new(Compression::Gzip).unwrap();
        streaming.set_layer_name("t");
        streaming.add_tile(MAX_TILE_ID_ZOOM, 0, 0, &tile).unwrap();
        streaming.finalize(&path).unwrap();
        let data = fs::read(&path).unwrap();
        assert_eq!(
            Header::from_bytes(&data[..127]).unwrap().max_zoom,
            MAX_TILE_ID_ZOOM
        );
    }

    /// A tile outside its zoom's `2^z x 2^z` grid has no tile id at that zoom.
    /// `fast_hilbert` sizes the curve from `x | y`, so `tile_id(0, 1, 2)` is 5,
    /// the id of (2, 0, 0): the writer would store the tile under another
    /// tile's entry. Refuse it like a zoom past the address space.
    #[test]
    fn writers_reject_coordinates_outside_the_zoom() {
        let tile = [0x1a, 0x00];
        for (z, x, y) in [
            (0u8, 1u32, 0u32),
            (0, 0, 1),
            (1, 2, 2),
            (3, 5, 40),
            (MAX_TILE_ID_ZOOM, 1 << 31, 0),
            (MAX_TILE_ID_ZOOM, 0, u32::MAX),
        ] {
            let mut streaming = StreamingPmtilesWriter::new(Compression::Gzip).unwrap();
            streaming.set_layer_name("t");
            let err = streaming
                .add_tile(z, x, y, &tile)
                .expect_err("a tile outside its zoom must be refused");
            assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
            assert!(
                err.to_string().contains(&format!("{z}/{x}/{y}")),
                "error names the tile: {err}"
            );
            assert!(streaming
                .add_tile_precompressed(crate::tile::TileCoord { z, x, y }, 0, &tile, tile.len(), 0)
                .is_err());
        }

        // The grid's far corner is still writable.
        let mut streaming = StreamingPmtilesWriter::new(Compression::Gzip).unwrap();
        streaming.set_layer_name("t");
        streaming.add_tile(3, 7, 7, &tile).unwrap();
        let max = u32::MAX >> (32 - u32::from(MAX_TILE_ID_ZOOM));
        streaming
            .add_tile(MAX_TILE_ID_ZOOM, max, max, &tile)
            .unwrap();
    }

    #[test]
    fn test_tile_id_unique_at_each_zoom() {
        // All tiles at a given zoom should have unique IDs
        for z in 0..=4u8 {
            let mut ids = Vec::new();
            let n = 1u32 << z;
            for y in 0..n {
                for x in 0..n {
                    ids.push(tile_id(z, x, y));
                }
            }
            let original_len = ids.len();
            ids.sort();
            ids.dedup();
            assert_eq!(
                ids.len(),
                original_len,
                "All tile IDs at zoom {} should be unique",
                z
            );
        }
    }

    #[test]
    fn test_tile_id_to_zxy_matches_spec_examples() {
        assert_eq!(tile_id_to_zxy(0).unwrap(), (0, 0, 0));
        assert_eq!(tile_id_to_zxy(1).unwrap(), (1, 0, 0));
        assert_eq!(tile_id_to_zxy(2).unwrap(), (1, 0, 1));
        assert_eq!(tile_id_to_zxy(3).unwrap(), (1, 1, 1));
        assert_eq!(tile_id_to_zxy(4).unwrap(), (1, 1, 0));
        assert_eq!(tile_id_to_zxy(5).unwrap(), (2, 0, 0));
    }

    #[test]
    fn test_tile_id_to_zxy_inverts_tile_id_exhaustively() {
        // Exhaustive round-trip at low zooms...
        for z in 0..=5u8 {
            let n = 1u32 << z;
            for y in 0..n {
                for x in 0..n {
                    assert_eq!(
                        tile_id_to_zxy(tile_id(z, x, y)).unwrap(),
                        (z, x, y),
                        "round-trip z={z} x={x} y={y}"
                    );
                }
            }
        }
        // ...and spot checks at high zooms, including corners.
        for (z, x, y) in [
            (14u8, 4823u32, 6160u32),
            (14, 0, 0),
            (14, (1 << 14) - 1, (1 << 14) - 1),
            (20, 123_456, 654_321),
            (31, (1u32 << 31) - 1, 0),
        ] {
            assert_eq!(tile_id_to_zxy(tile_id(z, x, y)).unwrap(), (z, x, y));
        }
    }

    // ---- Hostile archives (#417) -------------------------------------------

    /// Hand-assemble a directory body: count, then the four varint columns.
    fn hostile_directory(
        count: u64,
        deltas: &[u64],
        run_lengths: &[u64],
        lengths: &[u64],
        offsets: &[u64],
    ) -> Vec<u8> {
        let mut buf = Vec::new();
        encode_varint(count, &mut buf);
        for column in [deltas, run_lengths, lengths, offsets] {
            for &v in column {
                encode_varint(v, &mut buf);
            }
        }
        buf
    }

    #[test]
    fn decode_directory_rejects_run_length_past_u32() {
        // 2^32 truncates to 0 — a tile entry silently becomes a *leaf
        // pointer*, and the reader then slices tile bytes as a directory.
        let data = hostile_directory(1, &[1], &[1u64 << 32], &[10], &[1]);
        assert!(
            decode_directory(&data).is_none(),
            "a run length past u32 must be rejected, not truncated"
        );
    }

    #[test]
    fn decode_directory_rejects_length_past_u32() {
        // 2^32 + 10 truncates to 10: a 4 GiB claim becomes a 10-byte read.
        let data = hostile_directory(1, &[1], &[1], &[(1u64 << 32) + 10], &[1]);
        assert!(
            decode_directory(&data).is_none(),
            "a length past u32 must be rejected, not truncated"
        );
    }

    #[test]
    fn decode_directory_rejects_tile_id_delta_overflow() {
        // Two deltas that wrap u64 when summed: the second entry's id would
        // land back near zero and address an unrelated tile.
        let data = hostile_directory(2, &[u64::MAX, u64::MAX], &[1, 1], &[10, 10], &[1, 0]);
        assert!(
            decode_directory(&data).is_none(),
            "a tile-id delta sum that wraps u64 must be rejected"
        );
    }

    #[test]
    fn decode_directory_rejects_entry_count_the_body_cannot_hold() {
        // The count is an archive-controlled varint that is trusted straight
        // into `Vec::with_capacity`: u64::MAX aborts the process on capacity
        // overflow before a single entry is read.
        let mut data = Vec::new();
        encode_varint(u64::MAX, &mut data);
        assert!(
            decode_directory(&data).is_none(),
            "an entry count the body cannot possibly hold must be rejected"
        );
    }

    #[test]
    fn header_rejects_zoom_past_the_tile_id_space() {
        let mut bytes = Header::default().to_bytes();
        bytes[101] = 32; // max_zoom
        assert!(
            Header::from_bytes(&bytes).is_err(),
            "z32 has no PMTiles tile-id space"
        );
    }

    /// `min_zoom` and `center_zoom` are display metadata — no reader path
    /// touches either — so a sloppy-but-otherwise-valid archive is repaired
    /// rather than refused. Rejecting them protected nothing and locked out
    /// real files.
    #[test]
    fn header_clamps_inverted_zoom_range_instead_of_rejecting_it() {
        let mut bytes = Header::default().to_bytes();
        bytes[100] = 10; // min_zoom
        bytes[101] = 5; // max_zoom
        let header = Header::from_bytes(&bytes).expect("a sloppy min zoom must not be fatal");
        assert_eq!(header.max_zoom, 5);
        assert_eq!(header.min_zoom, 5, "min zoom is clamped to max zoom");
    }

    #[test]
    fn header_clamps_center_zoom_past_max_zoom() {
        let mut bytes = Header::default().to_bytes();
        bytes[101] = 6; // max_zoom
        bytes[118] = 7; // center_zoom
        let header = Header::from_bytes(&bytes).expect("a sloppy center zoom must not be fatal");
        assert_eq!(header.center_zoom, 6, "center zoom is clamped to max zoom");
    }

    #[test]
    fn header_rejects_unknown_compression_codes() {
        // Byte 0 parses as `Compression::Unknown`, which every codec call
        // then fails on. Reject it here, where the message can say which
        // field was nonsense, rather than at the first directory read.
        let mut bytes = Header::default().to_bytes();
        bytes[97] = 0; // internal_compression
        let err = Header::from_bytes(&bytes).expect_err("unknown internal compression");
        assert!(
            err.to_string().contains("internal compression"),
            "message must name the field, got: {err}"
        );
        // The spec reads 0 as "reader must sniff" (#396). Say that we don't,
        // so the reader of the message knows the archive is not corrupt.
        assert!(
            err.to_string().contains("sniff"),
            "message must say why 0 is refused, got: {err}"
        );

        let mut bytes = Header::default().to_bytes();
        bytes[98] = 0; // tile_compression
        let err = Header::from_bytes(&bytes).expect_err("unknown tile compression");
        assert!(
            err.to_string().contains("tile compression") && err.to_string().contains("sniff"),
            "message must name the field and the reason, got: {err}"
        );

        // A code past the spec's range is plain nonsense, not "unknown".
        let mut bytes = Header::default().to_bytes();
        bytes[98] = 9;
        let err = Header::from_bytes(&bytes).expect_err("out-of-range tile compression");
        assert!(
            err.to_string().contains("invalid tile compression code 9"),
            "got: {err}"
        );
    }

    #[test]
    fn decode_varint_rejects_a_non_canonical_tenth_byte() {
        // The tenth byte of a u64 varint carries exactly one payload bit.
        // Anything above 1 there used to be shifted out of the register,
        // handing the caller a small, plausible value of the attacker's
        // choosing instead of the bytes that were actually written.
        let mut data = vec![0xFFu8; 9];
        data.push(0x02);
        assert!(
            decode_varint(&data).is_none(),
            "the tenth byte's high bits must be rejected, not wrapped"
        );

        // The two canonical tenth bytes still decode.
        let mut ok = vec![0xFFu8; 9];
        ok.push(0x01);
        assert_eq!(decode_varint(&ok), Some((u64::MAX, 10)));
        let mut round = Vec::new();
        encode_varint(u64::MAX, &mut round);
        assert_eq!(decode_varint(&round), Some((u64::MAX, round.len())));
    }

    #[test]
    fn header_rejects_section_bounds_that_overflow_u64() {
        for header in [
            Header {
                root_dir_offset: u64::MAX,
                root_dir_length: 2,
                ..Default::default()
            },
            Header {
                json_metadata_offset: u64::MAX - 1,
                json_metadata_length: 8,
                ..Default::default()
            },
            Header {
                leaf_dirs_offset: u64::MAX,
                leaf_dirs_length: 1,
                ..Default::default()
            },
            Header {
                tile_data_offset: u64::MAX,
                tile_data_length: u64::MAX,
                ..Default::default()
            },
        ] {
            assert!(
                Header::from_bytes(&header.to_bytes()).is_err(),
                "section offset + length must not wrap u64: {header:?}"
            );
        }
    }

    #[test]
    fn test_tile_id_to_zxy_rejects_out_of_range() {
        // One past the last z31 ID must error rather than wrap.
        let past_z31 = (0..=31u8).map(|z| 1u64 << (2 * u64::from(z))).sum::<u64>();
        assert!(tile_id_to_zxy(past_z31).is_err());
        assert!(tile_id_to_zxy(u64::MAX).is_err());
    }

    #[test]
    fn test_header_from_bytes_roundtrips_to_bytes() {
        let header = Header {
            root_dir_offset: 127,
            root_dir_length: 421,
            json_metadata_offset: 548,
            json_metadata_length: 33,
            leaf_dirs_offset: 581,
            leaf_dirs_length: 1290,
            tile_data_offset: 1871,
            tile_data_length: 999_999,
            addressed_tiles_count: 42,
            tile_entries_count: 40,
            tile_contents_count: 39,
            clustered: true,
            internal_compression: Compression::Gzip,
            tile_compression: Compression::Zstd,
            tile_type: TileType::Mvt,
            min_zoom: 3,
            max_zoom: 14,
            min_lon: -75.1652,
            min_lat: -33.8688,
            max_lon: 151.2093,
            max_lat: 48.8566,
            center_zoom: 8,
            center_lon: 2.3522,
            center_lat: 39.9526,
        };
        let parsed = Header::from_bytes(&header.to_bytes()).unwrap();

        assert_eq!(parsed.root_dir_offset, header.root_dir_offset);
        assert_eq!(parsed.root_dir_length, header.root_dir_length);
        assert_eq!(parsed.json_metadata_offset, header.json_metadata_offset);
        assert_eq!(parsed.json_metadata_length, header.json_metadata_length);
        assert_eq!(parsed.leaf_dirs_offset, header.leaf_dirs_offset);
        assert_eq!(parsed.leaf_dirs_length, header.leaf_dirs_length);
        assert_eq!(parsed.tile_data_offset, header.tile_data_offset);
        assert_eq!(parsed.tile_data_length, header.tile_data_length);
        assert_eq!(parsed.addressed_tiles_count, header.addressed_tiles_count);
        assert_eq!(parsed.tile_entries_count, header.tile_entries_count);
        assert_eq!(parsed.tile_contents_count, header.tile_contents_count);
        assert_eq!(parsed.clustered, header.clustered);
        assert_eq!(parsed.internal_compression, header.internal_compression);
        assert_eq!(parsed.tile_compression, header.tile_compression);
        assert_eq!(parsed.tile_type, header.tile_type);
        assert_eq!(parsed.min_zoom, header.min_zoom);
        assert_eq!(parsed.max_zoom, header.max_zoom);
        // Coordinates go through the i32 * 1e7 spec encoding: 1e-7 precision.
        for (got, want) in [
            (parsed.min_lon, header.min_lon),
            (parsed.min_lat, header.min_lat),
            (parsed.max_lon, header.max_lon),
            (parsed.max_lat, header.max_lat),
            (parsed.center_lon, header.center_lon),
            (parsed.center_lat, header.center_lat),
        ] {
            assert!((got - want).abs() < 1e-6, "{got} vs {want}");
        }
        assert_eq!(parsed.center_zoom, header.center_zoom);
    }

    #[test]
    fn test_header_from_bytes_rejects_garbage() {
        // Too short.
        assert!(Header::from_bytes(&[0u8; 50]).is_err());
        // Bad magic.
        let mut bytes = Header::default().to_bytes();
        bytes[0] = b'X';
        assert!(Header::from_bytes(&bytes).is_err());
        // Bad version.
        let mut bytes = Header::default().to_bytes();
        bytes[7] = 2;
        assert!(Header::from_bytes(&bytes).is_err());
        // Out-of-spec compression code.
        let mut bytes = Header::default().to_bytes();
        bytes[97] = 9;
        assert!(Header::from_bytes(&bytes).is_err());
        // Out-of-spec tile type code.
        let mut bytes = Header::default().to_bytes();
        bytes[99] = 9;
        assert!(Header::from_bytes(&bytes).is_err());
    }

    #[test]
    fn test_tile_id_increasing_with_zoom() {
        // Max ID at zoom z should be less than min ID at zoom z+1
        for z in 0..4u8 {
            let n = 1u32 << z;
            let max_id_at_z = (0..n)
                .flat_map(|y| (0..n).map(move |x| tile_id(z, x, y)))
                .max()
                .unwrap();

            let min_id_at_z_plus_1 = tile_id(z + 1, 0, 0);

            assert!(
                max_id_at_z < min_id_at_z_plus_1,
                "Max ID at zoom {} ({}) should be < min ID at zoom {} ({})",
                z,
                max_id_at_z,
                z + 1,
                min_id_at_z_plus_1
            );
        }
    }

    // -------------------------------------------------------------------------
    // Task 8: Directory Encoding Tests
    // -------------------------------------------------------------------------

    #[test]
    fn test_encode_varint_small_values() {
        // Values < 128 encode to single byte
        let mut buf = Vec::new();
        encode_varint(0, &mut buf);
        assert_eq!(buf, vec![0]);

        buf.clear();
        encode_varint(1, &mut buf);
        assert_eq!(buf, vec![1]);

        buf.clear();
        encode_varint(127, &mut buf);
        assert_eq!(buf, vec![127]);
    }

    #[test]
    fn test_encode_varint_128() {
        // 128 = 0x80 needs 2 bytes: [0x80, 0x01]
        let mut buf = Vec::new();
        encode_varint(128, &mut buf);
        assert_eq!(buf, vec![0x80, 0x01]);
    }

    #[test]
    fn test_encode_varint_300() {
        // 300 = 0x12C = 0b1_0010_1100
        // Low 7 bits: 0010_1100 = 0x2C, with continuation: 0xAC
        // High bits: 0000_0010 = 0x02
        let mut buf = Vec::new();
        encode_varint(300, &mut buf);
        assert_eq!(buf, vec![0xAC, 0x02]);
    }

    #[test]
    fn test_varint_roundtrip() {
        let test_values = [0u64, 1, 127, 128, 255, 256, 300, 16383, 16384, u64::MAX];

        for &value in &test_values {
            let mut buf = Vec::new();
            encode_varint(value, &mut buf);
            let (decoded, bytes_consumed) = decode_varint(&buf).expect("Should decode");
            assert_eq!(decoded, value, "Roundtrip failed for {}", value);
            assert_eq!(bytes_consumed, buf.len());
        }
    }

    #[test]
    fn test_encode_directory_empty() {
        let entries: Vec<DirEntry> = vec![];
        let encoded = encode_directory(&entries);
        // Should just be count = 0
        assert_eq!(encoded, vec![0]);
    }

    #[test]
    fn test_encode_directory_single_entry() {
        let entries = vec![DirEntry {
            tile_id: 1,
            offset: 0,
            length: 100,
            run_length: 1,
        }];
        let encoded = encode_directory(&entries);

        // Should start with count = 1
        assert!(!encoded.is_empty());
        assert_eq!(encoded[0], 1);
    }

    #[test]
    fn test_encode_directory_multiple_entries() {
        let entries = vec![
            DirEntry {
                tile_id: 5,
                offset: 0,
                length: 100,
                run_length: 1,
            },
            DirEntry {
                tile_id: 42,
                offset: 100,
                length: 200,
                run_length: 1,
            },
            DirEntry {
                tile_id: 69,
                offset: 300,
                length: 50,
                run_length: 1,
            },
        ];
        let encoded = encode_directory(&entries);

        // Should start with count = 3
        assert_eq!(encoded[0], 3);

        // The encoding should be smaller than naive (due to delta encoding)
        // Each entry would be ~24 bytes naive, but delta should compress
        assert!(encoded.len() < entries.len() * 24);
    }

    /// Three leaf pointers laid out the way tippecanoe / go-pmtiles write a
    /// root directory: every entry has `run_length` = 0 and every offset after
    /// the first is encoded as 0 ("contiguous with the previous entry").
    fn tippecanoe_style_leaf_root() -> Vec<u8> {
        let mut buf = Vec::new();
        encode_varint(3, &mut buf);
        // tile ids: 0, 1000, 2000 (delta-encoded)
        for delta in [0, 1000, 1000] {
            encode_varint(delta, &mut buf);
        }
        // run lengths: all 0 (leaf pointers)
        for _ in 0..3 {
            encode_varint(0, &mut buf);
        }
        // compressed leaf lengths
        for len in [100, 200, 50] {
            encode_varint(len, &mut buf);
        }
        // offsets: explicit 0 (stored as 0 + 1), then contiguous, contiguous
        for encoded_offset in [1, 0, 0] {
            encode_varint(encoded_offset, &mut buf);
        }
        buf
    }

    fn dir_tuples(entries: &[DirEntry]) -> Vec<(u64, u64, u32, u32)> {
        entries
            .iter()
            .map(|e| (e.tile_id, e.offset, e.length, e.run_length))
            .collect()
    }

    #[test]
    fn test_decode_directory_resolves_contiguous_leaf_offsets() {
        // Issue #377: the contiguous-offset rule applies to leaf pointers too.
        // Before the fix every leaf after the first decoded to offset 0, so
        // `decode` sliced the wrong bytes and gzip failed with
        // "incomplete deflate stream" on any tippecanoe archive with leaves.
        let entries = decode_directory(&tippecanoe_style_leaf_root()).unwrap();
        assert_eq!(
            dir_tuples(&entries),
            vec![(0, 0, 100, 0), (1000, 100, 200, 0), (2000, 300, 50, 0)]
        );
    }

    #[test]
    fn test_encode_directory_contiguous_leaf_entries_encode_as_zero() {
        // The encoder must apply the same rule, so our root directories are
        // as compact as the spec allows and round-trip through any reader.
        let entries = vec![
            DirEntry {
                tile_id: 0,
                offset: 0,
                length: 100,
                run_length: 0,
            },
            DirEntry {
                tile_id: 1000,
                offset: 100,
                length: 200,
                run_length: 0,
            },
            DirEntry {
                tile_id: 2000,
                offset: 300,
                length: 50,
                run_length: 0,
            },
        ];
        let encoded = encode_directory(&entries);
        assert_eq!(encoded, tippecanoe_style_leaf_root());
        assert_eq!(
            dir_tuples(&decode_directory(&encoded).unwrap()),
            dir_tuples(&entries)
        );
    }

    #[test]
    fn test_decode_directory_rejects_offset_that_overflows_the_accumulator() {
        // An explicit offset varint of u64::MAX decodes to u64::MAX - 1; the
        // contiguous accumulator (offset + length) must fail as a decode
        // error rather than overflow. Hand-encoded: two tile entries.
        let mut buf = Vec::new();
        encode_varint(2, &mut buf); // count
        encode_varint(0, &mut buf); // tile id 0
        encode_varint(1, &mut buf); // tile id 1 (delta)
        encode_varint(1, &mut buf); // run lengths
        encode_varint(1, &mut buf);
        encode_varint(5, &mut buf); // lengths
        encode_varint(5, &mut buf);
        encode_varint(u64::MAX, &mut buf); // offsets: hostile, then contiguous
        encode_varint(0, &mut buf);
        assert!(decode_directory(&buf).is_none());
    }

    #[test]
    fn test_gzip_compress_roundtrip() {
        use flate2::read::GzDecoder;
        use std::io::Read;

        let original = b"Hello, PMTiles! This is test data.";
        let compressed = gzip_compress(original).expect("Should compress");

        // Should be shorter than original (for non-trivial data)
        // Note: very small inputs might expand

        // Decompress and verify
        let mut decoder = GzDecoder::new(&compressed[..]);
        let mut decompressed = Vec::new();
        decoder
            .read_to_end(&mut decompressed)
            .expect("Should decompress");

        assert_eq!(decompressed, original);
    }

    // -------------------------------------------------------------------------
    // Task 9: Full Writer Tests
    // -------------------------------------------------------------------------

    #[test]
    fn test_writer_add_single_tile() {
        let mut writer = StreamingPmtilesWriter::new(Compression::Gzip).unwrap();
        let mvt_data = vec![0x1a, 0x00]; // Minimal MVT-like data

        writer.add_tile(0, 0, 0, &mvt_data).unwrap();
        assert_eq!(writer.stats().total_tiles, 1);
    }

    #[test]
    fn test_writer_creates_valid_pmtiles_file() {
        let mut writer = StreamingPmtilesWriter::new(Compression::Gzip).unwrap();

        // Add a minimal tile
        let mvt_data = vec![0x1a, 0x00];
        writer.add_tile(0, 0, 0, &mvt_data).unwrap();
        writer.set_bounds(&TileBounds::new(-180.0, -85.0, 180.0, 85.0));

        let path = Path::new("/tmp/test-pmtiles-writer.pmtiles");
        let _ = fs::remove_file(path);

        writer.finalize(path).expect("Should write file");

        // Verify file exists and has correct structure
        assert!(path.exists(), "File should exist");

        let data = fs::read(path).unwrap();

        // Check magic number and version
        assert_eq!(&data[0..7], b"PMTiles");
        assert_eq!(data[7], 3);

        // Check file is at least header size + some data
        assert!(data.len() > 127);

        // Check root directory offset points to position 127
        let root_offset = u64::from_le_bytes(data[8..16].try_into().unwrap());
        assert_eq!(root_offset, 127);

        // Clean up
        let _ = fs::remove_file(path);
    }

    #[test]
    fn test_writer_multiple_tiles_multiple_zooms() {
        let mut writer = StreamingPmtilesWriter::new(Compression::Gzip).unwrap();

        // Add tiles at zooms 0, 1, 2
        for z in 0..3u8 {
            let n = 1u32 << z;
            for x in 0..n {
                for y in 0..n {
                    let mvt_data = vec![0x1a, z, x as u8, y as u8];
                    writer.add_tile(z, x, y, &mvt_data).unwrap();
                }
            }
        }

        // Should have 1 + 4 + 16 = 21 tiles
        assert_eq!(writer.stats().total_tiles, 21);

        writer.set_bounds(&TileBounds::new(-180.0, -85.0, 180.0, 85.0));

        let path = Path::new("/tmp/test-pmtiles-multi.pmtiles");
        let _ = fs::remove_file(path);

        writer.finalize(path).expect("Should write file");

        // Verify basic structure
        let data = fs::read(path).unwrap();
        assert_eq!(&data[0..7], b"PMTiles");
        assert_eq!(data[7], 3);

        // Check tile counts in header
        let addressed_count = u64::from_le_bytes(data[72..80].try_into().unwrap());
        assert_eq!(addressed_count, 21);

        // Check zoom range
        assert_eq!(data[100], 0); // min_zoom
        assert_eq!(data[101], 2); // max_zoom

        // Clean up
        let _ = fs::remove_file(path);
    }

    #[test]
    fn test_writer_empty_tileset() {
        let writer = StreamingPmtilesWriter::new(Compression::Gzip).unwrap();

        let path = Path::new("/tmp/test-pmtiles-empty.pmtiles");
        let _ = fs::remove_file(path);

        writer.finalize(path).expect("Should write empty file");

        let data = fs::read(path).unwrap();
        assert_eq!(&data[0..7], b"PMTiles");

        // Clean up
        let _ = fs::remove_file(path);
    }

    #[test]
    fn test_writer_tile_ordering() {
        let mut writer = StreamingPmtilesWriter::new(Compression::Gzip).unwrap();

        // Add tiles in random order
        writer.add_tile(2, 3, 3, &[1, 2, 3]).unwrap();
        writer.add_tile(0, 0, 0, &[4, 5, 6]).unwrap();
        writer.add_tile(1, 1, 0, &[7, 8, 9]).unwrap();

        assert_eq!(writer.stats().total_tiles, 3);

        let path = Path::new("/tmp/test-pmtiles-ordering.pmtiles");
        let _ = fs::remove_file(path);

        writer.finalize(path).expect("Should write file");

        // Should succeed (clustered mode requires sorted tiles)
        assert!(path.exists());

        let _ = fs::remove_file(path);
    }

    #[test]
    fn test_writer_bounds_preserved() {
        let mut writer = StreamingPmtilesWriter::new(Compression::Gzip).unwrap();
        writer.add_tile(0, 0, 0, &[1, 2, 3]).unwrap();

        let bounds = TileBounds::new(-122.5, 37.7, -122.3, 37.9);
        writer.set_bounds(&bounds);

        let path = Path::new("/tmp/test-pmtiles-bounds.pmtiles");
        let _ = fs::remove_file(path);

        writer.finalize(path).expect("Should write file");

        let data = fs::read(path).unwrap();

        // Decode bounds from header
        let decode_coord = |offset: usize| -> f64 {
            let val = i32::from_le_bytes(data[offset..offset + 4].try_into().unwrap());
            val as f64 / 10_000_000.0
        };

        let min_lon = decode_coord(102);
        let min_lat = decode_coord(106);
        let max_lon = decode_coord(110);
        let max_lat = decode_coord(114);

        assert!((min_lon - bounds.lng_min).abs() < 0.0001);
        assert!((min_lat - bounds.lat_min).abs() < 0.0001);
        assert!((max_lon - bounds.lng_max).abs() < 0.0001);
        assert!((max_lat - bounds.lat_max).abs() < 0.0001);

        let _ = fs::remove_file(path);
    }

    /// A full-world extent must survive `set_bounds` at the exact Web Mercator
    /// latitude bound. The header stores latitude as `i32 = degrees * 1e7`, so
    /// the clamp is directly observable there: the old `±85.05` clamp wrote
    /// ±`850_500_000` and shaved ~0.0011° (~125 m) off the top and bottom of
    /// every world-spanning archive (#416).
    #[test]
    fn test_writer_bounds_keep_exact_mercator_latitude() {
        let mut writer = StreamingPmtilesWriter::new(Compression::Gzip).unwrap();
        writer.add_tile(0, 0, 0, &[1, 2, 3]).unwrap();
        writer.set_bounds(&TileBounds::new(
            -180.0,
            -85.051_128_779_806_59,
            180.0,
            85.051_128_779_806_59,
        ));

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bounds-mercator-clamp.pmtiles");
        writer.finalize(&path).expect("Should write file");

        let data = fs::read(&path).unwrap();
        let min_lat = i32::from_le_bytes(data[106..110].try_into().unwrap());
        let max_lat = i32::from_le_bytes(data[114..118].try_into().unwrap());

        assert_eq!(max_lat, 850_511_287, "max_lat must keep the exact bound");
        assert_eq!(min_lat, -850_511_287, "min_lat must keep the exact bound");
    }

    // -------------------------------------------------------------------------
    // Field Metadata Tests
    // -------------------------------------------------------------------------

    #[test]
    fn test_build_fields_json_empty() {
        assert_eq!(fields_json(&HashMap::new()), "{}");
    }

    #[test]
    fn test_build_fields_json_with_fields() {
        let mut fields = HashMap::new();
        fields.insert("name".to_string(), "String".to_string());
        fields.insert("area".to_string(), "Number".to_string());
        let json = fields_json(&fields);
        // Fields are sorted alphabetically
        assert_eq!(json, r#"{"area":"Number","name":"String"}"#);
    }

    #[test]
    fn test_writer_field_metadata_in_output() {
        use flate2::read::GzDecoder;
        use std::io::Read;

        let mut writer = StreamingPmtilesWriter::new(Compression::Gzip).unwrap();
        writer.add_tile(0, 0, 0, &[1, 2, 3]).unwrap();
        writer.set_layer_name("buildings");

        let mut fields = HashMap::new();
        fields.insert("name".to_string(), "String".to_string());
        fields.insert("height".to_string(), "Number".to_string());
        writer.set_fields(fields);

        let path = Path::new("/tmp/test-pmtiles-fields.pmtiles");
        let _ = fs::remove_file(path);

        writer.finalize(path).expect("Should write file");

        let data = fs::read(path).unwrap();

        // Extract metadata offset and length from header
        let metadata_offset = u64::from_le_bytes(data[24..32].try_into().unwrap()) as usize;
        let metadata_length = u64::from_le_bytes(data[32..40].try_into().unwrap()) as usize;

        // Decompress the metadata
        let compressed_metadata = &data[metadata_offset..metadata_offset + metadata_length];
        let mut decoder = GzDecoder::new(compressed_metadata);
        let mut metadata_json = String::new();
        decoder
            .read_to_string(&mut metadata_json)
            .expect("Should decompress metadata");

        // Verify fields are present
        assert!(metadata_json.contains(r#""height":"Number""#));
        assert!(metadata_json.contains(r#""name":"String""#));
        assert!(metadata_json.contains(r#""id":"buildings""#));

        let _ = fs::remove_file(path);
    }

    /// #529, #522: `go-pmtiles verify` rejects a header whose `min_zoom` is
    /// declared below the shallowest tile the archive actually holds
    /// ("header `MinZoom` does not match min tile z"). #380's declared-minimum
    /// widening must not reach the header — it still reaches
    /// `vector_layers[].minzoom`, as informational metadata (renderers such
    /// as the pmtiles JS library build TileJSON from the header, so they see
    /// the narrower range; the empty zooms would render nothing anyway),
    /// while the PMTiles v3 header stays an honest description of what the
    /// directory addresses.
    #[test]
    fn streaming_writer_declared_min_zoom_widens_metadata_but_not_header() {
        use flate2::read::GzDecoder;
        use std::io::Read;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("declared.pmtiles");
        let mut writer = StreamingPmtilesWriter::new(Compression::Gzip).unwrap();
        writer.set_layer_name("t");
        writer.set_declared_min_zoom(0);
        writer.add_tile(2, 1, 1, &[0x1a, 0x00]).unwrap();
        writer.add_tile(4, 5, 5, &[0x1a, 0x01]).unwrap();
        writer.finalize(&path).unwrap();
        crate::archive_index::assert_header_zooms_match_tiles(&path);

        let data = fs::read(&path).unwrap();
        let header = Header::from_bytes(&data[..127]).unwrap();
        assert_eq!(
            header.min_zoom, 2,
            "header must be the shallowest zoom that actually holds a tile, \
             never the declared minimum -- go-pmtiles verify checks this"
        );
        assert_eq!(header.max_zoom, 4);

        let start = header.json_metadata_offset as usize;
        let end = start + header.json_metadata_length as usize;
        let mut json = String::new();
        GzDecoder::new(&data[start..end])
            .read_to_string(&mut json)
            .unwrap();
        assert!(
            json.contains(r#""minzoom":0"#),
            "vector_layers must still advertise the declared minimum: {json}"
        );
    }

    /// A declared minimum finer than the coarsest tile present cannot narrow
    /// the range: the tiles are there, the header must cover them.
    #[test]
    fn streaming_writer_declared_min_zoom_never_hides_written_tiles() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("declared-narrow.pmtiles");
        let mut writer = StreamingPmtilesWriter::new(Compression::Gzip).unwrap();
        writer.set_layer_name("t");
        writer.set_declared_min_zoom(3);
        writer.add_tile(2, 1, 1, &[0x1a, 0x00]).unwrap();
        writer.finalize(&path).unwrap();
        let data = fs::read(&path).unwrap();
        assert_eq!(Header::from_bytes(&data[..127]).unwrap().min_zoom, 2);
    }

    /// A declared minimum over an archive that got no tiles at all must not
    /// outrun the zero max zoom the empty archive collapses to: the header
    /// stays z0..z0 (min <= max), as it was before declared minimums existed.
    #[test]
    fn streaming_writer_declared_min_zoom_over_zero_tiles_stays_z0() {
        use flate2::read::GzDecoder;
        use std::io::Read;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("declared-empty.pmtiles");
        let mut writer = StreamingPmtilesWriter::new(Compression::Gzip).unwrap();
        writer.set_layer_name("t");
        writer.set_declared_min_zoom(3);
        writer.finalize(&path).unwrap();

        let data = fs::read(&path).unwrap();
        let header = Header::from_bytes(&data[..127]).unwrap();
        assert_eq!(header.min_zoom, 0, "empty archive is z0..z0, not z3..z0");
        assert_eq!(header.max_zoom, 0);
        assert_eq!(header.center_zoom, 0);

        let start = header.json_metadata_offset as usize;
        let end = start + header.json_metadata_length as usize;
        let mut json = String::new();
        GzDecoder::new(&data[start..end])
            .read_to_string(&mut json)
            .unwrap();
        assert!(
            json.contains(r#""minzoom":0"#),
            "vector_layers of an empty archive stay at minzoom 0: {json}"
        );
    }

    // -------------------------------------------------------------------------
    // Compression Configuration Tests
    // -------------------------------------------------------------------------

    #[test]
    fn test_writer_brotli_compression() {
        let mut writer = StreamingPmtilesWriter::new(Compression::Brotli).unwrap();
        let mvt_data = vec![0x1a; 100]; // Compressible data

        writer.add_tile(0, 0, 0, &mvt_data).unwrap();
        writer.set_bounds(&TileBounds::new(-180.0, -85.0, 180.0, 85.0));

        let path = Path::new("/tmp/test-pmtiles-brotli.pmtiles");
        let _ = fs::remove_file(path);

        writer
            .finalize(path)
            .expect("Should write file with brotli");

        let data = fs::read(path).unwrap();

        // Verify header
        assert_eq!(&data[0..7], b"PMTiles");
        assert_eq!(data[7], 3);

        // Check compression bytes in header (97 = internal, 98 = tile)
        assert_eq!(data[97], Compression::Brotli as u8);
        assert_eq!(data[98], Compression::Brotli as u8);

        let _ = fs::remove_file(path);
    }

    #[test]
    fn test_writer_zstd_compression() {
        let mut writer = StreamingPmtilesWriter::new(Compression::Zstd).unwrap();
        let mvt_data = vec![0x1a; 100];

        writer.add_tile(0, 0, 0, &mvt_data).unwrap();
        writer.set_bounds(&TileBounds::new(-180.0, -85.0, 180.0, 85.0));

        let path = Path::new("/tmp/test-pmtiles-zstd.pmtiles");
        let _ = fs::remove_file(path);

        writer.finalize(path).expect("Should write file with zstd");

        let data = fs::read(path).unwrap();

        // Check compression bytes in header
        assert_eq!(data[97], Compression::Zstd as u8);
        assert_eq!(data[98], Compression::Zstd as u8);

        let _ = fs::remove_file(path);
    }

    #[test]
    fn test_writer_no_compression() {
        let mut writer = StreamingPmtilesWriter::new(Compression::None).unwrap();
        let mvt_data = vec![0x1a, 0x00];

        writer.add_tile(0, 0, 0, &mvt_data).unwrap();
        writer.set_bounds(&TileBounds::new(-180.0, -85.0, 180.0, 85.0));

        let path = Path::new("/tmp/test-pmtiles-none.pmtiles");
        let _ = fs::remove_file(path);

        writer
            .finalize(path)
            .expect("Should write file without compression");

        let data = fs::read(path).unwrap();

        // Check compression bytes in header
        assert_eq!(data[97], Compression::None as u8);
        assert_eq!(data[98], Compression::None as u8);

        let _ = fs::remove_file(path);
    }

    // -------------------------------------------------------------------------
    // Tile Deduplication Tests
    // -------------------------------------------------------------------------

    #[test]
    fn test_writer_dedup_run_length_consecutive() {
        let mut writer = StreamingPmtilesWriter::new(Compression::Gzip).unwrap();

        // Add consecutive tiles with same content (should use run_length)
        let tile = vec![0x1a, 0x10];
        // Zoom 1 tiles: IDs 1, 2, 3, 4 (consecutive in Hilbert order)
        writer.add_tile(1, 0, 0, &tile).unwrap(); // ID 1
        writer.add_tile(1, 0, 1, &tile).unwrap(); // ID 2
        writer.add_tile(1, 1, 1, &tile).unwrap(); // ID 3
        writer.add_tile(1, 1, 0, &tile).unwrap(); // ID 4

        let path = Path::new("/tmp/test-pmtiles-runlength.pmtiles");
        let _ = fs::remove_file(path);
        writer.finalize(path).unwrap();

        let data = fs::read(path).unwrap();

        // Verify header counts
        let addressed_count = u64::from_le_bytes(data[72..80].try_into().unwrap());
        let entries_count = u64::from_le_bytes(data[80..88].try_into().unwrap());
        let contents_count = u64::from_le_bytes(data[88..96].try_into().unwrap());

        // 4 tiles addressed
        assert_eq!(addressed_count, 4);
        // But only 1 directory entry (run_length = 4)
        assert_eq!(entries_count, 1);
        // And only 1 unique content
        assert_eq!(contents_count, 1);

        let _ = fs::remove_file(path);
    }

    #[test]
    fn test_writer_dedup_header_stats() {
        // 10 tiles, 3 unique contents
        let tile_a = vec![0x1a, 0x01];
        let tile_b = vec![0x1a, 0x02];
        let tile_c = vec![0x1a, 0x03];
        let mut writer2 = StreamingPmtilesWriter::new(Compression::Gzip).unwrap();

        // Add 10 tiles with 3 unique contents at zoom 0-2
        writer2.add_tile(0, 0, 0, &tile_a).unwrap();
        writer2.add_tile(1, 0, 0, &tile_a).unwrap(); // dup A
        writer2.add_tile(1, 0, 1, &tile_a).unwrap(); // dup A
        writer2.add_tile(1, 1, 1, &tile_b).unwrap();
        writer2.add_tile(1, 1, 0, &tile_b).unwrap(); // dup B
        writer2.add_tile(2, 0, 0, &tile_c).unwrap();
        writer2.add_tile(2, 0, 1, &tile_a).unwrap(); // dup A
        writer2.add_tile(2, 1, 0, &tile_b).unwrap(); // dup B
        writer2.add_tile(2, 1, 1, &tile_c).unwrap(); // dup C
        writer2.add_tile(2, 2, 0, &tile_c).unwrap(); // dup C

        let path = Path::new("/tmp/test-pmtiles-header-stats.pmtiles");
        let _ = fs::remove_file(path);
        writer2.finalize(path).unwrap();

        let data = fs::read(path).unwrap();

        let addressed_count = u64::from_le_bytes(data[72..80].try_into().unwrap());
        let contents_count = u64::from_le_bytes(data[88..96].try_into().unwrap());

        assert_eq!(addressed_count, 10, "Should address 10 tiles");
        assert_eq!(contents_count, 3, "Should have 3 unique contents");

        let _ = fs::remove_file(path);
    }

    // =========================================================================
    // StreamingPmtilesWriter Tests (TDD)
    // =========================================================================

    #[test]
    fn test_streaming_writer_creates_temp_file() {
        let writer =
            StreamingPmtilesWriter::new(Compression::Gzip).expect("Should create streaming writer");

        // Temp file should exist
        assert!(
            writer.temp_path().exists(),
            "Temp file should be created at {:?}",
            writer.temp_path()
        );

        // Clean up happens on drop
        let temp_path = writer.temp_path().to_path_buf();
        drop(writer);
        assert!(
            !temp_path.exists(),
            "Temp file should be cleaned up on drop"
        );
    }

    #[test]
    fn test_streaming_writer_add_tile_writes_to_temp() {
        let mut writer =
            StreamingPmtilesWriter::new(Compression::Gzip).expect("Should create streaming writer");

        // Add a tile
        let mvt_data = vec![0x1a, 0x00, 0x01, 0x02];
        writer.add_tile(0, 0, 0, &mvt_data).unwrap();

        // Stats should reflect the write
        let stats = writer.stats();
        assert_eq!(stats.total_tiles, 1);
        assert_eq!(stats.unique_tiles, 1);
        assert!(
            stats.bytes_written > 0,
            "Should have written bytes to temp file"
        );

        // Note: The BufWriter may not have flushed to disk yet, so we check our
        // internal stats rather than file metadata (which requires flush)
        assert_eq!(
            stats.bytes_written, writer.current_offset,
            "bytes_written should match current_offset"
        );
    }

    #[test]
    fn test_streaming_writer_dedup_same_content() {
        let mut writer =
            StreamingPmtilesWriter::new(Compression::Gzip).expect("Should create streaming writer");

        // Add 3 tiles with identical content
        let ocean_tile = vec![0x1a, 0x00];
        writer.add_tile(1, 0, 0, &ocean_tile).unwrap();
        writer.add_tile(1, 0, 1, &ocean_tile).unwrap();
        writer.add_tile(1, 1, 1, &ocean_tile).unwrap();

        let stats = writer.stats();
        assert_eq!(stats.total_tiles, 3, "Should track 3 total tiles");
        assert_eq!(stats.unique_tiles, 1, "Should only have 1 unique tile");
        assert!(
            stats.bytes_saved_dedup > 0,
            "Should have saved bytes via deduplication"
        );
    }

    #[test]
    fn test_streaming_writer_finalize_creates_valid_pmtiles() {
        let mut writer =
            StreamingPmtilesWriter::new(Compression::Gzip).expect("Should create streaming writer");

        // Add a few tiles
        writer.add_tile(0, 0, 0, &[0x1a, 0x00]).unwrap();
        writer.add_tile(1, 0, 0, &[0x1a, 0x01]).unwrap();
        writer.add_tile(1, 0, 1, &[0x1a, 0x02]).unwrap();
        writer.set_bounds(&TileBounds::new(-180.0, -85.0, 180.0, 85.0));

        let output_path = Path::new("/tmp/test-streaming-pmtiles.pmtiles");
        let _ = fs::remove_file(output_path);

        let stats = writer.finalize(output_path).expect("Should finalize");

        // Verify file was created with valid PMTiles structure
        assert!(output_path.exists(), "Output file should exist");

        let data = fs::read(output_path).unwrap();

        // Check magic and version
        assert_eq!(&data[0..7], b"PMTiles", "Should have PMTiles magic");
        assert_eq!(data[7], 3, "Should be version 3");

        // Check tile counts in header
        let addressed_count = u64::from_le_bytes(data[72..80].try_into().unwrap());
        assert_eq!(addressed_count, 3, "Should have 3 addressed tiles");

        // Verify stats
        assert_eq!(stats.total_tiles, 3);
        assert_eq!(stats.unique_tiles, 3); // All different content

        // Clean up
        let _ = fs::remove_file(output_path);
    }

    /// Streaming counterpart of `test_writer_bounds_keep_exact_mercator_latitude`:
    /// the streaming writer has its own `set_bounds`, so it needs its own
    /// guard against the clamp regressing to a rounded ±85.05 (#416).
    #[test]
    fn test_streaming_writer_bounds_keep_exact_mercator_latitude() {
        let mut writer =
            StreamingPmtilesWriter::new(Compression::Gzip).expect("Should create streaming writer");
        writer.add_tile(0, 0, 0, &[0x1a, 0x00]).unwrap();
        writer.set_bounds(&TileBounds::new(
            -180.0,
            -85.051_128_779_806_59,
            180.0,
            85.051_128_779_806_59,
        ));

        let dir = tempfile::tempdir().unwrap();
        let output_path = dir.path().join("streaming-bounds-mercator-clamp.pmtiles");
        writer.finalize(&output_path).expect("Should finalize");

        let data = fs::read(&output_path).unwrap();
        let min_lat = i32::from_le_bytes(data[106..110].try_into().unwrap());
        let max_lat = i32::from_le_bytes(data[114..118].try_into().unwrap());

        assert_eq!(max_lat, 850_511_287, "max_lat must keep the exact bound");
        assert_eq!(min_lat, -850_511_287, "min_lat must keep the exact bound");
    }

    #[test]
    fn test_streaming_writer_memory_bounded() {
        let mut writer =
            StreamingPmtilesWriter::new(Compression::Gzip).expect("Should create streaming writer");

        // Add many tiles (simulating a large file scenario)
        // Even with 1000 tiles, memory should stay low
        // Use valid coordinates for each zoom level
        let mut count = 0;
        for z in 0..10u8 {
            let max_coord = 1u32 << z; // Valid range: 0 to max_coord-1
            for x in 0..max_coord.min(10) {
                for y in 0..max_coord.min(10) {
                    let data = vec![0x1a, z, (x & 0xFF) as u8, (y & 0xFF) as u8, count as u8];
                    writer.add_tile(z, x, y, &data).unwrap();
                    count += 1;
                    if count >= 1000 {
                        break;
                    }
                }
                if count >= 1000 {
                    break;
                }
            }
            if count >= 1000 {
                break;
            }
        }

        let stats = writer.stats();

        // Memory estimate should be bounded: ~64 bytes per entry (24 dir + 40 dedup)
        // 1000 tiles × 64 bytes = ~64KB (not 40MB of tile data)
        let estimated_mem = stats.estimated_memory_bytes();
        assert!(
            estimated_mem < 200_000, // Less than 200KB
            "Memory usage should be bounded, got {} bytes",
            estimated_mem
        );

        // Clean up (finalize not needed for this test)
    }

    #[test]
    fn test_streaming_writer_with_feature_count() {
        use flate2::read::GzDecoder;
        use std::io::Read;

        let mut writer = StreamingPmtilesWriter::new(Compression::Gzip).unwrap();
        writer.set_layer_name("buildings");

        // Add tiles with feature counts
        writer
            .add_tile_with_count(0, 0, 0, &[0x1a, 0x00], 100)
            .unwrap();
        writer
            .add_tile_with_count(1, 0, 0, &[0x1a, 0x01], 50)
            .unwrap();
        writer
            .add_tile_with_count(1, 0, 1, &[0x1a, 0x02], 75)
            .unwrap();

        let output_path = Path::new("/tmp/test-streaming-features.pmtiles");
        let _ = fs::remove_file(output_path);
        writer.finalize(output_path).unwrap();

        let data = fs::read(output_path).unwrap();

        // Extract metadata and check tilestats
        let metadata_offset = u64::from_le_bytes(data[24..32].try_into().unwrap()) as usize;
        let metadata_length = u64::from_le_bytes(data[32..40].try_into().unwrap()) as usize;
        let compressed_metadata = &data[metadata_offset..metadata_offset + metadata_length];

        let mut decoder = GzDecoder::new(compressed_metadata);
        let mut metadata_json = String::new();
        decoder.read_to_string(&mut metadata_json).unwrap();

        // Should have tilestats with total feature count
        assert!(
            metadata_json.contains("\"count\":225"),
            "Should have total feature count 225, got: {}",
            metadata_json
        );

        let _ = fs::remove_file(output_path);
    }

    // -------------------------------------------------------------------------
    // Leaf Directory Tests (Issue #88)
    // -------------------------------------------------------------------------

    /// PMTiles initial HTTP range request size (16KB)
    const INITIAL_FETCH_SIZE: usize = 16384;
    /// PMTiles header size
    const HEADER_SIZE: usize = 127;
    /// Maximum root directory size that fits in initial fetch
    const MAX_ROOT_DIR_SIZE: usize = INITIAL_FETCH_SIZE - HEADER_SIZE;

    #[test]
    fn test_large_archive_uses_leaf_directories() {
        // Create enough tiles to exceed 16KB root directory
        // gzip compresses directory entries very well (~1-5 bytes/entry compressed)
        // libdeflate fits 10,000 of these entries in 14 KB, so use 20,000
        let num_tiles = 20_000;

        let mut writer = StreamingPmtilesWriter::new(Compression::Gzip).unwrap();
        writer.set_layer_name("test");
        writer.set_bounds(&TileBounds::new(-180.0, -85.0, 180.0, 85.0));

        // Add many tiles at zoom 12 (distributed across tile space)
        // Using higher zoom means larger tile_ids = less compressible
        for i in 0..num_tiles {
            let x = i % 4096;
            let y = i / 4096;
            let data = vec![0x1a, (i & 0xff) as u8, ((i >> 8) & 0xff) as u8];
            writer.add_tile(12, x as u32, y as u32, &data).unwrap();
        }

        let output_path = Path::new("/tmp/test-leaf-directories.pmtiles");
        let _ = fs::remove_file(output_path);
        writer.finalize(output_path).unwrap();

        // Read the header and verify leaf directories are used
        let data = fs::read(output_path).unwrap();

        // Extract header fields
        let root_dir_length = u64::from_le_bytes(data[16..24].try_into().unwrap()) as usize;
        let leaf_dirs_offset = u64::from_le_bytes(data[40..48].try_into().unwrap());
        let leaf_dirs_length = u64::from_le_bytes(data[48..56].try_into().unwrap());

        // Debug output
        eprintln!(
            "Archive stats: root_dir_length={}, leaf_dirs_offset={}, leaf_dirs_length={}, MAX={}",
            root_dir_length, leaf_dirs_offset, leaf_dirs_length, MAX_ROOT_DIR_SIZE
        );

        // Root directory must fit in initial fetch (16KB - 127 byte header)
        assert!(
            root_dir_length <= MAX_ROOT_DIR_SIZE,
            "Root directory ({} bytes) must fit in initial fetch ({} bytes)",
            root_dir_length,
            MAX_ROOT_DIR_SIZE
        );

        // With 20,000 tiles, we MUST have leaf directories
        assert!(
            leaf_dirs_offset > 0,
            "Large archive should have leaf directories (offset={})",
            leaf_dirs_offset
        );
        assert!(
            leaf_dirs_length > 0,
            "Large archive should have leaf directories (length={})",
            leaf_dirs_length
        );

        let _ = fs::remove_file(output_path);
    }

    #[test]
    fn test_small_archive_no_leaf_directories() {
        // Small archive should NOT use leaf directories (they're overhead)
        let mut writer = StreamingPmtilesWriter::new(Compression::Gzip).unwrap();
        writer.set_layer_name("test");

        // Add just a few tiles
        for i in 0..10 {
            let data = vec![0x1a, i as u8];
            writer.add_tile(0, 0, 0, &data).unwrap();
        }

        let output_path = Path::new("/tmp/test-no-leaf-directories.pmtiles");
        let _ = fs::remove_file(output_path);
        writer.finalize(output_path).unwrap();

        let data = fs::read(output_path).unwrap();
        let leaf_dirs_offset = u64::from_le_bytes(data[40..48].try_into().unwrap());
        let leaf_dirs_length = u64::from_le_bytes(data[48..56].try_into().unwrap());

        // A small archive has no leaf directories...
        assert_eq!(
            leaf_dirs_length, 0,
            "Small archive should not have leaf directories"
        );
        // ...but its OFFSET must still point at the (empty) leaf section rather
        // than being zeroed. This test previously asserted 0, which is what
        // made every small archive this writer produced fail go-pmtiles:
        //
        //     Failed to verify archive, Leaf directories offset=0 must not be 0
        //
        // The section sits between the metadata and the tile data, so with no
        // leaves it is an empty span at the end of the metadata -- which is
        // also where the tile data begins.
        let metadata_offset = u64::from_le_bytes(data[24..32].try_into().unwrap());
        let metadata_length = u64::from_le_bytes(data[32..40].try_into().unwrap());
        let tile_data_offset = u64::from_le_bytes(data[56..64].try_into().unwrap());
        assert_ne!(
            leaf_dirs_offset, 0,
            "leaf_dirs_offset must never be 0 -- go-pmtiles rejects the archive"
        );
        assert_eq!(leaf_dirs_offset, metadata_offset + metadata_length);
        assert_eq!(leaf_dirs_offset, tile_data_offset);

        let _ = fs::remove_file(output_path);
    }

    #[test]
    fn test_leaf_directory_entries_have_run_length_zero() {
        // When leaf directories are used, root entries pointing to them
        // must have run_length = 0 (per PMTiles spec)
        let num_tiles = 3000;

        let mut writer = StreamingPmtilesWriter::new(Compression::Gzip).unwrap();
        writer.set_layer_name("test");

        for i in 0..num_tiles {
            let x = i % 1024;
            let y = i / 1024;
            let data = vec![0x1a, (i & 0xff) as u8];
            writer.add_tile(10, x as u32, y as u32, &data).unwrap();
        }

        let output_path = Path::new("/tmp/test-leaf-run-length.pmtiles");
        let _ = fs::remove_file(output_path);
        writer.finalize(output_path).unwrap();

        let data = fs::read(output_path).unwrap();

        // Extract and decompress root directory
        let root_dir_offset = u64::from_le_bytes(data[8..16].try_into().unwrap()) as usize;
        let root_dir_length = u64::from_le_bytes(data[16..24].try_into().unwrap()) as usize;
        let leaf_dirs_length = u64::from_le_bytes(data[48..56].try_into().unwrap());

        // Only check if we have leaf directories
        if leaf_dirs_length > 0 {
            let compressed_root = &data[root_dir_offset..root_dir_offset + root_dir_length];

            use flate2::read::GzDecoder;
            use std::io::Read;
            let mut decoder = GzDecoder::new(compressed_root);
            let mut decompressed = Vec::new();
            decoder.read_to_end(&mut decompressed).unwrap();

            // Decode directory to verify run_length = 0 for leaf pointers
            let entries = decode_directory(&decompressed).unwrap();

            // All entries in root should be leaf pointers (run_length = 0)
            for entry in &entries {
                assert_eq!(
                    entry.run_length, 0,
                    "Root directory entries pointing to leaves must have run_length=0, got {}",
                    entry.run_length
                );
            }
        }

        let _ = fs::remove_file(output_path);
    }

    #[test]
    fn add_tile_precompressed_matches_add_tile_with_count() {
        // Issue #227 moves gzip off the serial writer thread: the export loop
        // now compresses tiles inside the parallel encode section and hands the
        // finished bytes (plus the *uncompressed* hash) to
        // add_tile_precompressed. The resulting archive must be byte-identical
        // to compressing serially via add_tile_with_count, including dedup: the
        // 4th tile below repeats the 1st tile's content.
        let tiles: Vec<(u8, u32, u32, Vec<u8>)> = vec![
            (0, 0, 0, vec![0x1a, 0x05, b'h', b'e', b'l', b'l', b'o']),
            (1, 0, 0, vec![0x1a, 0x03, b'a', b'b', b'c']),
            (1, 0, 1, vec![0x1a, 0x03, b'x', b'y', b'z']),
            (1, 1, 1, vec![0x1a, 0x05, b'h', b'e', b'l', b'l', b'o']), // dup of (0,0,0)
        ];
        let dir = std::env::temp_dir();

        // Baseline: writer compresses each tile serially.
        let mut serial = StreamingPmtilesWriter::new(Compression::Gzip).unwrap();
        serial.set_layer_name("test");
        serial.set_bounds(&TileBounds::new(-180.0, -85.0, 180.0, 85.0));
        for (z, x, y, data) in &tiles {
            serial.add_tile_with_count(*z, *x, *y, data, 1).unwrap();
        }
        let serial_path = dir.join("gpq-227-serial.pmtiles");
        let _ = fs::remove_file(&serial_path);
        serial.finalize(&serial_path).unwrap();

        // New path: compress up front, hand bytes + uncompressed hash to writer.
        let mut parallel = StreamingPmtilesWriter::new(Compression::Gzip).unwrap();
        parallel.set_layer_name("test");
        parallel.set_bounds(&TileBounds::new(-180.0, -85.0, 180.0, 85.0));
        for (z, x, y, data) in &tiles {
            let hash = crate::dedup::TileHasher::hash(data);
            let compressed = compression::compress(data, Compression::Gzip).unwrap();
            parallel
                .add_tile_precompressed(
                    crate::tile::TileCoord {
                        z: *z,
                        x: *x,
                        y: *y,
                    },
                    hash,
                    &compressed,
                    data.len(),
                    1,
                )
                .unwrap();
        }
        let parallel_path = dir.join("gpq-227-parallel.pmtiles");
        let _ = fs::remove_file(&parallel_path);
        parallel.finalize(&parallel_path).unwrap();

        let a = fs::read(&serial_path).unwrap();
        let b = fs::read(&parallel_path).unwrap();
        assert_eq!(
            a, b,
            "precompressed archive must be byte-identical to serial compression"
        );

        let _ = fs::remove_file(&serial_path);
        let _ = fs::remove_file(&parallel_path);
    }

    #[test]
    fn checkpoint_produces_valid_capped_pmtiles() {
        // Issue #229: a mid-run checkpoint must produce a fully valid PMTiles
        // archive capped at the zooms written so far, WITHOUT consuming the
        // writer — the export loop keeps adding finer levels afterwards.
        let mut writer = StreamingPmtilesWriter::new(Compression::Gzip).unwrap();
        writer.set_layer_name("test");
        writer.set_bounds(&TileBounds::new(-180.0, -85.0, 180.0, 85.0));

        // Two coarse levels finished (z0: 1 tile, z1: 2 tiles).
        writer.add_tile(0, 0, 0, &[0x1a, 0x00]).unwrap();
        writer.add_tile(1, 0, 0, &[0x1a, 0x01]).unwrap();
        writer.add_tile(1, 0, 1, &[0x1a, 0x02]).unwrap();

        let ckpt_path = std::env::temp_dir().join("gpq-229-checkpoint.pmtiles");
        let _ = fs::remove_file(&ckpt_path);
        writer
            .checkpoint(&ckpt_path)
            .expect("checkpoint should succeed");

        // Checkpoint is a valid, capped archive.
        let ck = fs::read(&ckpt_path).unwrap();
        assert_eq!(&ck[0..7], b"PMTiles", "checkpoint has PMTiles magic");
        assert_eq!(ck[7], 3, "checkpoint is version 3");
        assert_eq!(ck[100], 0, "checkpoint min_zoom == 0");
        assert_eq!(
            ck[101], 1,
            "checkpoint max_zoom capped at last finished level"
        );
        let ck_addressed = u64::from_le_bytes(ck[72..80].try_into().unwrap());
        assert_eq!(ck_addressed, 3, "checkpoint holds the 3 finished tiles");

        // Writer is still usable: add a finer level and finalize.
        writer.add_tile(2, 0, 0, &[0x1a, 0x03]).unwrap();
        let final_path = std::env::temp_dir().join("gpq-229-checkpoint-final.pmtiles");
        let _ = fs::remove_file(&final_path);
        writer
            .finalize(&final_path)
            .expect("finalize after checkpoint");

        let fin = fs::read(&final_path).unwrap();
        assert_eq!(fin[101], 2, "final max_zoom includes the finer level");
        let fin_addressed = u64::from_le_bytes(fin[72..80].try_into().unwrap());
        assert_eq!(fin_addressed, 4, "final holds all 4 tiles");

        let _ = fs::remove_file(&ckpt_path);
        let _ = fs::remove_file(&final_path);
    }

    /// `finalize`'s packed assembly consumes the spool back to front, in
    /// chunks, writing the output sparsely from its end. The archive must be
    /// byte-identical to the forward copy a checkpoint makes of the same
    /// state, and the copy must leave the spool empty. A 7-byte chunk makes
    /// a small archive cross many chunk boundaries, including a partial
    /// first chunk.
    #[test]
    fn finalize_consuming_the_spool_matches_the_forward_copy() {
        let dir = tempfile::tempdir().unwrap();
        let mut w = StreamingPmtilesWriter::new(Compression::Gzip).unwrap();
        w.set_layer_name("test");
        w.set_bounds(&TileBounds::new(-180.0, -85.0, 180.0, 85.0));
        w.spool_copy_chunk = 7;
        for (i, x) in (0..16u32).enumerate() {
            let body: Vec<u8> = (0..(5 + i % 4) as u8).map(|b| b ^ i as u8).collect();
            w.add_tile(4, x, 3, &body).unwrap();
        }
        // A dedup hit, so the directory carries a back-reference too.
        w.add_tile(4, 0, 4, &[0, 1, 2, 3, 4]).unwrap();
        assert!(w.current_offset > 3 * 7 && !w.current_offset.is_multiple_of(7));

        let forward = dir.path().join("forward.pmtiles");
        w.checkpoint(&forward).unwrap();
        // Before finalize, which removes the spool: the copy itself frees it.
        let spool = fs::read(&w.temp_path).unwrap();
        let copy = File::create(dir.path().join("copy")).unwrap();
        w.copy_spool_consuming(&copy, 0, 3).unwrap();
        assert_eq!(fs::metadata(&w.temp_path).unwrap().len(), 0);
        assert_eq!(fs::read(dir.path().join("copy")).unwrap()[3..], spool);
        fs::write(&w.temp_path, &spool).unwrap();
        let consumed = dir.path().join("consumed.pmtiles");
        w.finalize(&consumed).unwrap();

        assert_eq!(fs::read(&forward).unwrap(), fs::read(&consumed).unwrap());
    }

    #[test]
    fn checkpoint_then_finalize_byte_identical_to_no_checkpoint() {
        // Issue #229: intermediate checkpoints must NOT change the final bytes.
        // Both checkpoint and finalize route through the same archive assembler,
        // so a run that checkpoints midway must be byte-identical to one that
        // never checkpoints. The 4th tile dups the 1st to exercise dedup.
        let tiles: Vec<(u8, u32, u32, Vec<u8>)> = vec![
            (0, 0, 0, vec![0x1a, 0x05, b'h', b'e', b'l', b'l', b'o']),
            (1, 0, 0, vec![0x1a, 0x03, b'a', b'b', b'c']),
            (1, 0, 1, vec![0x1a, 0x03, b'x', b'y', b'z']),
            (1, 1, 1, vec![0x1a, 0x05, b'h', b'e', b'l', b'l', b'o']), // dup of (0,0,0)
        ];
        let dir = std::env::temp_dir();

        // Baseline: no checkpoint, single finalize.
        let mut plain = StreamingPmtilesWriter::new(Compression::Gzip).unwrap();
        plain.set_layer_name("test");
        plain.set_bounds(&TileBounds::new(-180.0, -85.0, 180.0, 85.0));
        for (z, x, y, data) in &tiles {
            plain.add_tile(*z, *x, *y, data).unwrap();
        }
        let plain_path = dir.join("gpq-229-plain.pmtiles");
        let _ = fs::remove_file(&plain_path);
        plain.finalize(&plain_path).unwrap();

        // Checkpointed: assemble the archive after the first tile, keep going.
        let mut ckpt = StreamingPmtilesWriter::new(Compression::Gzip).unwrap();
        ckpt.set_layer_name("test");
        ckpt.set_bounds(&TileBounds::new(-180.0, -85.0, 180.0, 85.0));
        let ckpt_path = dir.join("gpq-229-intermediate.pmtiles");
        let final_path = dir.join("gpq-229-checkpointed-final.pmtiles");
        let _ = fs::remove_file(&final_path);
        for (i, (z, x, y, data)) in tiles.iter().enumerate() {
            ckpt.add_tile(*z, *x, *y, data).unwrap();
            if i == 0 {
                let _ = fs::remove_file(&ckpt_path);
                ckpt.checkpoint(&ckpt_path).unwrap();
            }
        }
        ckpt.finalize(&final_path).unwrap();

        let a = fs::read(&plain_path).unwrap();
        let b = fs::read(&final_path).unwrap();
        assert_eq!(
            a, b,
            "checkpointed run must be byte-identical to the non-checkpointed finalize"
        );

        let _ = fs::remove_file(&plain_path);
        let _ = fs::remove_file(&ckpt_path);
        let _ = fs::remove_file(&final_path);
    }

    // -------------------------------------------------------------------------
    // Clustered header flag honesty
    // -------------------------------------------------------------------------

    /// An export adds tiles zoom-by-zoom in row-major `(x, y)` order, not
    /// tile-id (Hilbert) order — but the writer used to stamp every archive
    /// `clustered: true` regardless. Once `self.entries` is sorted by
    /// `tile_id` for the directory, a row-major add order leaves offsets
    /// scattered rather than monotonic, so a header claiming `clustered`
    /// here would be a lie go-pmtiles' `verify` catches ("out-of-order entry
    /// in clustered archive").
    #[test]
    fn clustered_false_when_tiles_added_row_major() {
        let mut writer = StreamingPmtilesWriter::new(Compression::Gzip).unwrap();
        writer.set_layer_name("test");
        writer.set_bounds(&TileBounds::new(-180.0, -85.0, 180.0, 85.0));

        // z2 has 16 tiles; row-major (y outer, x inner) add order is not
        // Hilbert tile-id order at any zoom >= 1, so sorting by tile_id
        // afterwards does not recover the order these offsets were assigned
        // in. Distinct, differently-sized payloads so nothing dedups.
        for y in 0..4u32 {
            for x in 0..4u32 {
                let n = y * 4 + x;
                let data = vec![n as u8; 20 + n as usize];
                writer.add_tile(2, x, y, &data).unwrap();
            }
        }

        let tmp = tempfile::NamedTempFile::new().unwrap();
        writer.finalize(tmp.path()).unwrap();

        let bytes = fs::read(tmp.path()).unwrap();
        let header = Header::from_bytes(&bytes).unwrap();
        assert!(
            !header.clustered,
            "row-major add order is not tile-id order; the header must not claim clustered"
        );
        assert_eq!(
            header.clustered,
            verify_clustered(tmp.path()).unwrap(),
            "the writer's own flag must agree with what the bytes on disk deliver"
        );
    }

    /// The counterpart to `clustered_false_when_tiles_added_row_major`:
    /// tiles added in ascending tile-id order keep the directory's offsets
    /// monotonic, so the archive genuinely is clustered and the header may
    /// say so.
    #[test]
    fn clustered_true_when_added_in_tile_id_order() {
        let mut writer = StreamingPmtilesWriter::new(Compression::Gzip).unwrap();
        writer.set_layer_name("test");
        writer.set_bounds(&TileBounds::new(-180.0, -85.0, 180.0, 85.0));

        let mut tiles: Vec<(u8, u32, u32)> = (0..4u32)
            .flat_map(|y| (0..4u32).map(move |x| (2u8, x, y)))
            .collect();
        tiles.sort_by_key(|&(z, x, y)| tile_id(z, x, y));

        for (z, x, y) in &tiles {
            let n = x + y * 4;
            let data = vec![n as u8; 20 + n as usize];
            writer.add_tile(*z, *x, *y, &data).unwrap();
        }

        let tmp = tempfile::NamedTempFile::new().unwrap();
        writer.finalize(tmp.path()).unwrap();

        let bytes = fs::read(tmp.path()).unwrap();
        let header = Header::from_bytes(&bytes).unwrap();
        assert!(
            header.clustered,
            "adding tiles in tile-id order keeps offsets monotonic"
        );
        assert_eq!(header.clustered, verify_clustered(tmp.path()).unwrap());
    }

    /// A dedup back-reference — an entry whose offset points at bytes
    /// already accounted for, not at the running high-water mark — is legal
    /// in a clustered archive (go-pmtiles' `verify` allows it explicitly).
    /// Tiles are still added in tile-id order here; only the *content*
    /// repeats, exercising the `offset + length <= end` branch of the
    /// predicate rather than only the trivial always-append case covered by
    /// `clustered_true_when_added_in_tile_id_order`.
    #[test]
    fn clustered_true_with_duplicate_backreference() {
        let mut writer = StreamingPmtilesWriter::new(Compression::Gzip).unwrap();
        writer.set_layer_name("test");
        writer.set_bounds(&TileBounds::new(-180.0, -85.0, 180.0, 85.0));

        let mut tiles: Vec<(u8, u32, u32)> = (0..4u32)
            .flat_map(|y| (0..4u32).map(move |x| (2u8, x, y)))
            .collect();
        tiles.sort_by_key(|&(z, x, y)| tile_id(z, x, y));

        let dup_data = vec![0xABu8; 32];
        for (i, (z, x, y)) in tiles.iter().enumerate() {
            // Every third tile repeats the same content, so the dedup
            // back-reference points well behind the running high-water mark,
            // not merely at the immediately preceding entry.
            let data = if i % 3 == 0 {
                dup_data.clone()
            } else {
                let n = x + y * 4;
                vec![n as u8; 20 + n as usize]
            };
            writer.add_tile(*z, *x, *y, &data).unwrap();
        }

        let tmp = tempfile::NamedTempFile::new().unwrap();
        writer.finalize(tmp.path()).unwrap();

        let bytes = fs::read(tmp.path()).unwrap();
        let header = Header::from_bytes(&bytes).unwrap();
        assert!(
            header.clustered,
            "a dedup back-reference into already-written bytes is legal in a clustered archive"
        );
        assert_eq!(header.clustered, verify_clustered(tmp.path()).unwrap());
    }

    #[test]
    fn add_run_precompressed_matches_single_adds_byte_for_byte() {
        use crate::tile::TileCoord;
        let write = |path: &Path, runs: bool| {
            let mut w = StreamingPmtilesWriter::new(Compression::Gzip).unwrap();
            w.set_layer_name("t");
            // (first z3 x, y, run, body): a fresh body, a run of it, a run
            // that dedups against an earlier body, and a lone tile between.
            let plan: [(u32, u32, u32, &[u8]); 4] = [
                (0, 0, 1, b"aa"),
                (1, 0, 6, b"bb"),
                (3, 1, 3, b"aa"),
                (3, 2, 4, b"cc"),
            ];
            for (x, y, run, body) in plan {
                let first = tile_id(3, x, y);
                let hash = crate::dedup::TileHasher::hash(body);
                if runs {
                    let (z, x, y) = tile_id_to_zxy(first).unwrap();
                    w.add_run_precompressed(TileCoord { z, x, y }, run, hash, body, 10, 2)
                        .unwrap();
                } else {
                    for id in first..first + u64::from(run) {
                        let (z, x, y) = tile_id_to_zxy(id).unwrap();
                        w.add_tile_precompressed(TileCoord { z, x, y }, hash, body, 10, 2)
                            .unwrap();
                    }
                }
            }
            let stats = w.finalize(path).unwrap();
            (
                stats.total_tiles,
                stats.unique_tiles,
                stats.bytes_saved_dedup,
                stats.bytes_written,
            )
        };
        let dir = tempfile::tempdir().unwrap();
        let (one, many) = (
            dir.path().join("one.pmtiles"),
            dir.path().join("many.pmtiles"),
        );
        assert_eq!(write(&one, true), write(&many, false));
        assert_eq!(std::fs::read(&one).unwrap(), std::fs::read(&many).unwrap());
    }

    #[test]
    fn add_run_precompressed_refuses_a_run_leaving_its_zoom() {
        let mut w = StreamingPmtilesWriter::new(Compression::Gzip).unwrap();
        let tile = crate::tile::TileCoord { z: 1, x: 1, y: 0 };
        assert!(w.add_run_precompressed(tile, 0, 0, b"x", 1, 0).is_err());
        // z1 holds ids 1..=4; tile id 4 is its last, so a run of 2 leaves it.
        let (z, x, y) = tile_id_to_zxy(4).unwrap();
        let last = crate::tile::TileCoord { z, x, y };
        assert!(w.add_run_precompressed(last, 2, 0, b"x", 1, 0).is_err());
        assert!(w.add_run_precompressed(last, 1, 0, b"x", 1, 0).is_ok());
    }

    /// A run holds one entry in memory however many tiles it covers.
    #[test]
    fn a_run_is_one_directory_entry_in_the_memory_estimate() {
        use crate::tile::TileCoord;
        let mut w = StreamingPmtilesWriter::new(Compression::None).unwrap();
        let first = TileCoord { z: 14, x: 0, y: 0 };
        w.add_run_precompressed(first, 1 << 27, 0, b"x", 1, 0)
            .unwrap();
        let stats = w.stats();
        assert_eq!((stats.total_tiles, stats.directory_entries), (1 << 27, 1));
        assert_eq!(stats.estimated_memory_bytes(), 24 + 40);
    }

    /// #516: go-pmtiles' `verify` accepts a back-reference only to an
    /// *exact* previously-seen entry offset, not to any offset that merely
    /// falls within bytes already accounted for. An entry pointing into the
    /// middle of an earlier tile — offset 5 landing inside a first tile that
    /// spans bytes [0, 10) — used to pass `offsets_are_clustered` (it
    /// satisfied `offset + length <= end`) but must fail here, since no
    /// reader ever wrote an entry whose offset was exactly 5.
    #[test]
    fn offsets_are_clustered_rejects_backreference_into_tile_middle() {
        assert!(!offsets_are_clustered([(0, 10), (5, 3)]));
        // The exact start of the first tile is still a legal back-reference.
        assert!(offsets_are_clustered([(0, 10), (0, 10)]));
        // A fresh append after a legal dedup is still fine too.
        assert!(offsets_are_clustered([(0, 10), (0, 10), (10, 4)]));
    }

    /// F8 (#506 review): `set_expect_clustered(true)` pins a real ordering
    /// contract, not just documentation -- two out-of-order adds must trip
    /// the `debug_assert!` in `note_add`. Debug-only: with
    /// assertions disabled the panic never fires (see [`Self::write_archive`]'s
    /// `log::warn!` for the release-mode fallback signal instead), so this
    /// test only runs in a debug build.
    #[test]
    #[cfg(debug_assertions)]
    #[should_panic(expected = "did not continue the ascending run")]
    fn expect_clustered_panics_on_out_of_order_adds() {
        let mut writer = StreamingPmtilesWriter::new(Compression::Gzip).unwrap();
        writer.set_layer_name("test");
        writer.set_expect_clustered(true);

        // z2 tile ids: (0,0)=5, (3,3)=15 (per `tile_id`'s own doc example).
        // Adding the higher id first, then a lower one, is strictly out of
        // order.
        writer.add_tile(2, 3, 3, &[1, 2, 3]).unwrap();
        let _ = writer.add_tile(2, 0, 0, &[4, 5, 6]);
    }

    // -------------------------------------------------------------------------
    // #516 review: pass-1 carrier clobber, strict predicate, O(1) clustered
    // -------------------------------------------------------------------------

    /// The predicate must reject a back-reference that names an offset it has
    /// seen but not the whole tile stored there (#516 review, S3-3). Before
    /// this, `[(0, 10), (0, 25)]` verified as clustered: the second entry's
    /// offset was in the seen set, and nothing checked that 25 bytes from
    /// offset 0 is a different (and, at 25 > 10, out-of-bounds) blob than the
    /// 10-byte tile actually written there. The doc comment already promised
    /// "a whole prior tile"; now the code enforces it.
    #[test]
    fn offsets_are_clustered_rejects_backreference_with_mismatched_length() {
        // Same offset, longer than the tile actually stored there.
        assert!(!offsets_are_clustered([(0, 10), (0, 25)]));
        // Same offset, shorter -- a prefix of a prior tile is not a tile.
        assert!(!offsets_are_clustered([(0, 10), (10, 5), (10, 999)]));
        // An exact whole-tile back-reference, then a fresh append: still fine.
        assert!(offsets_are_clustered([(0, 10), (0, 10), (10, 4)]));
    }

    /// Ascending adds imply a clustered archive by construction, so
    /// `write_archive` reads the tracked flag instead of building the
    /// predicate's offset map -- ~2.4 GB of it at planet scale, at peak RSS
    /// (#516 review, S3-4). The derived header byte must be identical either
    /// way, which the file-side `verify_clustered` (which always runs the
    /// predicate) confirms here.
    #[test]
    fn streaming_writer_derives_clustered_from_ascending_adds() {
        let mut writer = StreamingPmtilesWriter::new(Compression::Gzip).unwrap();
        writer.set_layer_name("test");

        // Ascending tile ids: z0 (0,0)=0, z1 (0,0)=1, z1 (0,1)=2, z1 (1,1)=3.
        // The third add repeats the first's content, so the directory carries
        // a dedup back-reference to offset 0 -- the case the predicate exists
        // for, and the one the fast path must still get right.
        writer.add_tile(0, 0, 0, b"aaaa").unwrap();
        writer.add_tile(1, 0, 0, b"bbbb").unwrap();
        writer.add_tile(1, 0, 1, b"aaaa").unwrap();
        writer.add_tile(1, 1, 1, b"cccc").unwrap();
        assert!(
            writer.adds_ascending,
            "every add continued the ascending run"
        );

        let tmp = tempfile::NamedTempFile::new().unwrap();
        let path = tmp.path().to_path_buf();
        writer.finalize(&path).unwrap();

        let bytes = fs::read(&path).unwrap();
        let header = Header::from_bytes(&bytes).unwrap();
        assert!(header.clustered, "ascending adds are clustered");
        assert!(
            verify_clustered(&path).unwrap(),
            "and the predicate, re-derived from disk, must reach the same answer \
             the O(1) fast path did"
        );
    }

    /// The counterpart: an out-of-order caller clears `adds_ascending`, so the
    /// flag short-circuit cannot fire and the honest predicate decides. It
    /// must derive `false` here, not inherit an optimistic default.
    #[test]
    fn streaming_writer_out_of_order_adds_fall_back_to_the_predicate() {
        let mut writer = StreamingPmtilesWriter::new(Compression::Gzip).unwrap();
        writer.set_layer_name("test");

        // z2 (3,3)=15 added before z1 (0,0)=1: the bytes land in add order,
        // so after the tile_id sort the first entry points past the frontier.
        writer.add_tile(2, 3, 3, b"aaaa").unwrap();
        writer.add_tile(1, 0, 0, b"bbbb").unwrap();
        assert!(
            !writer.adds_ascending,
            "a descending add must clear the fast-path flag"
        );

        let tmp = tempfile::NamedTempFile::new().unwrap();
        let path = tmp.path().to_path_buf();
        writer.finalize(&path).unwrap();

        let bytes = fs::read(&path).unwrap();
        let header = Header::from_bytes(&bytes).unwrap();
        assert!(
            !header.clustered,
            "the fallback predicate must report the archive as it is"
        );
        assert!(!verify_clustered(&path).unwrap(), "and the file agrees");
    }

    // -------------------------------------------------------------------------
    // Dedup verifies bytes on a hash hit (#531)
    // -------------------------------------------------------------------------

    /// One hash, forced on every add, standing in for an xxh3-64 collision:
    /// `add_tile_precompressed` takes the hash from its caller, which is how
    /// `tylertoo merge` reaches the writer with hashes of untrusted bytes.
    const FORCED_HASH: u64 = 0x5eed_c011_1de5_0531;

    /// Drive a forced collision through a streaming writer and check that
    /// every tile reads back as its own bytes. `filler` bytes of distinct
    /// tiles sit between the first body and the colliding ones, so the first
    /// body is either still in the spool's `BufWriter` (0) or already in the
    /// file (anything above its 64 KiB capacity).
    fn assert_streaming_collision_keeps_every_body(tail: bool, filler: usize) {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("collide.pmtiles");
        let mut w = if tail {
            StreamingPmtilesWriter::with_tail_layout(&out, Compression::Gzip).unwrap()
        } else {
            StreamingPmtilesWriter::with_temp_dir(Compression::Gzip, dir.path().to_path_buf())
                .unwrap()
        };

        let body_a = vec![0xA1u8; 300];
        let body_b = vec![0xB2u8; 300]; // same length as A: a length check alone misses it
        let body_c = vec![0xC3u8; 7];
        let filler_tile = vec![0x5Fu8; 1000];
        let filler_tiles = filler.div_ceil(filler_tile.len()) as u32;

        let mut next = 0u32;
        let mut add = |w: &mut StreamingPmtilesWriter, hash: u64, body: &[u8]| {
            let (z, x, y) = tail_coord(next);
            next += 1;
            w.add_tile_precompressed(
                crate::tile::TileCoord { z, x, y },
                hash,
                body,
                body.len(),
                0,
            )
            .unwrap();
            tile_id(z, x, y)
        };

        let id_a = add(&mut w, FORCED_HASH, &body_a);
        for i in 0..filler_tiles {
            // Distinct hashes, so the filler never touches the collision.
            add(&mut w, u64::from(i) + 1, &filler_tile);
        }
        let id_b = add(&mut w, FORCED_HASH, &body_b);
        let id_c = add(&mut w, FORCED_HASH, &body_c);
        let id_a2 = add(&mut w, FORCED_HASH, &body_a);
        let id_b2 = add(&mut w, FORCED_HASH, &body_b);

        let stats = w.finalize(&out).unwrap();
        assert_eq!(
            stats.unique_tiles,
            3 + u64::from(filler_tiles),
            "A, B and C are three bodies; filler tiles are 1 body each (same \
             bytes, distinct hashes, so they never dedup)"
        );

        let bytes = fs::read(&out).unwrap();
        let tiles = read_archive_tiles(&bytes);
        assert_eq!(tiles[&id_a], body_a);
        assert_eq!(tiles[&id_b], body_b, "B must not be served A's bytes");
        assert_eq!(tiles[&id_c], body_c, "C must not be served A's bytes");
        assert_eq!(tiles[&id_a2], body_a);
        assert_eq!(tiles[&id_b2], body_b);

        // The repeats still deduplicate, each onto its own body.
        let header = Header::from_bytes(&bytes).unwrap();
        let offsets: HashMap<u64, u64> = read_all_entries(&bytes, &header)
            .unwrap()
            .iter()
            .flat_map(|e| (0..u64::from(e.run_length)).map(move |r| (e.tile_id + r, e.offset)))
            .collect();
        assert_eq!(offsets[&id_a2], offsets[&id_a], "A's repeat aliases A");
        assert_eq!(offsets[&id_b2], offsets[&id_b], "B's repeat aliases B");
        assert_ne!(offsets[&id_b], offsets[&id_a]);
    }

    #[test]
    fn streaming_dedup_verifies_a_hit_still_in_the_spool_buffer() {
        assert_streaming_collision_keeps_every_body(false, 0);
    }

    #[test]
    fn streaming_dedup_verifies_a_hit_already_flushed_to_the_spool() {
        assert_streaming_collision_keeps_every_body(false, 200 * 1024);
    }

    /// The tail layout's spool handle is write-only (`File::create`), so the
    /// verify read needs its own handle.
    #[test]
    fn tail_dedup_verifies_a_hit_still_in_the_spool_buffer() {
        assert_streaming_collision_keeps_every_body(true, 0);
    }

    #[test]
    fn tail_dedup_verifies_a_hit_already_flushed_to_the_spool() {
        assert_streaming_collision_keeps_every_body(true, 200 * 1024);
    }

    /// A body of at least the `BufWriter` capacity bypasses the buffer and
    /// goes straight to the file; the verify read must find it there.
    #[test]
    fn streaming_dedup_verifies_a_hit_on_a_body_larger_than_the_buffer() {
        let mut w = StreamingPmtilesWriter::new(Compression::Gzip).unwrap();
        let big_a = vec![0xA1u8; 100 * 1024];
        let mut big_b = big_a.clone();
        *big_b.last_mut().unwrap() = 0xB2; // differs in the last byte only
        w.add_tile_precompressed(
            crate::tile::TileCoord { z: 1, x: 0, y: 0 },
            FORCED_HASH,
            &big_a,
            big_a.len(),
            0,
        )
        .unwrap();
        w.add_tile_precompressed(
            crate::tile::TileCoord { z: 1, x: 0, y: 1 },
            FORCED_HASH,
            &big_b,
            big_b.len(),
            0,
        )
        .unwrap();
        w.add_tile_precompressed(
            crate::tile::TileCoord { z: 1, x: 1, y: 1 },
            FORCED_HASH,
            &big_a,
            big_a.len(),
            0,
        )
        .unwrap();

        let tmp = tempfile::NamedTempFile::new().unwrap();
        let stats = w.finalize(tmp.path()).unwrap();
        assert_eq!(stats.unique_tiles, 2);
        let tiles = read_archive_tiles(&fs::read(tmp.path()).unwrap());
        assert_eq!(tiles[&tile_id(1, 0, 0)], big_a);
        assert_eq!(tiles[&tile_id(1, 0, 1)], big_b);
        assert_eq!(tiles[&tile_id(1, 1, 1)], big_a);
    }

    /// Past [`MAX_COLLIDING_BODIES`] a colliding body is stored but no longer
    /// offered for dedup, so its repeat is stored again. Every tile still
    /// reads back as its own bytes.
    #[test]
    fn streaming_dedup_bounds_the_bodies_offered_under_one_hash() {
        let mut w = StreamingPmtilesWriter::new(Compression::Gzip).unwrap();
        // The first body, the bodies the collision list holds, and one more.
        let bodies: Vec<Vec<u8>> = (0..MAX_COLLIDING_BODIES + 2)
            .map(|i| vec![i as u8; 10])
            .collect();

        let mut expected = HashMap::new();
        // Every body, then every body again.
        for (i, body) in (0u32..).zip(bodies.iter().chain(&bodies)) {
            let (z, x, y) = tail_coord(i);
            w.add_tile_precompressed(
                crate::tile::TileCoord { z, x, y },
                FORCED_HASH,
                body,
                body.len(),
                0,
            )
            .unwrap();
            expected.insert(tile_id(z, x, y), body.clone());
        }

        let tmp = tempfile::NamedTempFile::new().unwrap();
        let stats = w.finalize(tmp.path()).unwrap();
        assert_eq!(
            stats.unique_tiles,
            bodies.len() as u64 + 1,
            "every repeat dedups except the one of the body past the bound"
        );
        assert_eq!(read_archive_tiles(&fs::read(tmp.path()).unwrap()), expected);
    }

    /// Two bodies that recur in turn after both left the spool's buffer. The
    /// copy kept from the last verified hit must stay tied to its offset, so
    /// a hit on the other body reads that body rather than comparing against
    /// the copy.
    #[test]
    fn streaming_dedup_alternating_repeats_of_flushed_bodies() {
        let mut w = StreamingPmtilesWriter::new(Compression::Gzip).unwrap();
        let body_a = vec![0xA1u8; 300];
        let body_d = vec![0xD4u8; 300];
        let filler_tile = vec![0x5Fu8; 1000];
        let filler_tiles = 200u32; // 200 KB, past the 64 KiB buffer

        let mut next = 0u32;
        let mut add = |w: &mut StreamingPmtilesWriter, hash: u64, body: &[u8]| {
            let (z, x, y) = tail_coord(next);
            next += 1;
            w.add_tile_precompressed(
                crate::tile::TileCoord { z, x, y },
                hash,
                body,
                body.len(),
                0,
            )
            .unwrap();
            tile_id(z, x, y)
        };

        let mut expected = HashMap::new();
        expected.insert(add(&mut w, 1, &body_a), body_a.clone());
        expected.insert(add(&mut w, 2, &body_d), body_d.clone());
        for i in 0..filler_tiles {
            expected.insert(
                add(&mut w, u64::from(i) + 100, &filler_tile),
                filler_tile.clone(),
            );
        }
        for _ in 0..3 {
            expected.insert(add(&mut w, 1, &body_a), body_a.clone());
            expected.insert(add(&mut w, 2, &body_d), body_d.clone());
        }

        let tmp = tempfile::NamedTempFile::new().unwrap();
        let stats = w.finalize(tmp.path()).unwrap();
        assert_eq!(stats.unique_tiles, 2 + u64::from(filler_tiles));
        assert_eq!(read_archive_tiles(&fs::read(tmp.path()).unwrap()), expected);
    }

    /// #452: "Failed to create output file: No such file or directory" named
    /// no file. The entry points now check the output up front, but a library
    /// caller driving the writer directly (or a directory removed mid-run)
    /// still lands here.
    #[test]
    fn creating_the_output_names_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let output = dir.path().join("gone").join("out.pmtiles");

        let mut spooled = StreamingPmtilesWriter::new(Compression::Gzip).unwrap();
        spooled.add_tile(0, 0, 0, &[0x1a, 0x00]).unwrap();
        let msg = spooled.finalize(&output).unwrap_err().to_string();
        assert!(msg.contains(&output.display().to_string()), "{msg}");
    }

    // -------------------------------------------------------------------------
    // Publication metadata (name / description / attribution)
    // -------------------------------------------------------------------------

    /// The archive's metadata JSON, read the way a client does: header
    /// offsets, then the header's declared internal codec.
    fn archive_metadata_json(bytes: &[u8]) -> String {
        let header = Header::from_bytes(bytes).expect("header must parse");
        let start = header.json_metadata_offset as usize;
        let end = start + header.json_metadata_length as usize;
        let plain = compression::decompress(&bytes[start..end], header.internal_compression)
            .expect("metadata must decompress");
        String::from_utf8(plain).expect("metadata must be UTF-8")
    }

    /// Fixed tiles + structural setters shared by the publication tests.
    const PUB_TILES: [(u8, u32, u32, &[u8], usize); 3] = [
        (0, 0, 0, &[0x1a, 0x05, b'h', b'e', b'l', b'l', b'o'], 2),
        (1, 0, 0, &[0x1a, 0x03, b'a', b'b', b'c'], 1),
        (1, 1, 1, &[0x1a, 0x03, b'x', b'y', b'z'], 1),
    ];

    fn pub_fields() -> HashMap<String, String> {
        HashMap::from([("name".to_string(), "String".to_string())])
    }

    fn fill_streaming(w: &mut StreamingPmtilesWriter) {
        w.set_layer_name("parks");
        w.set_fields(pub_fields());
        w.set_bounds(&TileBounds::new(-10.0, -5.0, 10.0, 5.0));
        for (z, x, y, data, n) in PUB_TILES {
            w.add_tile_with_count(z, x, y, data, n).unwrap();
        }
    }

    fn streaming_fixture() -> StreamingPmtilesWriter {
        let mut w = StreamingPmtilesWriter::new(Compression::Gzip).unwrap();
        fill_streaming(&mut w);
        w
    }

    /// The metadata the writer emitted before publication metadata
    /// existed. Pinned verbatim: comparing the two modified writers with
    /// each other could not show that either preserved the old output.
    const PRE_PUBLICATION_METADATA: &str = concat!(
        r#"{"vector_layers":[{"id":"parks","minzoom":0,"maxzoom":1,"#,
        r#""fields":{"name":"String"}}],"#,
        r#""tilestats":{"layerCount":1,"layers":[{"layer":"parks","count":4,"attributeCount":1}]},"#,
        r#""format":"pbf","generator":"tylertoo"}"#
    );

    #[test]
    fn default_metadata_is_unchanged_from_pre_publication_output() {
        let dir = tempfile::tempdir().unwrap();
        let streaming = dir.path().join("streaming.pmtiles");
        streaming_fixture().finalize(&streaming).unwrap();
        let s = fs::read(&streaming).unwrap();
        assert_eq!(archive_metadata_json(&s), PRE_PUBLICATION_METADATA);
    }

    /// Layer and field names come from the user (`--layer-name`, the input
    /// file stem, Parquet column names), so quotes, backslashes and control
    /// characters in them must stay valid JSON.
    #[test]
    fn hostile_layer_and_field_names_stay_valid_json() {
        let hostile_field = "a \"quoted\" \\ name\n";
        let hostile_layer = "parks \"2026\" \\ v1";
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("out.pmtiles");
        let mut w = StreamingPmtilesWriter::new(Compression::Gzip).unwrap();
        w.set_layer_name(hostile_layer);
        w.set_fields(HashMap::from([(
            hostile_field.to_string(),
            "String".to_string(),
        )]));
        for (z, x, y, data, n) in PUB_TILES {
            w.add_tile_with_count(z, x, y, data, n).unwrap();
        }
        w.finalize(&path).unwrap();

        let map = metadata_object(&fs::read(&path).unwrap());
        let layer = &map["vector_layers"][0];
        assert_eq!(layer["id"], hostile_layer);
        assert_eq!(layer["fields"][hostile_field], "String");
        assert_eq!(map["tilestats"]["layers"][0]["layer"], hostile_layer);
    }

    fn metadata_object(bytes: &[u8]) -> serde_json::Map<String, serde_json::Value> {
        serde_json::from_str(&archive_metadata_json(bytes))
            .expect("archive metadata must be a JSON object")
    }

    fn all_publication() -> TilesetMetadata {
        TilesetMetadata::new()
            .with_name("Park Tiles 4")
            .with_description("National park boundaries")
            .with_attribution(crate::pmtiles_metadata::tests::HOSTILE)
    }

    /// The publication keys hold exactly `meta`, and every other key is what
    /// the pre-publication writer produced.
    fn assert_publication(bytes: &[u8], meta: &TilesetMetadata) {
        let mut map = metadata_object(bytes);
        for (key, want) in [
            ("name", &meta.name),
            ("description", &meta.description),
            ("attribution", &meta.attribution),
        ] {
            let got = map.remove(key);
            assert_eq!(
                got.as_ref()
                    .map(|v| v.as_str().expect("publication values are strings")),
                want.as_deref(),
                "{key}"
            );
        }
        let structural: serde_json::Value = serde_json::from_str(PRE_PUBLICATION_METADATA).unwrap();
        assert_eq!(serde_json::Value::Object(map), structural);
    }

    #[test]
    fn streaming_writer_writes_publication_metadata() {
        let dir = tempfile::tempdir().unwrap();
        let streaming = dir.path().join("s.pmtiles");
        let mut s = streaming_fixture();
        s.set_metadata(all_publication());
        s.finalize(&streaming).unwrap();
        let s_bytes = fs::read(&streaming).unwrap();
        assert_publication(&s_bytes, &all_publication());
        // Appended after the structural keys, in the documented order.
        let json = archive_metadata_json(&s_bytes);
        assert!(
            json.starts_with(PRE_PUBLICATION_METADATA.trim_end_matches('}')),
            "{json}"
        );
        // Tile payloads are untouched.
        let path_default = dir.path().join("default.pmtiles");
        streaming_fixture().finalize(&path_default).unwrap();
        assert_eq!(
            read_archive_tiles(&s_bytes),
            read_archive_tiles(&fs::read(&path_default).unwrap())
        );
    }

    #[test]
    fn publication_metadata_round_trips_every_internal_codec() {
        let dir = tempfile::tempdir().unwrap();
        for codec in [
            Compression::None,
            Compression::Gzip,
            Compression::Brotli,
            Compression::Zstd,
        ] {
            let path = dir.path().join(format!("{codec:?}.pmtiles"));
            let mut w = StreamingPmtilesWriter::new(codec).unwrap();
            w.set_metadata(all_publication());
            w.add_tile(0, 0, 0, &[0x1a, 0x00]).unwrap();
            w.finalize(&path).unwrap();
            let map = metadata_object(&fs::read(&path).unwrap());
            assert_eq!(
                map["attribution"],
                crate::pmtiles_metadata::tests::HOSTILE,
                "{codec:?}"
            );
        }
    }

    #[test]
    fn explicit_empty_publication_values_are_written() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("out.pmtiles");
        let empty = TilesetMetadata::new()
            .with_name("")
            .with_description("")
            .with_attribution("");
        let mut w = streaming_fixture();
        w.set_metadata(empty.clone());
        w.finalize(&path).unwrap();
        assert_publication(&fs::read(&path).unwrap(), &empty);
    }

    #[test]
    fn publication_metadata_survives_structural_setters_and_is_replaced_whole() {
        let dir = tempfile::tempdir().unwrap();
        let sp = dir.path().join("s.pmtiles");
        let second = TilesetMetadata::new().with_description("second");

        let mut s = StreamingPmtilesWriter::new(Compression::Gzip).unwrap();
        s.set_metadata(all_publication());
        s.set_metadata(second.clone());
        // Structural setters after the metadata must not erase it.
        fill_streaming(&mut s);
        s.finalize(&sp).unwrap();
        assert_publication(&fs::read(&sp).unwrap(), &second);
    }

    #[test]
    fn checkpoints_carry_publication_metadata_in_both_layouts() {
        let dir = tempfile::tempdir().unwrap();
        let mut finals = Vec::new();
        for (label, tail, checkpoints) in [
            ("packed", false, false),
            ("packed-ckpt", false, true),
            ("tail", true, false),
            ("tail-ckpt", true, true),
        ] {
            let out = dir.path().join(format!("{label}.pmtiles"));
            let mut w = if tail {
                StreamingPmtilesWriter::with_tail_layout(&out, Compression::Gzip).unwrap()
            } else {
                StreamingPmtilesWriter::new(Compression::Gzip).unwrap()
            };
            w.set_metadata(all_publication());
            w.set_layer_name("parks");
            for i in 0..12u32 {
                let (z, x, y) = tail_coord(i);
                w.add_tile(z, x, y, &tail_payload(i)).unwrap();
                if checkpoints && i % 4 == 3 {
                    w.checkpoint(&out).unwrap();
                    let ckpt = fs::read(w.salvage_path().unwrap_or(&out)).unwrap();
                    let map = metadata_object(&ckpt);
                    assert_eq!(map["name"], "Park Tiles 4", "{label} checkpoint {i}");
                    assert_eq!(
                        map["attribution"],
                        crate::pmtiles_metadata::tests::HOSTILE,
                        "{label} checkpoint {i}"
                    );
                }
            }
            w.finalize(&out).unwrap();
            finals.push((label, fs::read(&out).unwrap()));
        }
        let (_, packed) = &finals[0];
        for (label, bytes) in &finals {
            assert_eq!(
                archive_metadata_json(bytes),
                archive_metadata_json(packed),
                "{label} metadata"
            );
        }
        assert_eq!(
            finals[0].1, finals[1].1,
            "packed checkpoints change nothing"
        );
        assert_eq!(finals[2].1, finals[3].1, "tail checkpoints change nothing");
    }

    /// #803: a checkpoint is salvage, not a finished variable-depth archive
    /// (its deeper branches may be missing), so only `finalize` writes the
    /// marker, in both layouts.
    #[test]
    fn only_finalize_marks_variable_depth() {
        let dir = tempfile::tempdir().unwrap();
        for tail in [false, true] {
            let out = dir.path().join(format!("vd-{tail}.pmtiles"));
            let mut w = if tail {
                StreamingPmtilesWriter::with_tail_layout(&out, Compression::Gzip).unwrap()
            } else {
                StreamingPmtilesWriter::new(Compression::Gzip).unwrap()
            };
            w.set_variable_depth(3);
            let (z, x, y) = tail_coord(0);
            w.add_tile(z, x, y, &tail_payload(0)).unwrap();
            w.checkpoint(&out).unwrap();
            let ckpt = fs::read(w.salvage_path().unwrap_or(&out)).unwrap();
            assert!(
                metadata_object(&ckpt).get(VARIABLE_DEPTH_KEY).is_none(),
                "tail {tail}: a checkpoint carries the marker"
            );
            w.finalize(&out).unwrap();
            let done = fs::read(&out).unwrap();
            assert!(
                metadata_object(&done).get(VARIABLE_DEPTH_KEY).is_some(),
                "tail {tail}"
            );
        }
    }

    #[test]
    fn zero_tile_archives_keep_publication_metadata() {
        let dir = tempfile::tempdir().unwrap();
        let sp = dir.path().join("s.pmtiles");
        let mut s = StreamingPmtilesWriter::new(Compression::Gzip).unwrap();
        s.set_metadata(all_publication());
        s.finalize(&sp).unwrap();
        let map = metadata_object(&fs::read(&sp).unwrap());
        assert_eq!(map["description"], "National park boundaries");
        assert_eq!(map["attribution"], crate::pmtiles_metadata::tests::HOSTILE);
    }

    #[test]
    fn metadata_encoding_enforces_the_reader_cap() {
        // Uncompressed, the stored section is the raw JSON: exactly the cap
        // is what the capped reader still accepts.
        let at_cap = "x".repeat(64);
        assert_eq!(
            encode_metadata_capped(&at_cap, Compression::None, 64).unwrap(),
            at_cap.as_bytes()
        );
        let err = encode_metadata_capped(&"x".repeat(65), Compression::None, 64).unwrap_err();
        assert!(err.to_string().contains("65"), "{err}");
        // Raw JSON within the cap whose gzip framing pushes the stored
        // section over it.
        let tiny = r#"{"a":"q8#Lz"}"#;
        let gz = compression::compress(tiny.as_bytes(), Compression::Gzip).unwrap();
        assert!(gz.len() > tiny.len());
        let cap = gz.len() as u64 - 1;
        assert!(tiny.len() as u64 <= cap);
        let err = encode_metadata_capped(tiny, Compression::Gzip, cap).unwrap_err();
        assert!(err.to_string().contains("stored"), "{err}");
    }

    /// One more byte of escaped attribution than the metadata cap allows,
    /// counting the quotes the escaping adds.
    fn oversized_publication() -> TilesetMetadata {
        TilesetMetadata::new().with_attribution("\"".repeat(MAX_INTERNAL_BYTES as usize / 2))
    }

    #[test]
    fn rejected_metadata_leaves_streaming_destination_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let existing = dir.path().join("existing.pmtiles");
        fs::write(&existing, b"previous archive").unwrap();
        let mut w = streaming_fixture();
        w.set_metadata(oversized_publication());
        assert!(w.checkpoint(&existing).is_err());
        assert!(w.finalize(&existing).is_err());
        assert_eq!(fs::read(&existing).unwrap(), b"previous archive");
    }
}
