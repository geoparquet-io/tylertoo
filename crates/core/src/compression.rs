//! Compression support for PMTiles v3.
//!
//! PMTiles supports multiple compression algorithms:
//! - None (1): No compression
//! - Gzip (2): zlib/gzip compression (default)
//! - Brotli (3): Brotli compression (good for web)
//! - Zstd (4): Zstandard compression (fast, high ratio)
//!
//! This module provides a unified interface for compressing tile and directory data.

use std::io::{self, Write};

pub(crate) mod tile_gzip;
pub(crate) use tile_gzip::TileGzipCache;

/// Compression algorithm for PMTiles.
///
/// Values match the PMTiles v3 spec:
/// - 0: Unknown
/// - 1: None
/// - 2: Gzip
/// - 3: Brotli
/// - 4: Zstd
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(u8)]
#[non_exhaustive]
pub enum Compression {
    Unknown = 0,
    None = 1,
    #[default]
    Gzip = 2,
    Brotli = 3,
    Zstd = 4,
}

impl Compression {
    /// Parse compression from string (case-insensitive).
    ///
    /// Valid values: "none", "gzip", "brotli", "zstd"
    pub fn parse(s: &str) -> Option<Self> {
        match s.to_lowercase().as_str() {
            "none" => Some(Compression::None),
            "gzip" => Some(Compression::Gzip),
            "brotli" => Some(Compression::Brotli),
            "zstd" => Some(Compression::Zstd),
            _ => Option::None,
        }
    }

    /// Get the PMTiles byte code for this compression type.
    #[doc(hidden)]
    pub fn code(&self) -> u8 {
        *self as u8
    }

    /// Parse a PMTiles spec byte code back into a compression type.
    ///
    /// Inverse of [`Compression::code`]. Returns `None` for codes outside the
    /// PMTiles v3 spec (0-4).
    #[doc(hidden)]
    pub fn from_code(code: u8) -> Option<Self> {
        match code {
            0 => Some(Compression::Unknown),
            1 => Some(Compression::None),
            2 => Some(Compression::Gzip),
            3 => Some(Compression::Brotli),
            4 => Some(Compression::Zstd),
            _ => Option::None,
        }
    }

    /// Get a human-readable name for this compression type.
    pub fn name(&self) -> &'static str {
        match self {
            Compression::Unknown => "unknown",
            Compression::None => "none",
            Compression::Gzip => "gzip",
            Compression::Brotli => "brotli",
            Compression::Zstd => "zstd",
        }
    }
}

impl std::str::FromStr for Compression {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s).ok_or_else(|| format!("unknown compression {s:?}"))
    }
}

/// Ceiling for decompressing one PMTiles *internal* section: a root or leaf
/// directory, or the JSON metadata (#417).
///
/// Directories are sized for the 16 KiB initial range request — the writer
/// caps the compressed root at `MAX_ROOT_DIR_BYTES` (16257 bytes) and
/// partitions the rest into leaves of a few thousand entries, each entry
/// about 30 bytes of varints once decompressed. 16 MiB is therefore ~550k
/// entries in a realistically packed directory: orders of magnitude past any
/// directory (or TileJSON metadata blob) a real archive carries, while
/// keeping a decompression bomb to a bounded allocation.
///
/// The *worst case* is denser than that: `decode_directory` only requires
/// four varint bytes per entry, so 16 MiB of hostile directory body admits
/// about 4.19M entries — and it sizes a `Vec::with_capacity` from the
/// declared count, a transient ~134 MB of `DirEntry` before a single column
/// is read. That is the number the directory-walk budgets in `decode` and
/// `pyramid` are sized against; this constant only bounds the *bytes* handed
/// to the parser.
pub const MAX_INTERNAL_BYTES: u64 = 16 * 1024 * 1024;

/// Ceiling for decompressing one tile body (#417), and the default ceiling
/// [`decompress`] applies.
///
/// Our exporter caps the compressed tile at `DEFAULT_COMPRESSED_TILE_SIZE_LIMIT`
/// (500 KiB, tippecanoe's default bar) and the raw tile at
/// `DEFAULT_TILE_SIZE_LIMIT` (2 MiB). A foreign archive may have been written
/// with those caps disabled, so 64 MiB still leaves 32x headroom over the raw
/// one.
///
/// It is deliberately far below "as much as a tile could conceivably be":
/// the decompressed bytes are not the peak. `prost` decodes the tile into
/// `Tile`, and a body that is nothing but packed varint geometry expands
/// roughly 4-5x into the `Vec<u32>` command streams it parses to — so the
/// ceiling on decompression is really a ceiling on a few hundred MB of
/// protobuf state. At 500 MiB the same archive reached ~2.5 GB.
pub const MAX_TILE_BYTES: u64 = 64 * 1024 * 1024;

/// One direction of the codec: the three per-algorithm entry points, the
/// uncompressed passthrough, and the verb used in the `Unknown` error
/// message.
///
/// `compress` and `decompress` are mirror images. Writing the match arms twice
/// meant every new algorithm had to be added in two places, so the dispatch
/// lives here once and each public function supplies its own table. `A` is the
/// extra argument a direction needs: nothing for compression, the output
/// ceiling for decompression.
struct Codec<A> {
    verb: &'static str,
    none: fn(&[u8], A) -> io::Result<Vec<u8>>,
    gzip: fn(&[u8], A) -> io::Result<Vec<u8>>,
    brotli: fn(&[u8], A) -> io::Result<Vec<u8>>,
    zstd: fn(&[u8], A) -> io::Result<Vec<u8>>,
}

const COMPRESS: &Codec<()> = &Codec {
    verb: "compress",
    none: |data, ()| Ok(data.to_vec()),
    gzip: compress_gzip,
    brotli: compress_brotli,
    zstd: compress_zstd,
};

const DECOMPRESS: &Codec<u64> = &Codec {
    verb: "decompress",
    none: copy_capped,
    gzip: decompress_gzip,
    brotli: decompress_brotli,
    zstd: decompress_zstd,
};

fn dispatch<A>(
    data: &[u8],
    compression: Compression,
    arg: A,
    codec: &Codec<A>,
) -> io::Result<Vec<u8>> {
    match compression {
        Compression::Unknown => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("Cannot {} with unknown compression type", codec.verb),
        )),
        Compression::None => (codec.none)(data, arg),
        Compression::Gzip => (codec.gzip)(data, arg),
        Compression::Brotli => (codec.brotli)(data, arg),
        Compression::Zstd => (codec.zstd)(data, arg),
    }
}

/// Compress data using the specified algorithm.
///
/// # Arguments
/// * `data` - Uncompressed input data
/// * `compression` - Compression algorithm to use
///
/// # Returns
/// Compressed data, or original data if compression is None.
///
/// # Errors
///
/// Returns an error for [`Compression::Unknown`], or if the encoder fails.
pub fn compress(data: &[u8], compression: Compression) -> io::Result<Vec<u8>> {
    dispatch(data, compression, (), COMPRESS)
}

/// Decompress data using the specified algorithm, bounded by
/// [`MAX_TILE_BYTES`].
///
/// Inverse of [`compress`]: the read side of the PMTiles pipeline (issue
/// #112) uses this for directories, JSON metadata, and tile data, honoring
/// the compression codes declared in the archive header.
///
/// **Behavior change (#417):** this used to decompress without limit. Every
/// input is archive-controlled, so a KB-sized bomb could become tens of
/// gigabytes of resident memory. It now refuses to hand back more than
/// [`MAX_TILE_BYTES`] — the largest single payload any PMTiles section
/// legitimately holds. The signature is unchanged; a caller that was
/// decompressing a payload larger than that now gets an error instead of the
/// bytes. Use [`decompress_capped`] to name a different (normally tighter)
/// ceiling.
///
/// # Arguments
/// * `data` - Compressed input data
/// * `compression` - Compression algorithm the data was compressed with
///
/// # Returns
/// Decompressed data, or a copy of the input if compression is None.
///
/// # Errors
///
/// Returns an error for [`Compression::Unknown`], if the data does not decode,
/// or if the output would exceed [`MAX_TILE_BYTES`].
pub fn decompress(data: &[u8], compression: Compression) -> io::Result<Vec<u8>> {
    decompress_capped(data, compression, MAX_TILE_BYTES)
}

/// Decompress data using the specified algorithm, refusing to hold more than
/// `max_out` bytes (#417).
///
/// The explicit-ceiling form of [`decompress`], and what the readers call:
/// `max_out` is the exact number of decompressed bytes the caller is willing
/// to hold — [`MAX_INTERNAL_BYTES`] for a directory or the JSON metadata,
/// [`MAX_TILE_BYTES`] for a tile body. Output *of exactly* `max_out` bytes is
/// returned; one byte more is an error, and nothing is silently truncated.
///
/// # Arguments
/// * `data` - Compressed input data
/// * `compression` - Compression algorithm the data was compressed with
/// * `max_out` - Largest decompressed size accepted, in bytes
///
/// # Returns
/// Decompressed data, or a copy of the input if compression is None.
///
/// # Errors
///
/// Returns an error for [`Compression::Unknown`], if the data does not decode,
/// or if the output would exceed `max_out` bytes.
pub fn decompress_capped(
    data: &[u8],
    compression: Compression,
    max_out: u64,
) -> io::Result<Vec<u8>> {
    dispatch(data, compression, max_out, DECOMPRESS)
}

/// Copy the input through, the decompression side's `None` arm: the ceiling
/// applies to stored tiles too, so one code path decides how much a caller
/// may be handed.
fn copy_capped(data: &[u8], max_out: u64) -> io::Result<Vec<u8>> {
    if data.len() as u64 > max_out {
        return Err(too_big("stored", max_out));
    }
    Ok(data.to_vec())
}

/// Read a decompressor to its end, refusing to hold more than `max_out`
/// bytes.
///
/// `take(max_out + 1)` is what makes the check exact rather than truncating:
/// the extra byte is the evidence that the stream had more to give, and the
/// allocation stays bounded whatever the stream claims.
fn read_capped(reader: impl io::Read, max_out: u64, what: &'static str) -> io::Result<Vec<u8>> {
    use std::io::Read;
    let mut out = Vec::new();
    reader
        .take(max_out.saturating_add(1))
        .read_to_end(&mut out)?;
    if out.len() as u64 > max_out {
        return Err(too_big(what, max_out));
    }
    Ok(out)
}

fn too_big(what: &str, max_out: u64) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("{what} output exceeds the {max_out}-byte decompression ceiling"),
    )
}

/// Decompress gzip data, bounded by `max_out`.
fn decompress_gzip(data: &[u8], max_out: u64) -> io::Result<Vec<u8>> {
    read_capped(flate2::read::GzDecoder::new(data), max_out, "gzip")
}

/// Decompress brotli data, bounded by `max_out`.
fn decompress_brotli(data: &[u8], max_out: u64) -> io::Result<Vec<u8>> {
    read_capped(brotli::Decompressor::new(data, 4096), max_out, "brotli")
}

/// Decompress zstd data, bounded by `max_out`.
///
/// Streamed rather than `zstd::decode_all`, which sizes its buffer from the
/// frame's own content-size field and so cannot be bounded.
fn decompress_zstd(data: &[u8], max_out: u64) -> io::Result<Vec<u8>> {
    read_capped(zstd::stream::read::Decoder::new(data)?, max_out, "zstd")
}

/// The most scratch bytes a thread keeps in [`compress_gzip`] between tiles.
const MAX_GZIP_SCRATCH: usize = 1 << 20;

/// Compress data with gzip: libdeflate at level 6. Its output is plain
/// gzip (RFC 1952) like zlib's, 0.5-1.8% smaller per archive than zlib-rs at
/// the same level, in less CPU. A tile is compressed whole, which is the
/// case libdeflate is built for; decompression stays on flate2.
fn compress_gzip(data: &[u8], _: ()) -> io::Result<Vec<u8>> {
    #[cfg(test)]
    gzip_counter::note();
    use libdeflater::{CompressionLvl, Compressor};
    use std::cell::RefCell;

    thread_local! {
        static SCRATCH: RefCell<(Compressor, Vec<u8>)> = RefCell::new((
            Compressor::new(CompressionLvl::new(6).expect("6 is a libdeflate level")),
            Vec::new(),
        ));
    }
    SCRATCH.with_borrow_mut(|(compressor, scratch)| {
        let bound = compressor.gzip_compress_bound(data.len());
        if scratch.len() < bound {
            *scratch = vec![0; bound];
        }
        let len = compressor
            .gzip_compress(data, scratch)
            .map_err(io::Error::other)?;
        // A copy of the exact size, because callers keep compressed tiles in
        // memory, and shrinking a worst-case buffer can leave it in place.
        let out = scratch[..len].to_vec();
        if bound > MAX_GZIP_SCRATCH {
            *scratch = Vec::new();
        }
        Ok(out)
    })
}

/// An upper bound on [`compress`]'s gzip output for `raw_len` input bytes,
/// without compressing: libdeflate's own worst case (stored blocks, at most
/// 5 bytes per block of at least 5000 bytes, plus the 18-byte gzip frame) is
/// at most `raw_len / 1000 + 23`, below this for every length.
pub(crate) fn gzip_size_bound(raw_len: usize) -> usize {
    raw_len + raw_len / 512 + 64
}

/// Compress data with brotli.
fn compress_brotli(data: &[u8], _: ()) -> io::Result<Vec<u8>> {
    use brotli::enc::BrotliEncoderParams;
    use brotli::CompressorWriter;

    // Use quality level 4 - good balance of speed and compression
    // (tippecanoe uses quality 9, but we default to something faster)
    let params = BrotliEncoderParams {
        quality: 4,
        ..Default::default()
    };

    let mut output = Vec::new();
    {
        let mut writer = CompressorWriter::with_params(&mut output, 4096, &params);
        writer.write_all(data)?;
    }
    Ok(output)
}

/// Compress data with zstd.
fn compress_zstd(data: &[u8], _: ()) -> io::Result<Vec<u8>> {
    // Use compression level 3 (default) - good balance of speed and ratio
    zstd::encode_all(data, 3)
}

#[cfg(test)]
#[path = "compression/gzip_counter.rs"]
pub(crate) mod gzip_counter;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gzip_size_bound_covers_libdeflates_worst_case() {
        use libdeflater::{CompressionLvl, Compressor};
        let mut compressor = Compressor::new(CompressionLvl::new(6).unwrap());
        // libdeflate's bound is its documented worst case for any input.
        let lengths = (0..=64 << 20)
            .step_by(4999)
            .chain([1, 4999, 5000, 5001, 64 << 20]);
        for len in lengths {
            assert!(
                compressor.gzip_compress_bound(len) <= gzip_size_bound(len),
                "{len}"
            );
        }
        // And on real incompressible input, around and past the default caps.
        let mut state = 0x9e37_79b9_7f4a_7c15_u64;
        for len in [0, 1, 4999, 5001, 512 << 10, (2 << 20) + 1, 8 << 20] {
            let noise: Vec<u8> = (0..len)
                .map(|_| {
                    state ^= state << 13;
                    state ^= state >> 7;
                    state ^= state << 17;
                    state as u8
                })
                .collect();
            let gzip = compress(&noise, Compression::Gzip).unwrap();
            assert!(gzip.len() <= gzip_size_bound(len), "{len}: {}", gzip.len());
        }
    }

    // -------------------------------------------------------------------------
    // Compression Enum Tests
    // -------------------------------------------------------------------------

    #[test]
    fn test_compression_codes_match_pmtiles_spec() {
        // PMTiles v3 spec defines these exact byte values
        assert_eq!(Compression::Unknown.code(), 0);
        assert_eq!(Compression::None.code(), 1);
        assert_eq!(Compression::Gzip.code(), 2);
        assert_eq!(Compression::Brotli.code(), 3);
        assert_eq!(Compression::Zstd.code(), 4);
    }

    #[test]
    fn test_compression_default_is_gzip() {
        // Gzip is the default for maximum compatibility:
        // - Universally supported by all PMTiles viewers
        // - Works in pmtiles.io without issues
        // - Use --compression zstd for better performance when supported
        assert_eq!(Compression::default(), Compression::Gzip);
    }

    #[test]
    fn test_compression_from_str() {
        assert_eq!(Compression::parse("none"), Some(Compression::None));
        assert_eq!(Compression::parse("gzip"), Some(Compression::Gzip));
        assert_eq!(Compression::parse("brotli"), Some(Compression::Brotli));
        assert_eq!(Compression::parse("zstd"), Some(Compression::Zstd));
        assert_eq!(Compression::parse("GZIP"), Some(Compression::Gzip)); // case insensitive
        assert_eq!(Compression::parse("invalid"), Option::None);
        assert_eq!("GZIP".parse::<Compression>().unwrap(), Compression::Gzip);
        assert!("invalid".parse::<Compression>().is_err());
    }

    #[test]
    fn test_compression_names() {
        assert_eq!(Compression::None.name(), "none");
        assert_eq!(Compression::Gzip.name(), "gzip");
        assert_eq!(Compression::Brotli.name(), "brotli");
        assert_eq!(Compression::Zstd.name(), "zstd");
    }

    // -------------------------------------------------------------------------
    // Compression Function Tests
    // -------------------------------------------------------------------------

    #[test]
    fn test_compress_none_returns_original() {
        let data = b"Hello, PMTiles!";
        let compressed = compress(data, Compression::None).unwrap();
        assert_eq!(compressed, data);
    }

    #[test]
    fn test_compress_unknown_returns_error() {
        let data = b"Hello, PMTiles!";
        let result = compress(data, Compression::Unknown);
        assert!(result.is_err());
    }

    #[test]
    fn test_compress_gzip_produces_smaller_output() {
        // Use a compressible pattern
        let data = "Hello, PMTiles! ".repeat(100);
        let compressed = compress(data.as_bytes(), Compression::Gzip).unwrap();
        assert!(
            compressed.len() < data.len(),
            "Gzip should compress repetitive data: {} < {}",
            compressed.len(),
            data.len()
        );
    }

    #[test]
    fn test_compress_brotli_produces_smaller_output() {
        let data = "Hello, PMTiles! ".repeat(100);
        let compressed = compress(data.as_bytes(), Compression::Brotli).unwrap();
        assert!(
            compressed.len() < data.len(),
            "Brotli should compress repetitive data: {} < {}",
            compressed.len(),
            data.len()
        );
    }

    #[test]
    fn test_compress_zstd_produces_smaller_output() {
        let data = "Hello, PMTiles! ".repeat(100);
        let compressed = compress(data.as_bytes(), Compression::Zstd).unwrap();
        assert!(
            compressed.len() < data.len(),
            "Zstd should compress repetitive data: {} < {}",
            compressed.len(),
            data.len()
        );
    }

    // -------------------------------------------------------------------------
    // Decompression Roundtrip Tests
    // -------------------------------------------------------------------------

    /// The kept compressor and scratch leave nothing of one tile in the next,
    /// also across a tile too large for the scratch to be kept.
    #[test]
    fn gzip_scratch_changes_no_tile() {
        use libdeflater::{CompressionLvl, Compressor};
        for len in [70_000, 0, 3 * MAX_GZIP_SCRATCH, 1, 5_000] {
            let tile: Vec<u8> = (0..len).map(|i: usize| (i * i / 7) as u8).collect();
            let mut fresh = Compressor::new(CompressionLvl::new(6).unwrap());
            let mut expected = vec![0; fresh.gzip_compress_bound(len)];
            let n = fresh.gzip_compress(&tile, &mut expected).unwrap();
            let gzip = compress(&tile, Compression::Gzip).unwrap();
            assert!(gzip == expected[..n], "{len} bytes");
            assert_eq!(gzip.capacity(), n);
        }
    }

    #[test]
    fn test_gzip_roundtrip() {
        use flate2::read::GzDecoder;
        use std::io::Read;

        let original = b"Hello, PMTiles! This is test data for compression roundtrip.";
        let compressed = compress(original, Compression::Gzip).unwrap();

        let mut decoder = GzDecoder::new(&compressed[..]);
        let mut decompressed = Vec::new();
        decoder.read_to_end(&mut decompressed).unwrap();

        assert_eq!(decompressed, original);
    }

    /// Tile gzip is plain gzip (RFC 1952) that flate2 reads back to the
    /// same bytes, and smaller than zlib's level 6 on a tile with the
    /// shape real layers have: delta-coded lines with repeated tags.
    #[test]
    fn tile_gzip_is_plain_gzip_and_beats_zlib_level_6() {
        use crate::mvt::{LayerBuilder, PropertyValue, TileBuilder};
        use crate::tile::TileBounds;
        use flate2::write::GzEncoder;
        use prost::Message;
        use std::io::Read;

        const KINDS: &[&str] = &["residential", "primary", "service", "track"];
        let bounds = TileBounds::new(0.0, 0.0, 1.0, 1.0);
        let diagnostics = crate::diagnostics::Diagnostics::default();
        let mut layer = LayerBuilder::new("roads");
        let mut seed = 7u64;
        let mut next = || {
            seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
            (seed >> 33) as f64 / f64::from(1u32 << 31)
        };
        for i in 0..2_000u64 {
            // A road: a short random walk of small steps.
            let (mut x, mut y) = (next(), next());
            let line: Vec<(f64, f64)> = (0..12)
                .map(|_| {
                    (x, y) = (x + 0.002 * (next() - 0.5), y + 0.002 * (next() - 0.5));
                    (x, y)
                })
                .collect();
            let props = vec![
                ("id".to_owned(), PropertyValue::UInt(i)),
                (
                    "class".to_owned(),
                    PropertyValue::String(KINDS[i as usize % KINDS.len()].into()),
                ),
            ];
            let geometry = geo::Geometry::LineString(line.into());
            layer.add_feature(Some(i), &geometry, &props, &bounds, &diagnostics);
        }
        let mut tile = TileBuilder::new();
        tile.add_layer(layer.build());
        let tile = tile.build().encode_to_vec();

        let gzip = compress(&tile, Compression::Gzip).unwrap();
        assert_eq!(gzip[..3], [0x1f, 0x8b, 8], "gzip magic and deflate method");
        let mut decoded = Vec::new();
        flate2::read::GzDecoder::new(gzip.as_slice())
            .read_to_end(&mut decoded)
            .unwrap();
        assert_eq!(decoded, tile);

        let mut zlib = GzEncoder::new(Vec::new(), flate2::Compression::new(6));
        zlib.write_all(&tile).unwrap();
        let zlib = zlib.finish().unwrap();
        assert!(
            gzip.len() < zlib.len(),
            "{} bytes, zlib level 6 {}",
            gzip.len(),
            zlib.len()
        );
    }

    #[test]
    fn test_brotli_roundtrip() {
        use brotli::Decompressor;
        use std::io::Read;

        let original = b"Hello, PMTiles! This is test data for compression roundtrip.";
        let compressed = compress(original, Compression::Brotli).unwrap();

        let mut decompressor = Decompressor::new(&compressed[..], 4096);
        let mut decompressed = Vec::new();
        decompressor.read_to_end(&mut decompressed).unwrap();

        assert_eq!(decompressed, original);
    }

    #[test]
    fn test_zstd_roundtrip() {
        let original = b"Hello, PMTiles! This is test data for compression roundtrip.";
        let compressed = compress(original, Compression::Zstd).unwrap();

        let decompressed = zstd::decode_all(&compressed[..]).unwrap();

        assert_eq!(decompressed, original);
    }

    // -------------------------------------------------------------------------
    // Edge Cases
    // -------------------------------------------------------------------------

    #[test]
    fn test_compress_empty_data() {
        // All compression types should handle empty input
        for compression in [
            Compression::None,
            Compression::Gzip,
            Compression::Brotli,
            Compression::Zstd,
        ] {
            let result = compress(&[], compression);
            assert!(
                result.is_ok(),
                "{} should handle empty data",
                compression.name()
            );
        }
    }

    #[test]
    fn test_compress_large_data() {
        // Simulate a large tile (~1MB of data)
        let data = vec![0x42u8; 1_000_000];

        for compression in [Compression::Gzip, Compression::Brotli, Compression::Zstd] {
            let result = compress(&data, compression);
            assert!(
                result.is_ok(),
                "{} should handle large data",
                compression.name()
            );

            let compressed = result.unwrap();
            // Highly repetitive data should compress very well
            assert!(
                compressed.len() < data.len() / 10,
                "{} should achieve >10x compression on uniform data",
                compression.name()
            );
        }
    }

    // -------------------------------------------------------------------------
    // Decompression (read side, issue #112)
    // -------------------------------------------------------------------------

    #[test]
    fn test_from_code_inverts_code() {
        for compression in [
            Compression::Unknown,
            Compression::None,
            Compression::Gzip,
            Compression::Brotli,
            Compression::Zstd,
        ] {
            assert_eq!(
                Compression::from_code(compression.code()),
                Some(compression)
            );
        }
        assert_eq!(Compression::from_code(5), None);
        assert_eq!(Compression::from_code(255), None);
    }

    #[test]
    fn test_decompress_roundtrips_every_codec() {
        let original = b"PMTiles round-trip payload \x00\x01\x02 with some repetition repetition";
        for compression in [
            Compression::None,
            Compression::Gzip,
            Compression::Brotli,
            Compression::Zstd,
        ] {
            let compressed = compress(original, compression).unwrap();
            let decompressed =
                decompress_capped(&compressed, compression, MAX_INTERNAL_BYTES).unwrap();
            assert_eq!(
                decompressed,
                original.to_vec(),
                "{} round-trip",
                compression.name()
            );
        }
    }

    #[test]
    fn test_decompress_empty_payload() {
        for compression in [
            Compression::None,
            Compression::Gzip,
            Compression::Brotli,
            Compression::Zstd,
        ] {
            let compressed = compress(&[], compression).unwrap();
            let decompressed =
                decompress_capped(&compressed, compression, MAX_INTERNAL_BYTES).unwrap();
            assert!(decompressed.is_empty(), "{}", compression.name());
        }
    }

    #[test]
    fn test_decompress_unknown_is_error() {
        assert!(decompress_capped(b"anything", Compression::Unknown, MAX_INTERNAL_BYTES).is_err());
    }

    #[test]
    fn test_decompress_corrupt_gzip_is_error() {
        assert!(
            decompress_capped(b"not gzip at all", Compression::Gzip, MAX_INTERNAL_BYTES).is_err()
        );
    }

    // -------------------------------------------------------------------------
    // Decompression ceilings (#417)
    // -------------------------------------------------------------------------

    /// A megabyte of zeros: a few hundred bytes on the wire in every codec.
    const BOMB_PLAIN: usize = 1024 * 1024;

    #[test]
    fn decompress_refuses_output_past_max_out() {
        for compression in [
            Compression::None,
            Compression::Gzip,
            Compression::Brotli,
            Compression::Zstd,
        ] {
            let compressed = compress(&vec![0u8; BOMB_PLAIN], compression).unwrap();
            let err = decompress_capped(&compressed, compression, 1024)
                .expect_err(compression.name())
                .to_string();
            assert!(
                err.contains("exceeds") && err.contains("1024"),
                "{}: {err}",
                compression.name()
            );
        }
    }

    #[test]
    fn decompress_ceiling_is_exact_not_truncating() {
        // Exactly at the ceiling is fine; one byte under must fail rather
        // than hand back a silently shortened buffer.
        for compression in [
            Compression::None,
            Compression::Gzip,
            Compression::Brotli,
            Compression::Zstd,
        ] {
            let plain = vec![7u8; BOMB_PLAIN];
            let compressed = compress(&plain, compression).unwrap();
            let exact = decompress_capped(&compressed, compression, BOMB_PLAIN as u64).unwrap();
            assert_eq!(exact.len(), BOMB_PLAIN, "{}", compression.name());
            assert_eq!(exact, plain, "{}", compression.name());
            assert!(
                decompress_capped(&compressed, compression, BOMB_PLAIN as u64 - 1).is_err(),
                "{} must not truncate to the ceiling",
                compression.name()
            );
        }
    }

    #[test]
    fn decompress_defaults_to_the_tile_ceiling() {
        // The two-argument form is the public API; it is not uncapped, it
        // spends MAX_TILE_BYTES. A payload under the ceiling round-trips.
        let plain = vec![3u8; BOMB_PLAIN];
        let compressed = compress(&plain, Compression::Gzip).unwrap();
        assert_eq!(
            decompress(&compressed, Compression::Gzip).unwrap(),
            plain,
            "a payload well under the default ceiling must round-trip"
        );
        // And a stored payload past it is refused rather than returned.
        let oversized = vec![0u8; MAX_TILE_BYTES as usize + 1];
        let err = decompress(&oversized, Compression::None)
            .expect_err("past the default ceiling must be an error")
            .to_string();
        assert!(
            err.contains("exceeds") && err.contains(&MAX_TILE_BYTES.to_string()),
            "the default ceiling must be MAX_TILE_BYTES, got: {err}"
        );
    }
}
