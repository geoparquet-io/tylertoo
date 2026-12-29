//! Multi-band pyramids: several inputs, each owning a zoom range, one archive.
//!
//! A pyramid serves the *same* map from a different input at different zooms:
//! coarse zooms read a pre-aggregated summary, fine zooms read the raw
//! features. That is not the generalization ladder [`crate::overview`] builds.
//! The ladder derives coarse levels from the fine input by thinning and
//! simplifying, which is right for a road network and wrong for an aggregate
//! grid — the coarse representation there is a *different aggregation* (larger
//! cells with their own counts), not a thinned sample of the fine one, and
//! every cell must be drawn at every zoom of its band.
//!
//! Each band is tiled by the ordinary pipeline and the archives are stitched
//! by tile id. Bands of the same layer must not share a zoom — they would
//! write the same tile ids — so within a layer the merge is a plain
//! concatenation of archives. Bands in *different* layers may share zooms
//! (tippecanoe's `-L`, #385): at a shared zoom a tile several bands wrote has
//! their layer messages concatenated, and a tile only one band wrote passes
//! through untouched.
//!
//! See issues #345 and #385.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use prost::Message;
use rayon::prelude::*;
use serde_json::{json, Value};

use crate::atomic_output::Reserved;

use crate::archive_index::{ArchiveIndex, MergedTiles, TileRef};
use crate::compression::{self, Compression, MAX_INTERNAL_BYTES, MAX_TILE_BYTES};
use crate::dedup::TileHasher;
use crate::diagnostics::Diagnostic;
use crate::input::{redact_query, url_scheme};
use crate::overview::cells::{CellRollup, CellSystem};
use crate::overview::config::{check_ignored_export_fields, ExportField};
use crate::overview::convert::{
    convert_to_overviews_for_archive, ConvertError, ConvertOptions, LevelPlan,
};
use crate::overview::export::{
    drop_order::DropOrder, layer_features, point_rank, ExportError, ExportOptions, FeatureOrder,
    JoinedTile, JoinedTileFitter, JointSource, LayerFeatures,
};
use crate::overview::properties::{warn_rules_cut_short, PropertyMinZoom, RuledBand};
use crate::pmtiles_metadata::{MetadataCollector, Resolved};
use crate::pmtiles_writer::{Header, StreamingPmtilesWriter, TileType, MAX_TILE_ID_ZOOM};
use crate::tile::TileBounds;
use crate::{Error, MemoryProfile, TilesetMetadata};

/// Why a pyramid build or band merge failed (#438).
///
/// `#[non_exhaustive]`: new failure modes are added without a breaking
/// change; match with a wildcard arm. [`Classify::kind`](crate::error::Classify::kind)
/// says what a failure means to the caller.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum PyramidError {
    /// The band set is unusable: no band, a remote `.pmtiles` archive, or two
    /// bands of one layer sharing a zoom ([`validate_bands`]).
    #[error("{0}")]
    Bands(String),
    /// A band's archive does not hold what its `--band` declares: a zoom
    /// range it cannot fill, a layer other than its label, a tile
    /// compression or type the merge cannot copy, or a tile two bands of
    /// one layer both write.
    #[error("{0}")]
    BandMismatch(String),
    /// A band archive's directory lists a tile id at or below one before it.
    #[error(
        "{}: directory lists tile id {id} after {prev}; a PMTiles directory \
         must address tiles in ascending id order",
        crate::input::redact_path(path)
    )]
    #[non_exhaustive]
    OutOfOrder {
        /// The band archive.
        path: PathBuf,
        /// The tile id listed late.
        id: u64,
        /// The id listed before it.
        prev: u64,
    },
    /// A tile two bands share did not decompress.
    #[error("tile {z}/{x}/{y} of band {layer:?} failed to decompress: {error}")]
    #[non_exhaustive]
    TileDecompress {
        /// Tile zoom.
        z: u8,
        /// Tile column.
        x: u32,
        /// Tile row.
        y: u32,
        /// The band's layer.
        layer: String,
        /// The decompressor's error.
        error: std::io::Error,
    },
    /// A combined shared-zoom tile did not compress.
    #[error("tile {z}/{x}/{y} failed to compress: {error}")]
    #[non_exhaustive]
    TileCompress {
        /// Tile zoom.
        z: u8,
        /// Tile column.
        x: u32,
        /// Tile row.
        y: u32,
        /// The compressor's error.
        error: std::io::Error,
    },
    /// A band's intermediate file could not be reserved.
    #[error("band {layer:?}: {error}")]
    #[non_exhaustive]
    BandWorkFile {
        /// The band's layer.
        layer: String,
        /// The I/O error.
        error: std::io::Error,
    },
    /// Tiling a GeoParquet band failed in its convert half.
    #[error("band {layer:?}: convert failed: {error}")]
    #[non_exhaustive]
    BandConvert {
        /// The band's layer.
        layer: String,
        /// The convert error.
        error: ConvertError,
    },
    /// Tiling a GeoParquet band failed in its export half.
    #[error("band {layer:?}: export failed: {error}")]
    #[non_exhaustive]
    BandExport {
        /// The band's layer.
        layer: String,
        /// The export error.
        error: ExportError,
    },
    /// An option refused before any work ([`PyramidOptions::validate`]).
    #[error(transparent)]
    Config(#[from] crate::overview::config::ConfigError),
    /// A band convert option, or the publication metadata, refused.
    #[error("Invalid configuration: {0}")]
    InvalidConfig(crate::InvalidConfigError),
    /// The output cannot be written (#452: checked before any work).
    #[error(transparent)]
    Output(#[from] crate::atomic_output::OutputNotWritable),
    /// Reading a band archive or writing the merged one failed.
    #[error(transparent)]
    Archive(#[from] Error),
    /// An I/O error outside the archive readers and writer.
    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),
}

impl crate::error::Classify for PyramidError {
    fn kind(&self) -> crate::error::ErrorKind {
        use crate::error::ErrorKind;
        match self {
            PyramidError::Bands(_) | PyramidError::Config(_) | PyramidError::InvalidConfig(_) => {
                ErrorKind::Usage
            }
            PyramidError::BandMismatch(_) => ErrorKind::Input,
            PyramidError::BandConvert { error, .. } => error.kind(),
            PyramidError::BandExport { error, .. } => error.kind(),
            PyramidError::Archive(error) => error.kind(),
            _ => crate::error::fallback_kind(self),
        }
    }
}

// Not `#[from]` on the variant: the inner error's message is already in this
// one's, so it is not also a `source()` the CLI would print a second time.
impl PyramidError {
    /// [`Self::BandConvert`] for the frontends' classification tests, which
    /// cannot build the `#[non_exhaustive]` variant.
    #[doc(hidden)]
    pub fn band_convert(layer: impl Into<String>, error: ConvertError) -> Self {
        PyramidError::BandConvert {
            layer: layer.into(),
            error,
        }
    }
}

impl From<crate::pmtiles_writer::WriteError> for PyramidError {
    fn from(e: crate::pmtiles_writer::WriteError) -> Self {
        PyramidError::Archive(e.into())
    }
}

impl From<crate::archive_index::ArchiveError> for PyramidError {
    fn from(e: crate::archive_index::ArchiveError) -> Self {
        PyramidError::Archive(e.into())
    }
}

/// One band: an input tiled or aggregated into cells across
/// `min_zoom..=max_zoom` into `layer`.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct Band {
    pub input: PathBuf,
    pub layer: String,
    pub min_zoom: u8,
    pub max_zoom: u8,
    /// Aggregate the GeoParquet input into this system's cells per zoom.
    /// `None` tiles the input verbatim; cell tables are always tiled verbatim.
    pub cells: Option<CellSystem>,
    /// Draw cells of this resolution at every zoom, not of each zoom's own.
    pub cell_resolution: Option<u8>,
}

impl Band {
    /// `input` tiled verbatim across `min_zoom..=max_zoom` into `layer`.
    /// [`build_pyramid`] validates the band set.
    pub fn new(
        input: impl Into<PathBuf>,
        layer: impl Into<String>,
        min_zoom: u8,
        max_zoom: u8,
    ) -> Self {
        Self {
            input: input.into(),
            layer: layer.into(),
            min_zoom,
            max_zoom,
            cells: None,
            cell_resolution: None,
        }
    }

    /// Aggregate the GeoParquet input into cells per zoom before tiling.
    /// See [`CellSystem`] for cell sizing.
    #[must_use]
    pub fn with_cells(mut self, system: CellSystem) -> Self {
        self.cells = Some(system);
        self
    }

    /// Draw cells of `resolution` at every zoom of a cell band.
    /// [`validate_bands`] checks that the band's system has it.
    #[must_use]
    pub fn with_cell_resolution(mut self, resolution: u8) -> Self {
        self.cell_resolution = Some(resolution);
        self
    }

    /// Web Mercator zoom ceiling: the shared [`crate::tile::MAX_ZOOM`] (#371),
    /// which every write path now enforces at options validation.
    const MAX_ZOOM: u8 = crate::tile::MAX_ZOOM;

    /// Parse a band spec. The layer is optional and defaults to the input's
    /// file stem. Two spellings are accepted (#482):
    ///
    /// * `LO-HI:INPUT[:LAYER]` — the usual one.
    /// * `LO-HI=INPUT[=LAYER]` — an escape form for an INPUT the colon form
    ///   cannot express, `=` being invalid in a zoom range.
    ///
    /// Insert `SYSTEM` before `INPUT` to aggregate a GeoParquet input into
    /// cells: `LO-HI:SYSTEM:INPUT[:LAYER]` or `LO-HI=SYSTEM=INPUT[=LAYER]`,
    /// with `SYSTEM` one of `grid`, `h3`, `s2`, `a5`. `SYSTEM@RES` draws cells
    /// of resolution `RES` at every zoom. An input literally named after
    /// either needs a path prefix, such as `./h3` or `./h3@4`.
    ///
    /// Which one a spec is in is decided by whichever of `:` and `=` closes
    /// the zoom range, i.e. whichever comes first (`band_separator`).
    ///
    /// In the `:` form the remainder is the INPUT, *unless* its last
    /// colon-separated segment is a bare layer token — no `/`, `\` or `:`.
    /// Paths legitimately contain colons: `s3://bucket/x.parquet`,
    /// `https://host/x.parquet`, `C:\data\x.parquet`. The rule is
    /// scheme-aware: in a `scheme://…` remainder the scheme's own colon and
    /// any colon inside the URL path (a port, a `2024:06` directory) are part
    /// of the URL, and only a *last* colon followed by a segment with no `/`
    /// starts a LAYER. One extra rule closes `C:data.parquet`, where the last
    /// segment *is* a bare token: a single-ASCII-letter candidate path is a
    /// Windows drive, so the whole remainder is the path.
    ///
    /// In the `=` form the range is split at the FIRST `=` and a LAYER at the
    /// LAST `=`, and again only when the segment after it is a bare layer
    /// token. That keeps a Hive path such as
    /// `admin:country_code=BR/part.parquet` whole; an input that *ends* in
    /// `=VALUE` is indistinguishable from a layer, so those need an explicit
    /// trailing `=LAYER`.
    ///
    /// All of this is pure string work — no filesystem access, so it behaves
    /// the same for a glob or a URL.
    ///
    /// # Errors
    ///
    /// A [`BandSpecError`] if the spec has no zoom range, a zoom or cell
    /// resolution that does not parse, a minimum above the maximum, a maximum above
    /// [`crate::tile::MAX_ZOOM`], an empty input or layer, or no layer when
    /// none can be derived from the input.
    pub fn parse(spec: &str) -> Result<Self, BandSpecError> {
        use BandSpecError as E;
        // An error names the spec, minus a URL input's secrets (#820).
        // Whatever stands before the `://`, what follows is hidden as after a
        // scheme.
        let owned = || match spec.find("://") {
            None => spec.to_string(),
            Some(at) => {
                let (before, url) = spec.split_at(at);
                format!("{before}{}", &redact_query(&format!("x{url}"))[1..])
            }
        };
        let (sep, at) = band_separator(spec).ok_or_else(|| E::NoZoomRange { spec: owned() })?;
        let (range, rest) = spec.split_at(at);
        let rest = &rest[sep.len_utf8()..];
        // `SYSTEM<sep>INPUT…` makes a cell band (#332).
        let mut cell_resolution = None;
        let (cells, rest) = match rest.split_once(sep) {
            Some((head, tail)) if !tail.trim().is_empty() => {
                let (name, resolution) = match head.trim().split_once('@') {
                    Some((name, resolution)) => (name, Some(resolution)),
                    None => (head.trim(), None),
                };
                match CellSystem::from_name(name) {
                    Some(system) => {
                        cell_resolution = resolution
                            .map(|r| r.parse())
                            .transpose()
                            .map_err(|_| E::BadCellResolution { spec: owned() })?;
                        (Some(system), tail)
                    }
                    None => (None, rest),
                }
            }
            _ => (None, rest),
        };
        let (lo, hi) = range
            .split_once('-')
            .ok_or_else(|| E::RangeNotLoHi { spec: owned() })?;
        let min_zoom: u8 = lo.trim().parse().map_err(|_| E::BadMinZoom {
            spec: owned(),
            zoom: lo.to_string(),
        })?;
        let max_zoom: u8 = hi.trim().parse().map_err(|_| E::BadMaxZoom {
            spec: owned(),
            zoom: hi.to_string(),
        })?;
        if min_zoom > max_zoom {
            return Err(E::MinAboveMax { spec: owned() });
        }
        if max_zoom > Self::MAX_ZOOM {
            return Err(E::MaxAboveCeiling {
                spec: owned(),
                max_zoom,
            });
        }

        // A query's own `:` and `=` (`se=2026-11-11T12:00:00Z`,
        // `token=a=b`) cannot be told from a layer separator, so a URL with a
        // query is the whole input and takes its layer from its path (#820).
        let queried_url = url_scheme(rest.trim()).is_some() && rest.contains('?');
        // A trailing separator is an empty layer name, not part of the path.
        // Falling through would silently keep it in the path.
        if !queried_url && rest.trim_end().ends_with(sep) {
            return Err(E::EmptyLayer { spec: owned() });
        }
        let (path, layer) = match sep {
            _ if queried_url => (rest.trim(), None),
            ':' => split_colon_form(rest),
            _ => split_equals_form(rest),
        };
        if path.is_empty() {
            return Err(E::EmptyInput { spec: owned() });
        }
        let layer = match layer {
            Some("") => return Err(E::EmptyLayer { spec: owned() }),
            Some(l) => l.to_string(),
            None => default_layer_for(path).ok_or_else(|| E::NoLayer {
                spec: owned(),
                path: redact_query(path).into_owned(),
                sep,
            })?,
        };

        Ok(Band {
            input: PathBuf::from(path),
            layer,
            min_zoom,
            max_zoom,
            cells,
            cell_resolution,
        })
    }
}

/// Why [`Band::parse`] refused a band spec. Each variant carries the spec
/// as given, and every one is a usage error
/// ([`ErrorKind::Usage`](crate::ErrorKind::Usage)).
///
/// `#[non_exhaustive]`: new rules are added without a breaking change; match
/// with a wildcard arm.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum BandSpecError {
    /// Neither `:` nor `=` closes a zoom range.
    #[error("band {spec:?}: {BAND_FORMS}")]
    #[non_exhaustive]
    NoZoomRange {
        /// The spec.
        spec: String,
    },
    /// The zoom range has no `-`.
    #[error(
        "band {spec:?}: zoom range must be LO-HI; every band spec must \
         start with a LO-HI: (or LO-HI=) zoom range, e.g. \"0-5:{spec}\""
    )]
    #[non_exhaustive]
    RangeNotLoHi {
        /// The spec.
        spec: String,
    },
    /// The minimum zoom, as spelled, is not a `u8`.
    #[error("band {spec:?}: bad min zoom {zoom:?}")]
    #[non_exhaustive]
    BadMinZoom {
        /// The spec.
        spec: String,
        /// The minimum zoom as spelled.
        zoom: String,
    },
    /// The maximum zoom, as spelled, is not a `u8`.
    #[error("band {spec:?}: bad max zoom {zoom:?}")]
    #[non_exhaustive]
    BadMaxZoom {
        /// The spec.
        spec: String,
        /// The maximum zoom as spelled.
        zoom: String,
    },
    /// The minimum zoom is above the maximum.
    #[error("band {spec:?}: min zoom above max zoom")]
    #[non_exhaustive]
    MinAboveMax {
        /// The spec.
        spec: String,
    },
    /// The maximum zoom is above [`crate::tile::MAX_ZOOM`].
    #[error(
        "band {spec:?}: max zoom {max_zoom} is above the supported ceiling {}",
        crate::tile::MAX_ZOOM
    )]
    #[non_exhaustive]
    MaxAboveCeiling {
        /// The spec.
        spec: String,
        /// The maximum zoom.
        max_zoom: u8,
    },
    /// The `RES` of a `SYSTEM@RES` is not a `u8`.
    #[error(
        "band {spec:?}: '@' must be followed by a resolution of the cell system; \
         an input whose name starts this way needs a path prefix, such as ./h3@4"
    )]
    #[non_exhaustive]
    BadCellResolution {
        /// The spec.
        spec: String,
    },
    /// The layer after the last separator is empty.
    #[error("band {spec:?}: empty layer name")]
    #[non_exhaustive]
    EmptyLayer {
        /// The spec.
        spec: String,
    },
    /// The input path is empty.
    #[error("band {spec:?}: empty input path")]
    #[non_exhaustive]
    EmptyInput {
        /// The spec.
        spec: String,
    },
    /// No layer was given and none can be derived from the input path.
    #[error("band {spec:?}: cannot derive a layer name from {path:?}; append {sep}LAYER")]
    #[non_exhaustive]
    NoLayer {
        /// The spec.
        spec: String,
        /// The input path.
        path: String,
        /// The separator the spec uses (`:` or `=`).
        sep: char,
    },
}

impl crate::error::Classify for BandSpecError {
    fn kind(&self) -> crate::error::ErrorKind {
        crate::error::ErrorKind::Usage
    }
}

/// Both accepted band spellings, named in every ill-formed-spec error so the
/// escape form is discoverable from the message rather than the manual.
const BAND_FORMS: &str =
    "expected LO-HI:[SYSTEM[@RES]:]INPUT[:LAYER] or LO-HI=[SYSTEM[@RES]=]INPUT[=LAYER]";

/// Which separator closes the zoom range, and its byte offset.
///
/// A zoom range is digits and `-`, so whichever of `:` and `=` appears first
/// is the one that closes it. That is what lets
/// `0-13=admin:country_code=BR/part.parquet` be the `=` form while
/// `0-9:/data/country_code=BR/part.parquet` stays the `:` form.
fn band_separator(spec: &str) -> Option<(char, usize)> {
    match (spec.find(':'), spec.find('=')) {
        (Some(c), Some(e)) => Some(if e < c { ('=', e) } else { (':', c) }),
        (Some(c), None) => Some((':', c)),
        (None, Some(e)) => Some(('=', e)),
        (None, None) => None,
    }
}

/// Split `INPUT[:LAYER]` — see [`Band::parse`] for the rule.
fn split_colon_form(rest: &str) -> (&str, Option<&str>) {
    let rest = rest.trim();
    if let Some(scheme) = url_scheme(rest) {
        // Past the `scheme://`, so the scheme's own colon can never split.
        //
        // This branch is provably equivalent to the generic fallback below
        // (rsplit_once(':') on the whole `rest`, minus the drive-letter
        // carve-out which cannot fire here — a scheme is never one ASCII
        // letter) for every realizable input: if `authority_and_path`
        // contains a `:`, it is the last `:` in `rest` too, since nothing
        // after the scheme prefix can contain one that isn't in it, so both
        // splits land on the same byte. If it contains none, the fallback's
        // rsplit_once(':') on `rest` finds the scheme's own colon instead,
        // splitting off `"//" + authority_and_path` as the candidate
        // layer — but that always contains the `/` from `"://"`, so
        // `is_bare_layer_token` rejects it and the fallback also keeps
        // `rest` whole. Kept as its own branch (rather than folded into the
        // fallback) because slicing by byte offset here is clearer than
        // re-deriving the scheme boundary from the split fallback would be.
        let authority_and_path = &rest[scheme.len() + 3..];
        return match authority_and_path.rsplit_once(':') {
            // `is_bare_layer_token` rejects a segment containing `/`, which is
            // what keeps a port (`host:8080/x.parquet`) and a colon inside the
            // URL path out of the layer slot.
            Some((p, l)) if is_bare_layer_token(l) => (
                rest[..scheme.len() + 3 + p.len()].trim_end(),
                Some(l.trim()),
            ),
            _ => (rest, None),
        };
    }
    match rest.rsplit_once(':') {
        // A bare final segment is a layer name, unless what precedes it is a
        // lone drive letter.
        Some((p, l)) if is_bare_layer_token(l) && !p.is_empty() && !is_drive_letter(p) => {
            (p.trim(), Some(l.trim()))
        }
        _ => (rest, None),
    }
}

/// Split `INPUT[=LAYER]` — see [`Band::parse`] for the rule.
fn split_equals_form(rest: &str) -> (&str, Option<&str>) {
    let rest = rest.trim();
    match rest.rsplit_once('=') {
        Some((p, l)) if is_bare_layer_token(l) && !p.trim().is_empty() => {
            (p.trim(), Some(l.trim()))
        }
        _ => (rest, None),
    }
}

/// Whether `s` could be an MVT layer id rather than the tail of a path.
/// Layer ids do not contain path separators or colons.
fn is_bare_layer_token(s: &str) -> bool {
    let s = s.trim();
    !s.is_empty() && !s.contains(['/', '\\', ':'])
}

/// A single ASCII letter — i.e. a Windows drive designator, not a path.
fn is_drive_letter(s: &str) -> bool {
    let s = s.trim();
    s.len() == 1 && s.chars().all(|c| c.is_ascii_alphabetic())
}

/// The layer name implied by an input path: its file stem.
///
/// `None` when the stem carries glob metacharacters, which would otherwise
/// produce a layer literally called `*` — a working archive whose layer every
/// client has to reference as `"source-layer": "*"`. A glob's parent directory
/// is the useful name, and failing that the caller is asked for one.
fn default_layer_for(path: &str) -> Option<String> {
    // A URL's query and fragment are not part of its name (#820: and a
    // presigned query would put its signature in the layer name).
    let path = match url_scheme(path) {
        Some(_) => path.split(['?', '#']).next().unwrap_or(path),
        None => path,
    };
    // Strip a Windows drive prefix first: on Unix, `Path` has no notion of one,
    // so `C:data.parquet` would otherwise yield the stem `C:data` — a layer id
    // with a colon in it.
    let path = match path.split_once(':') {
        Some((drive, rest)) if is_drive_letter(drive) && !rest.is_empty() => rest,
        _ => path,
    };
    let p = Path::new(path);
    let stem = p.file_stem().map(|s| s.to_string_lossy().into_owned());
    match stem {
        Some(s) if !s.is_empty() && !s.contains(['*', '?', '[']) => Some(s),
        _ => p
            .parent()
            .and_then(Path::file_name)
            .map(|s| s.to_string_lossy().into_owned())
            .filter(|s| !s.is_empty() && !s.contains(['*', '?', '['])),
    }
}

/// Whether a band input is a URL rather than a local path (#482).
///
/// Shape only — the same test [`crate::input::InputSource::from_path`] makes,
/// so what looks remote here is exactly what the reader will fetch. An
/// unsupported scheme is reported there, by name, rather than silently
/// becoming a path.
fn is_remote_input(path: &Path) -> bool {
    path.to_str().is_some_and(|s| url_scheme(s).is_some())
}

/// The error for a remote band input that is plainly a PMTiles archive, or
/// `None` when the input is fine.
///
/// A band archive is read as a local file — directories, then tile bytes by
/// offset — so a remote one is not supported. It cannot be *sniffed* either
/// without fetching, so this is the one place the extension is trusted: it
/// only has to be good enough to replace a parquet reader's complaint about
/// a magic number with a sentence that says what to do.
fn remote_archive_rejection(input: &Path) -> Option<String> {
    if !is_remote_input(input) {
        return None;
    }
    let s = input.to_str()?;
    // A query string or fragment is part of the URL, not of the name.
    let name = s.split(['?', '#']).next().unwrap_or(s);
    if !name.to_ascii_lowercase().ends_with(".pmtiles") {
        return None;
    }
    Some(format!(
        "band input {:?}: a remote band must be GeoParquet; stage PMTiles \
         archives locally and point the band at the local file",
        redact_query(s)
    ))
}

/// What a band's `input` actually is.
///
/// The one-shot form (#345) takes GeoParquet sources and tiles them here; the
/// two-step form takes archives already tiled for their zoom range. Both are
/// spelled `--band LO-HI:PATH[:LAYER]`, so the kind is detected rather than
/// declared — a caller should not have to tell tylertoo what its own file is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BandSource {
    /// A PMTiles archive, merged as-is.
    Archive,
    /// A GeoParquet source (file, directory, glob, or remote URL) to tile.
    Source,
}

/// Classify a band input by content, not by name.
///
/// A local file whose first bytes are the PMTiles v3 magic is an archive;
/// everything else is a source to tile. Sniffing beats trusting the extension
/// — `.pmtiles` is a convention, not a guarantee — and everything that is not
/// a readable local file (a glob, a directory, an `s3://` URL) can only be a
/// GeoParquet source here, since a band archive is always one local file.
///
/// A `scheme://` input short-circuits to [`BandSource::Source`] (#482) without
/// touching the filesystem: a band archive has to be read as a local file, so
/// a remote input can only be a GeoParquet source, and the open below could
/// only ever fail for it.
///
/// **This function does not reject a remote `.pmtiles` input** — it has no
/// error case, only two classifications, and a `scheme://foo.pmtiles` input
/// classifies as `Source` exactly like any other remote path (it will only
/// fail later, obscurely, inside the parquet reader). [`validate_bands`]
/// applies `remote_archive_rejection` up front to every band before any
/// band is tiled; a caller that classifies bands without going through
/// `validate_bands` first (or `build_pyramid`, which calls it) must apply
/// `remote_archive_rejection` itself to get that check.
pub fn classify_band_input(path: &Path) -> BandSource {
    classify_band_input_with_diagnostics(path, &crate::diagnostics::Diagnostics::default())
}

fn classify_band_input_with_diagnostics(
    path: &Path,
    diagnostics: &crate::diagnostics::Diagnostics,
) -> BandSource {
    use std::io::Read;

    if is_remote_input(path) {
        return BandSource::Source;
    }

    let mut magic = [0u8; 7];
    match std::fs::File::open(path).and_then(|mut f| f.read_exact(&mut magic)) {
        Ok(()) if &magic == b"PMTiles" => BandSource::Archive,
        Ok(()) => BandSource::Source,
        Err(e) => {
            // "Cannot read it" is not the same as "it is a source". A file
            // that exists but cannot be opened would otherwise be handed to
            // the parquet reader and fail as a malformed source, hiding the
            // real cause. NotFound stays quiet — the CLI reports a missing
            // input by name before reaching here.
            if e.kind() != std::io::ErrorKind::NotFound {
                diagnostics.warn(format!(
                    "cannot read band input {}: {e}; treating it as a source to \
                     tile, which will fail if it is actually a PMTiles archive",
                    crate::input::redact_path(path)
                ));
            }
            BandSource::Source
        }
    }
}

/// Reject two bands claiming one zoom **for the same layer**.
///
/// Each would write the same tile ids and the merge would silently keep
/// whichever came last. Also rejects any band naming a remote `.pmtiles` archive (#482) — checked
/// for every band up front, before any band is tiled.
///
/// The remote-archive check is pure string work (no I/O), so doing it here for
/// all bands is free and catches a late band's bad input before an expensive
/// earlier band is tiled.
///
/// Bands naming *different* layers may share zooms (#385): that is
/// tippecanoe's `-L`, several layers in one tile, and the merge concatenates
/// their layer messages tile by tile.
///
/// # Errors
///
/// Returns a description of the problem if `bands` is empty, if two bands of
/// one layer share a zoom, if a band names a remote `.pmtiles` archive, or if
/// a band's cell system does not have its cell resolution.
pub fn validate_bands(bands: &[Band]) -> Result<(), PyramidError> {
    validate_bands_with_diagnostics(bands, &crate::diagnostics::Diagnostics::default())
}

fn validate_bands_with_diagnostics(
    bands: &[Band],
    diagnostics: &crate::diagnostics::Diagnostics,
) -> Result<(), PyramidError> {
    if bands.is_empty() {
        return Err(PyramidError::Bands(
            "a pyramid needs at least one band".to_string(),
        ));
    }
    for band in bands {
        if let Some(msg) = remote_archive_rejection(&band.input) {
            return Err(PyramidError::Bands(msg));
        }
        if let Some(res) = band.cell_resolution {
            let finest = band.cells.map(|system| system.resolution(u8::MAX));
            if finest.is_none_or(|finest| res > finest) {
                return Err(PyramidError::Bands(match (band.cells, finest) {
                    (Some(system), Some(finest)) => format!(
                        "band {}: {} has resolutions 0 to {finest}, not {res}",
                        band_label(band),
                        system.name()
                    ),
                    _ => format!(
                        "band {}: a cell resolution needs a cell system",
                        band_label(band)
                    ),
                }));
            }
        }
    }
    let mut sorted: Vec<&Band> = bands.iter().collect();
    sorted.sort_by_key(|b| (b.min_zoom, b.max_zoom));
    for (i, a) in sorted.iter().enumerate() {
        for b in &sorted[i + 1..] {
            if b.min_zoom <= a.max_zoom && a.layer == b.layer {
                return Err(PyramidError::Bands(format!(
                    "bands overlap at zoom {} in layer {:?}: {}-{} and {}-{}",
                    b.min_zoom.max(a.min_zoom),
                    a.layer,
                    a.min_zoom,
                    a.max_zoom,
                    b.min_zoom,
                    b.max_zoom
                )));
            }
        }
    }
    // A gap is legal — the caller may not want those zooms — but it is
    // rarely deliberate, and the merged archive cannot express it: the
    // header and `vector_layers` span min..max, so a client honouring
    // maxzoom renders the gap blank instead of overzooming the band below.
    let lo = sorted.iter().map(|b| b.min_zoom).min().unwrap_or(0);
    let hi = sorted.iter().map(|b| b.max_zoom).max().unwrap_or(0);
    let mut gap_start: Option<u8> = None;
    for z in lo..=hi {
        let covered = sorted.iter().any(|b| b.min_zoom <= z && z <= b.max_zoom);
        match (covered, gap_start) {
            (false, None) => gap_start = Some(z),
            (true, Some(g)) => {
                diagnostics.warn(format!(
                    "no band covers z{g}-{}: the merged archive still advertises \
                     those zooms (its range spans every band), so clients will \
                     request them and get nothing",
                    z - 1
                ));
                gap_start = None;
            }
            _ => {}
        }
    }
    Ok(())
}

/// Parse and check a list of `LO-HI:INPUT[:LAYER]` band specs.
///
/// Each spec goes through [`Band::parse`], the set through
/// [`validate_bands`], then each local input is checked for existence
/// (#445: shared by the CLI's `--band` and the Python `pyramid(bands=...)`).
///
/// The existence check names the missing input up front rather than letting
/// the reader fail later with a bare "No such file or directory" and no
/// path. It is a plain existence test, skipped where `exists()` has no
/// useful answer: a remote URL and a glob, which the reader resolves itself.
/// (It cannot be a [`classify_band_input`] check: that returns `Archive` only
/// when the file opens, so a missing path always classifies as `Source`.)
///
/// # Errors
///
/// The first problem found, as a message: a malformed spec, an invalid band
/// set, or a local input that does not exist.
pub fn parse_bands<S: AsRef<str>>(specs: &[S]) -> Result<Vec<Band>, String> {
    let bands = specs
        .iter()
        .map(|s| Band::parse(s.as_ref()))
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| e.to_string())?;
    // The build validates again, and logs what it finds.
    let silent = crate::diagnostics::Diagnostics::silent();
    validate_bands_with_diagnostics(&bands, &silent).map_err(|e| e.to_string())?;
    for (spec, band) in specs.iter().zip(&bands) {
        check_band_input_exists(spec.as_ref(), band)?;
    }
    Ok(bands)
}

/// [`parse_bands`]' existence check for one band.
fn check_band_input_exists(spec: &str, band: &Band) -> Result<(), String> {
    let spelled = band.input.to_string_lossy();
    let deferred = spelled.contains("://") || spelled.contains(['*', '?', '[']);
    if deferred || band.input.exists() {
        return Ok(());
    }
    let mut msg = format!(
        "band input not found: {}",
        crate::input::redact_path(&band.input)
    );
    // A bare Hive partition dir spec like `0-13=admin:country_code=BR` (no
    // trailing filename) silently parses as INPUT=admin:country_code,
    // LAYER=BR: the trailing `=BR` looked like an explicit layer, so it was
    // stripped from the path. If that is what happened here, say so — a bare
    // "not found" gives no hint that a layer was ever peeled off.
    if let Some(suffix) = stripped_equals_layer_suffix(spec, &band.layer) {
        let candidate = format!("{}{suffix}", crate::input::redact_path(&band.input));
        if Path::new(&candidate).exists() {
            msg.push_str(&format!(
                "\n  hint: {candidate:?} exists — the trailing {suffix:?} was \
                 parsed as a layer name (LO-HI=INPUT=LAYER); if it is part of \
                 the path, append an explicit =LAYER instead"
            ));
        } else {
            msg.push_str(&format!(
                "\n  hint: the trailing {suffix:?} was parsed as a layer name \
                 (LO-HI=INPUT=LAYER); if it is part of the path, append an \
                 explicit =LAYER instead"
            ));
        }
    }
    Err(msg)
}

/// If `spec` is the `LO-HI=INPUT=LAYER` escape form and `layer` is exactly
/// the segment [`Band::parse`] peeled off its end, the `=LAYER` suffix that
/// was stripped — for the "was this actually part of the path?" hint when
/// the stripped-down input then fails the existence check.
///
/// Mirrors [`Band::parse`]'s separator choice (`=` wins whichever of `:` and
/// `=` appears first): this is a best-effort hint, not a re-parse, so a false
/// negative here just means no hint is offered, not a wrong answer.
fn stripped_equals_layer_suffix(spec: &str, layer: &str) -> Option<String> {
    let colon = spec.find(':');
    let equals = spec.find('=');
    let is_equals_form = match (colon, equals) {
        (Some(c), Some(e)) => e < c,
        (None, Some(_)) => true,
        _ => false,
    };
    if !is_equals_form {
        return None;
    }
    let suffix = format!("={layer}");
    spec.ends_with(&suffix).then_some(suffix)
}

/// Whether any two bands share a zoom (necessarily in different layers once
/// [`validate_bands`] has passed).
fn bands_share_zooms(bands: &[Band]) -> bool {
    bands.iter().enumerate().any(|(i, a)| {
        bands[i + 1..]
            .iter()
            .any(|b| a.min_zoom <= b.max_zoom && b.min_zoom <= a.max_zoom)
    })
}

/// Zooms whose cap decisions belong to the final merge.
pub(crate) fn shared_cap_zooms(bands: &[Band], export: &ExportOptions) -> Vec<u8> {
    if !export.has_tile_size_cap() {
        return Vec::new();
    }
    (0..=crate::tile::MAX_ZOOM)
        .filter(|z| {
            bands
                .iter()
                .filter(|b| b.min_zoom <= *z && *z <= b.max_zoom)
                .take(2)
                .count()
                == 2
        })
        .collect()
}

/// Whether a band's layer name is simply its input's file stem — i.e. the
/// spec almost certainly did not spell out a `:LAYER`.
///
/// DIVERGENCE FROM THE ISSUE (#405): the issue asks `Band::parse` to record
/// the flag on `Band`. `Band`'s fields are public and the struct is
/// exhaustively constructible, so a new field — public or private — is a
/// major semver break that `cargo semver-checks` rejects without a version
/// bump. The name is derived instead, with exactly the function `parse`
/// itself would have used, which keeps the public API additive. The one
/// inaccuracy is an explicit label that repeats the stem (`x.parquet:x`); it
/// can only make the warning below appear where it was not needed, never
/// suppress it where it was.
fn layer_is_input_derived(band: &Band) -> bool {
    band.input
        .to_str()
        .and_then(default_layer_for)
        .is_some_and(|derived| derived == band.layer)
}

/// Whether two zoom ranges overlap *partially* — they share at least one
/// zoom, but neither range contains the other.
///
/// Identical ranges and strict containment are excluded: both are the
/// ordinary shape of deliberate layer stacking (tippecanoe's `-L`) — the same
/// zooms, or one band's range nested inside another's, on purpose. A partial
/// overlap (e.g. `0-5` and `5-13`, sharing only z5) is the shape an off-by-one
/// range typo produces, so it is the only case worth flagging.
fn zoom_ranges_partially_overlap(a: &Band, b: &Band) -> bool {
    let overlaps = a.min_zoom <= b.max_zoom && b.min_zoom <= a.max_zoom;
    let a_contains_b = a.min_zoom <= b.min_zoom && b.max_zoom <= a.max_zoom;
    let b_contains_a = b.min_zoom <= a.min_zoom && a.max_zoom <= b.max_zoom;
    overlaps && !a_contains_b && !b_contains_a
}

/// Index pairs into `bands` that *partially* share a zoom range — a proper,
/// non-containment overlap — where at least one of the two was never spelled
/// out in the spec (#405).
///
/// Bands in different layers are allowed to share zooms — that is
/// tippecanoe's `-L`. But a band whose layer name came from its file stem did
/// not *ask* to be its own layer, so `--band 0-5:coarse.parquet --band
/// 5-13:fine.parquet` (one zoom too wide) quietly produces two layers instead
/// of the error it used to. Identical ranges and strict containment are the
/// documented multi-layer workflow (two bands, same or nested zoom range,
/// different stem-derived layers) and are not reported — only a partial
/// overlap, which is the shape a real off-by-one produces. Indices, not
/// names, so a caller ([`build_pyramid`]) can also tell which *band* — not
/// just which layer label — is on each side.
fn implicit_overlap_pairs(bands: &[Band]) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    for (i, a) in bands.iter().enumerate() {
        for (j, b) in bands.iter().enumerate().skip(i + 1) {
            let either_implicit = layer_is_input_derived(a) || layer_is_input_derived(b);
            if zoom_ranges_partially_overlap(a, b) && a.layer != b.layer && either_implicit {
                out.push((i, j));
            }
        }
    }
    out
}

/// Pairs of layer names for [`implicit_overlap_pairs`]. Pure so it can be
/// tested directly; the caller warns rather than errors, since stem-named
/// layers over one range are a legitimate workflow.
fn implicit_layer_overlaps(bands: &[Band]) -> Vec<(String, String)> {
    implicit_overlap_pairs(bands)
        .into_iter()
        .map(|(i, j)| (bands[i].layer.clone(), bands[j].layer.clone()))
        .collect()
}

/// Say so, once, when `pairs` is non-empty — one line naming every offending
/// pair, not one line per pair.
fn warn_pairs(pairs: &[(String, String)], diagnostics: &crate::diagnostics::Diagnostics) {
    if pairs.is_empty() {
        return;
    }
    let list = pairs
        .iter()
        .map(|(a, b)| format!("{a:?}/{b:?}"))
        .collect::<Vec<_>>()
        .join(", ");
    diagnostics.warn(format!(
        "bands partially share a zoom range, so the archive gets two layers named after \
         their inputs: {list}; if a pair is meant to be one layer give both the same \
         explicit `:LAYER`, and if not, check the zoom ranges for an off-by-one"
    ));
}

/// Say so, once, when [`implicit_layer_overlaps`] finds anything.
fn warn_implicit_layer_overlaps(bands: &[Band], diagnostics: &crate::diagnostics::Diagnostics) {
    warn_pairs(&implicit_layer_overlaps(bands), diagnostics);
}

/// How a band's declared `min_zoom..=max_zoom` relates to what its archive
/// actually contains, for a pre-tiled band (#495, reworked for #514).
///
/// An archive's *declared* range can be wider than its actual tiles: #380
/// lets a build declare zooms that generalized to nothing. Between #380/#390
/// and #529/#522 tylertoo widened the header itself; since then its header
/// is always the tiles actually written (`go-pmtiles verify` requires it)
/// and the declaration lives only in `vector_layers[].minzoom`/`maxzoom`,
/// while an externally produced archive may still widen its header. The
/// declared range used here is therefore the header's range widened by the
/// archive's own `vector_layers` ([`declared_zoom_range`]). Keying this
/// contract off a declaration alone produced two opposite bugs for the very
/// same underlying tiles: a widened declaration made an effectively-empty
/// band look like a legitimate subrange (accepted silently, contributing
/// nothing, while the merged metadata still declared it); an honest, narrow
/// one made a band that fully covered the archive's real tiles look like an
/// error. #514 classifies against the archive's *actual* tile range —
/// [`ArchiveIndex::actual_zoom_range`] — instead, and falls back to the
/// declared range only for the one thing actual content cannot decide:
/// whether a band that misses every real tile was at least within what the
/// archive was declared to cover.
///
/// * [`Disjoint`](Self::Disjoint) — the band shares no zoom with what the
///   archive *declares*, let alone what it actually holds. There is no
///   interpretation under which this band could write anything; always an
///   error — including when the archive turns out to hold no tiles at all,
///   which does not make an impossible range possible and so must not
///   divert the band to a flag-downgradable classification.
/// * [`EmptyArchive`](Self::EmptyArchive) — the archive holds no tiles at
///   all, and the band's range does at least fall within what it declares
///   (or it declares nothing usable: a zero-tile tylertoo archive
///   finalizes as z0-0 however it was written, so z0-0 here is an absent
///   declaration rather than a claim about z0). Treated like
///   [`Overshoot`](Self::Overshoot): an error by default, downgradable with
///   `--allow-missing-zooms`.
/// * [`DeclaredButEmpty`](Self::DeclaredButEmpty) — the band shares no zoom
///   with what the archive actually holds, but does share one with what it
///   declares. The band contributes nothing, which is always worth a
///   warning, but is not a configuration error: the archive's own
///   declaration says this span may legitimately be empty (#380's "an empty
///   zoom is just an absent tile", applied to a `--band` range instead of a
///   whole archive). Never gated behind a flag — there is no real tile to
///   lose.
/// * [`Overshoot`](Self::Overshoot) — the band overlaps the archive's actual
///   tiles, but does not cover all of them: some zoom the archive genuinely
///   holds falls outside the band's declared range and would be dropped. An
///   error by default; downgradable to a warning for a deliberately sparse
///   pyramid.
/// * [`Subrange`](Self::Subrange) — the band's range and the archive's
///   actual range contain one another (either direction). Fully supported
///   and unremarkable: a band narrower than the archive's actual tiles is
///   the documented way to split one pre-tiled archive across several bands
///   (e.g. two `--band` entries pointing at the same z0-z13 archive, one
///   declaring z0-5 and the other z6-13); a band wider than the archive's
///   actual tiles simply declares zooms the archive never wrote, which is
///   harmless since nothing real falls outside it. The per-tile drop count
///   at the merge site still applies in the narrower direction (tiles
///   outside the declared subrange are not copied), but only at
///   `log::info`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RangeFit {
    Disjoint,
    EmptyArchive,
    DeclaredButEmpty,
    Overshoot,
    Subrange,
}

/// Classify `band`'s declared range against an archive's declared range
/// (`declared`: header widened by `vector_layers`, see
/// [`declared_zoom_range`]) and its actual tile range (`actual`, `None` when the
/// archive holds no tiles). See [`RangeFit`].
fn band_archive_range_fit(band: &Band, declared: (u8, u8), actual: Option<(u8, u8)>) -> RangeFit {
    let (d_lo, d_hi) = declared;
    let overlaps_declared = band.min_zoom <= d_hi && band.max_zoom >= d_lo;
    let Some((a_lo, a_hi)) = actual else {
        // Disjointness is settled before emptiness: `--allow-missing-zooms` must
        // not wave through an empty archive's band that shares no zoom with even
        // what the archive declares, a range [`check_band_zoom_range`] promises no
        // flag can make possible.
        //
        // With one exception: a zero-tile tylertoo archive finalizes as z0-0 in both its header
        // and its `vector_layers` *whatever* range it was told to declare
        // (`set_declared_min_zoom` only widens from a tile actually written,
        // and there is none), so `(0, 0)` alongside no tiles is the absence
        // of a declaration, not a claim about z0 (#514). Any other range did
        // come from somewhere -- an externally produced archive -- and is a
        // real declaration to be held to.
        return if declared == (0, 0) || overlaps_declared {
            RangeFit::EmptyArchive
        } else {
            RangeFit::Disjoint
        };
    };
    // Checked against the archive's *actual* tiles first, and only then
    // against its declaration: a band overlapping real tiles can demonstrably
    // write something, so it is never `Disjoint`, even if a lying header
    // declares a range those tiles fall outside.
    let overlaps_actual = band.min_zoom <= a_hi && band.max_zoom >= a_lo;
    if !overlaps_actual {
        return if overlaps_declared {
            RangeFit::DeclaredButEmpty
        } else {
            RangeFit::Disjoint
        };
    }
    let band_covers_actual = band.min_zoom <= a_lo && band.max_zoom >= a_hi;
    let actual_covers_band = a_lo <= band.min_zoom && a_hi >= band.max_zoom;
    if band_covers_actual || actual_covers_band {
        RangeFit::Subrange
    } else {
        RangeFit::Overshoot
    }
}

/// `z{lo}` for a single zoom, `z{lo}-{hi}` for a span.
fn zoom_span(lo: u8, hi: u8) -> String {
    if lo == hi {
        format!("z{lo}")
    } else {
        format!("z{lo}-{hi}")
    }
}

/// The zoom(s) an [`RangeFit::Overshoot`] band's archive genuinely holds but
/// the band's declared range excludes -- real tiles that would be dropped --
/// for the error/warning message.
///
/// Reversed from #495's `missing_zoom_span`: that function reported the
/// zooms the *band* declared beyond the *header*, back when `Overshoot` meant
/// "band wider than archive". #514 redefines `Overshoot` as "archive's
/// actual tiles wider than band" (see [`RangeFit`]), so this reports the
/// other direction -- the archive's actual span outside the band.
fn dropped_zoom_span(band: &Band, actual_min: u8, actual_max: u8) -> String {
    let mut parts = Vec::new();
    if actual_min < band.min_zoom {
        parts.push(zoom_span(actual_min, band.min_zoom - 1));
    }
    if actual_max > band.max_zoom {
        parts.push(zoom_span(band.max_zoom + 1, actual_max));
    }
    parts.join(" and ")
}

/// Validate one band's declared zoom range against its archive's declared
/// range (header widened by `vector_layers`) and its actual tile range (#495, reworked for #514), right
/// after [`BandArchive::open`] has read both. See [`RangeFit`] for the
/// five-way contract this enforces.
///
/// `allow_missing_zooms` downgrades [`RangeFit::Overshoot`] and
/// [`RangeFit::EmptyArchive`] from an error to a warning, for a caller
/// building a deliberately sparse pyramid. It has no effect on
/// [`RangeFit::Disjoint`], which is always an error -- there is no flag that
/// makes an impossible range possible -- nor on [`RangeFit::DeclaredButEmpty`],
/// which is never an error in the first place.
///
/// Returns the classification it accepted, so the merge loop below can tell
/// *why* a band skipped tiles rather than inferring it from the count. See
/// [`log_band_skip`].
fn check_band_zoom_range(
    band: &Band,
    archive: &BandArchive,
    allow_missing_zooms: bool,
    diagnostics: &crate::diagnostics::Diagnostics,
) -> Result<RangeFit, PyramidError> {
    let actual = archive.actual_zoom_range()?;
    // Header widened by the archive's own `vector_layers`: a tylertoo archive's
    // header is its actual tiles, so its declaration (`tiles --min-zoom 0` over
    // tiles at z5-14) lives only in the metadata (#514).
    let declared = archive.declared_zoom_range(actual.is_some());
    let fit = band_archive_range_fit(band, declared, actual);
    match fit {
        RangeFit::Subrange => Ok(fit),
        RangeFit::Disjoint => Err(PyramidError::BandMismatch(format!(
            "band {:?} ({}) declares {} but that archive declares {} (header and \
             vector_layers), entirely outside the band's range; there is no zoom this band \
             could write",
            band.layer,
            crate::input::redact_path(&band.input),
            zoom_span(band.min_zoom, band.max_zoom),
            zoom_span(declared.0, declared.1),
        ))),
        RangeFit::EmptyArchive => {
            if allow_missing_zooms {
                diagnostics.warn(format!(
                    "band {:?} declares {} but {} holds no tiles at all; this band will \
                     contribute nothing (allowed by --allow-missing-zooms)",
                    band.layer,
                    zoom_span(band.min_zoom, band.max_zoom),
                    crate::input::redact_path(&band.input),
                ));
                Ok(fit)
            } else {
                Err(PyramidError::BandMismatch(format!(
                    "band {:?} declares {} but {} holds no tiles at all; pass \
                     --allow-missing-zooms (or set PyramidOptions::allow_missing_zooms) for \
                     a deliberately sparse pyramid",
                    band.layer,
                    zoom_span(band.min_zoom, band.max_zoom),
                    crate::input::redact_path(&band.input),
                )))
            }
        }
        RangeFit::DeclaredButEmpty => {
            diagnostics.warn(format!(
                "band {:?} declares {} but {} holds no tiles in that span (it declares {} \
                 in its header/vector_layers); this band will contribute nothing",
                band.layer,
                zoom_span(band.min_zoom, band.max_zoom),
                crate::input::redact_path(&band.input),
                zoom_span(declared.0, declared.1),
            ));
            Ok(fit)
        }
        RangeFit::Overshoot => {
            // Only reachable when `actual` is `Some` (`EmptyArchive` is
            // matched above), so this unwrap cannot fail.
            let (a_lo, a_hi) = actual.expect("Overshoot implies a non-empty actual range");
            let dropped = dropped_zoom_span(band, a_lo, a_hi);
            if allow_missing_zooms {
                diagnostics.warn(format!(
                    "band {:?} declares {} but {} holds {}; zooms {dropped} will be \
                     silently dropped (allowed by --allow-missing-zooms)",
                    band.layer,
                    zoom_span(band.min_zoom, band.max_zoom),
                    crate::input::redact_path(&band.input),
                    zoom_span(a_lo, a_hi),
                ));
                Ok(fit)
            } else {
                Err(PyramidError::BandMismatch(format!(
                    "band {:?} declares {} but {} holds {}; zooms {dropped} would be \
                     silently dropped; pass --allow-missing-zooms (or set \
                     PyramidOptions::allow_missing_zooms) for a deliberately sparse pyramid",
                    band.layer,
                    zoom_span(band.min_zoom, band.max_zoom),
                    crate::input::redact_path(&band.input),
                    zoom_span(a_lo, a_hi),
                )))
            }
        }
    }
}

/// Fold one band archive's bounds into the running union, or record it in
/// `bands_without_bounds` (and warn) when the archive carried none (#495).
fn track_band_bounds(
    band: &Band,
    archive: &BandArchive,
    union: &mut Option<TileBounds>,
    bands_without_bounds: &mut Vec<String>,
    diagnostics: &crate::diagnostics::Diagnostics,
) {
    match archive.bounds() {
        Some(b) => match union.as_mut() {
            Some(u) => u.expand(&b),
            None => *union = Some(b),
        },
        None => {
            let label = band_label(band);
            diagnostics.warn(format!(
                "band {label}: no usable bounds; excluded from the merged \
                 archive's bounds union"
            ));
            bands_without_bounds.push(label);
        }
    }
}

/// Stamp `writer` with the first band's tile type (MVT or MLT), refusing a
/// later band whose type differs: one header describes every merged tile.
fn agree_tile_type(
    first: &mut Option<TileType>,
    band: &Band,
    archive: &BandArchive,
    writer: &mut StreamingPmtilesWriter,
) -> Result<(), PyramidError> {
    let tile_type = archive.index.header().tile_type;
    match *first.get_or_insert(tile_type) {
        t if t == tile_type => {
            writer.set_tile_type(tile_type);
            Ok(())
        }
        t => Err(PyramidError::BandMismatch(format!(
            "band {}: holds {tile_type:?} tiles but an earlier band holds {t:?}; build every \
             band with the same --tile-format",
            band_label(band)
        ))),
    }
}

/// Log a band's skipped-tile count, keyed on the [`RangeFit`]
/// [`check_band_zoom_range`] accepted it under (#495, corrected for #514).
///
/// Only [`RangeFit::Subrange`] gets the benign "split one archive across
/// several bands" line, and only at `log::info`: that is the documented
/// workflow, where the tiles left behind belong to a sibling band. The other
/// cases, a [`RangeFit::DeclaredButEmpty`] band above all (it drops *every*
/// tile its archive holds), were already warned about, by name, when they were
/// classified. Saying it again here in weaker words would bury the warning.
fn log_band_skip(band: &Band, skipped: usize, fit: RangeFit) {
    if skipped == 0 || fit != RangeFit::Subrange {
        return;
    }
    log::info!(
        "band {:?} ({}): dropped {skipped} tile(s) outside its declared subrange \
         z{}-{}; the archive holds a wider range and this band uses only part of it",
        band.layer,
        crate::input::redact_path(&band.input),
        band.min_zoom,
        band.max_zoom
    );
}

/// When bands share a zoom, an archive's own MVT layer must match its
/// `--band` label, or the merge would write two layers of one name into a
/// tile (#385, MVT §4.1). The `:LAYER` of a pre-tiled band is a label; the
/// layer name inside its tiles is whatever the archive was exported with.
/// An archive whose metadata declares no layers cannot be checked -- that
/// case has already been warned about.
fn check_shared_zoom_layer_labels(
    bands: &[Band],
    archives: &[BandArchive],
) -> Result<(), PyramidError> {
    for (band, archive) in bands.iter().zip(archives) {
        if !archive.layer_ids.is_empty() && archive.layer_ids != [band.layer.as_str()] {
            return Err(PyramidError::BandMismatch(format!(
                "band `{}` ({}) carries layer(s) {:?} but is labelled `{}`; when bands \
                 share zooms the archive's layer must match its label so tiles do not \
                 carry two layers of one name",
                band.layer,
                crate::input::redact_path(&band.input),
                archive.layer_ids,
                band.layer
            )));
        }
    }
    Ok(())
}

/// Refuse a tile id that does not ascend past the last one written (#403).
///
/// A band's directory is archive-supplied and nothing upstream checks its
/// order, yet both merge paths feed the writer in directory order and opt it
/// into #506's clustered check, whose `debug_assert!` a descending add trips.
/// Strictly ascending also rules out a repeat — a run overlapping the next
/// entry, say — which is why neither path keeps a per-tile map.
fn ensure_ascending(last: &mut Option<u64>, id: u64, band: &Band) -> Result<(), PyramidError> {
    if let Some(prev) = last.filter(|&prev| id <= prev) {
        return Err(out_of_order(band, id, prev));
    }
    *last = Some(id);
    Ok(())
}

/// The error for a band directory that lists `id` after `prev` (`id <= prev`).
fn out_of_order(band: &Band, id: u64, prev: u64) -> PyramidError {
    PyramidError::OutOfOrder {
        path: band.input.clone(),
        id,
        prev,
    }
}

/// Prefix an error from walking `path`'s directory with that path. The
/// shared-zoom merge interleaves every band's directory, so an unattributed
/// "tile data past end of archive" names none of the `--band` archives.
fn in_band(path: &Path, e: Error) -> PyramidError {
    Error::at(path, e).into()
}

/// A band's tile bytes, served from a one-slot cache keyed on the byte range.
///
/// A run-length directory entry hands every id of the run the same range, and
/// those ids are adjacent in the merge's id-ordered index, so without this
/// each one costs an identical positioned read. The clone is a memcpy of one
/// compressed tile; the read it replaces is a syscall.
fn read_cached(
    archive: &BandArchive,
    slot: &mut Option<(std::ops::Range<usize>, Vec<u8>)>,
    range: std::ops::Range<usize>,
) -> Result<Vec<u8>, PyramidError> {
    if let Some((cached, bytes)) = slot {
        if *cached == range {
            return Ok(bytes.clone());
        }
    }
    let data = archive.tile(range.clone())?;
    *slot = Some((range, data.clone()));
    Ok(data)
}

/// One layer's entry in a merged archive's `vector_layers`.
///
/// Shared with [`crate::merge`], which unions shard archives' `vector_layers`
/// by the same rules the pyramid merge settled on in #492: same-id layers
/// collapse to one entry spanning `min(minzoom)..=max(maxzoom)` with
/// [`union_fields`]'d fields.
#[derive(Debug, Clone)]
pub(crate) struct LayerMeta {
    pub(crate) id: String,
    pub(crate) minzoom: u8,
    pub(crate) maxzoom: u8,
    /// The input's `fields` object, lifted verbatim from its metadata.
    pub(crate) fields: Value,
    /// The layer's `tilestats` feature count, when known (#821).
    pub(crate) feature_count: Option<u64>,
}

/// Collapse layers sharing an `id` into one entry, and serialize the result
/// as a `vector_layers` array (#492).
///
/// Several inputs may declare the same layer — the pyramid's aggregate bands
/// do, and every shard of one sharded build does — and a client seeing that
/// layer declared twice with conflicting ranges has no way to reconcile them.
/// Zooms widen to the union; fields union with the first type winning a
/// conflict (and saying so).
///
/// Serialized through `serde_json`, not `format!`: a layer id can be a
/// user-supplied name, and a `"` or `\` in one would otherwise break the JSON.
pub(crate) fn vector_layers_json(
    layers: Vec<LayerMeta>,
    diagnostics: &crate::diagnostics::Diagnostics,
) -> Value {
    let mut merged: Vec<LayerMeta> = Vec::new();
    for l in layers {
        match merged.iter_mut().find(|m| m.id == l.id) {
            Some(m) => {
                m.minzoom = m.minzoom.min(l.minzoom);
                m.maxzoom = m.maxzoom.max(l.maxzoom);
                union_fields(&mut m.fields, l.fields, &l.id, diagnostics);
            }
            None => merged.push(l),
        }
    }
    Value::Array(
        merged
            .iter()
            .map(|l| {
                json!({
                    "id": l.id,
                    "minzoom": l.minzoom,
                    "maxzoom": l.maxzoom,
                    "fields": l.fields,
                })
            })
            .collect(),
    )
}

/// One `vector_layers` entry's declared `minzoom`/`maxzoom`, validated.
///
/// Shared by [`crate::merge`] (its layer union and its report's declared
/// range) and the pyramid's [`RangeFit`] classifier (an archive's declared
/// range), so the two read a foreign archive's layer zooms by the same
/// rules. `fallback` is the archive header's own `(min_zoom, max_zoom)`,
/// which `Header::from_bytes` has already range-checked.
///
/// * A key that is absent or not an unsigned integer falls back to the
///   header's value for that end.
/// * A value past [`MAX_TILE_ID_ZOOM`] is not a zoom any PMTiles archive can
///   address (and `as u8` on it would truncate: a `minzoom` of 256 became 0,
///   silently widening a merged layer to the whole pyramid); it falls back
///   to the header's value too, with a warning.
/// * An inverted result (`minzoom > maxzoom`) cannot describe any zoom, so
///   the whole entry falls back to the header's range, with a warning,
///   rather than inverting whatever union it is folded into.
pub(crate) fn layer_zoom_range(
    layer: &Value,
    fallback: (u8, u8),
    path: &Path,
    diagnostics: &crate::diagnostics::Diagnostics,
) -> (u8, u8) {
    let id = layer.get("id").and_then(Value::as_str).unwrap_or("?");
    let zoom = |key: &str, fallback: u8| -> u8 {
        match layer.get(key).and_then(Value::as_u64) {
            Some(v) if v <= u64::from(MAX_TILE_ID_ZOOM) => v as u8,
            Some(v) => {
                diagnostics.warn(format!(
                    "{}: vector_layers[{id:?}].{key} = {v} is not a zoom; using the header's \
                     z{fallback}",
                    crate::input::redact_path(path)
                ));
                fallback
            }
            None => fallback,
        }
    };
    let (lo, hi) = (zoom("minzoom", fallback.0), zoom("maxzoom", fallback.1));
    if lo > hi {
        diagnostics.warn(format!(
            "{}: vector_layers[{id:?}] declares minzoom {lo} > maxzoom {hi}; using the \
             header's {}",
            crate::input::redact_path(path),
            zoom_span(fallback.0, fallback.1)
        ));
        return fallback;
    }
    (lo, hi)
}

/// An archive's *declared* zoom range: its header's range widened by every
/// `vector_layers` entry's (see [`layer_zoom_range`]).
///
/// tylertoo's own writer stamps the header with the tiles
/// actually written, so a declaration wider than the real tiles (#380's
/// `--min-zoom`, #514's `--allow-missing-zooms` band maximum) survives only
/// in `vector_layers`. An externally produced archive can still widen its
/// header instead, so both sources count.
///
/// With `has_tiles` false, a `(0, 0)` range -- header or layer -- is the
/// writer's empty-archive sentinel (a zero-tile tylertoo archive finalizes
/// as z0..z0 in both, whatever it was told to declare), not a claim about
/// z0, so it is left out of the union; `(0, 0)` comes back only when nothing
/// else was declared.
pub(crate) fn declared_zoom_range(
    header: (u8, u8),
    has_tiles: bool,
    layers: impl IntoIterator<Item = (u8, u8)>,
) -> (u8, u8) {
    std::iter::once(header)
        .chain(layers)
        .filter(|&r| has_tiles || r != (0, 0))
        .fold(None, |acc: Option<(u8, u8)>, (lo, hi)| match acc {
            Some((a, b)) => Some((a.min(lo), b.max(hi))),
            None => Some((lo, hi)),
        })
        .unwrap_or((0, 0))
}

/// One band's archive, indexed and parsed exactly once.
///
/// Only the header, the directories and the metadata are held while that band
/// is merged — [`ArchiveIndex`] reads tile bodies by offset as they are
/// copied, so a merge never holds a band's tile data resident (#498).
/// Tiles are handed out by [`BandArchive::for_each_tile`] one at a time, so a
/// run-length entry costs one read rather than N.
struct BandArchive {
    index: ArchiveIndex,
    /// `vector_layers[0].fields`, or `{}` when the metadata has no usable one.
    fields: Value,
    /// Every `vector_layers[*].id` the archive declares — the MVT layer
    /// name(s) actually inside its tiles, as opposed to the label `--band`
    /// gives it. Empty when the metadata has none.
    layer_ids: Vec<String>,
    /// Every `vector_layers` entry's validated `(minzoom, maxzoom)` (see
    /// [`layer_zoom_range`]). Empty when the metadata has none.
    layer_zooms: Vec<(u8, u8)>,
    /// The band layer's `tilestats` feature count, when the metadata has one.
    feature_count: Option<u64>,
}

impl BandArchive {
    /// The band's entry in the merged `vector_layers`.
    fn layer_meta(&self, band: &Band) -> LayerMeta {
        LayerMeta {
            id: band.layer.clone(),
            minzoom: band.min_zoom,
            maxzoom: band.max_zoom,
            fields: self.fields.clone(),
            feature_count: self.feature_count,
        }
    }

    /// Read `path` once: header, directories, metadata and bounds together.
    ///
    /// `label` is the band's own `--band LO-HI:PATH:LAYER` name (or, for a
    /// caller with no such label to check against, an empty string — which
    /// never matches an `id`, so `fields` falls back to `vector_layers[0]`
    /// exactly as before, still with the mismatch warning). It is used only
    /// to pick the right `vector_layers` entry when the archive's metadata
    /// carries several (see [`parse_layers`]).
    fn open(
        path: &Path,
        label: &str,
        diagnostics: &crate::diagnostics::Diagnostics,
    ) -> Result<Self, PyramidError> {
        // Header, directories and metadata — never the tile data. #417's
        // ceilings on the directory walk live inside [`ArchiveIndex::open`], so a
        // hostile band archive is refused there.
        let index = ArchiveIndex::open(path)?;
        let header = index.header();

        // The merged archive declares gzip tile compression. Copying bytes out
        // of an archive that used anything else would mislabel every tile.
        if header.tile_compression != Compression::Gzip {
            return Err(PyramidError::BandMismatch(format!(
                "{}: tile compression is {:?}, but a merged pyramid is written as gzip; \
                 re-tile this band with gzip tiles",
                crate::input::redact_path(path),
                header.tile_compression
            )));
        }
        // The merge concatenates tile bodies at shared zooms, which is only
        // meaningful for vector tiles: two PNGs glued together are not a PNG.
        // An MVT or MLT tile is a sequence of layers, so either concatenates.
        if !matches!(header.tile_type, TileType::Mvt | TileType::Mlt) {
            return Err(PyramidError::BandMismatch(format!(
                "{}: tile type is {:?}, but a pyramid band must hold MVT or MLT tiles",
                crate::input::redact_path(path),
                header.tile_type
            )));
        }
        if index.is_variable_depth() {
            return Err(PyramidError::InvalidConfig(
                crate::InvalidConfigError::VariableDepthArchive {
                    path: path.to_path_buf(),
                    operation: "pyramid",
                },
            ));
        }

        let internal = header.internal_compression;
        let header_zooms = (header.min_zoom, header.max_zoom);
        let parsed = parse_layers(
            index.metadata_raw(),
            internal,
            header_zooms,
            path,
            label,
            diagnostics,
        )?;

        // An archive without tiles writes no count.
        let empty = index
            .tile_id_range()
            .map_err(|e| PyramidError::from(Error::at(path, e)))?
            .is_none();
        Ok(BandArchive {
            index,
            fields: parsed.fields,
            layer_ids: parsed.ids,
            layer_zooms: parsed.zooms,
            feature_count: if empty { Some(0) } else { parsed.count },
        })
    }

    /// The archive's header.
    fn header(&self) -> &Header {
        self.index.header()
    }

    /// The archive's own header bounds, when they describe a real box.
    fn bounds(&self) -> Option<TileBounds> {
        self.index.bounds()
    }

    /// The archive's actual zoom range -- see
    /// [`ArchiveIndex::actual_zoom_range`].
    fn actual_zoom_range(&self) -> Result<Option<(u8, u8)>, PyramidError> {
        self.index
            .actual_zoom_range()
            .map_err(|e| in_band(self.index.path(), e))
    }

    /// The archive's declared zoom range: header widened by its own
    /// `vector_layers` -- see [`declared_zoom_range`]. `has_tiles` is whether
    /// [`Self::actual_zoom_range`] found any tile.
    fn declared_zoom_range(&self, has_tiles: bool) -> (u8, u8) {
        let h = self.header();
        declared_zoom_range(
            (h.min_zoom, h.max_zoom),
            has_tiles,
            self.layer_zooms.iter().copied(),
        )
    }

    /// Hand every addressed tile to `f` as `(z, x, y, still-compressed bytes)`.
    ///
    /// Run-length entries are expanded into individual ids — a band's
    /// numbering is not the merged archive's, which re-derives its own runs.
    /// Every id of a run addresses the same body, and the ids of a run arrive
    /// consecutively, so a one-slot cache keyed on the byte range serves the
    /// whole run from one read: before it, an N-id run cost N `pread`s of the
    /// identical bytes. (The merged writer's dedup cache collapses the run
    /// again on the far side.)
    fn for_each_tile<F>(&self, mut f: F) -> Result<(), PyramidError>
    where
        F: FnMut(u8, u32, u32, &[u8]) -> Result<(), PyramidError>,
    {
        let mut cached: Option<(std::ops::Range<usize>, Vec<u8>)> = None;
        self.for_each_tile_range(|_, z, x, y, range| {
            if !matches!(&cached, Some((r, _)) if *r == range) {
                cached = Some((range.clone(), self.index.read_range(range)?));
            }
            let (_, data) = cached.as_ref().expect("just populated");
            f(z, x, y, data)
        })
    }

    /// Like [`Self::for_each_tile`], but hands out the tile id alongside
    /// `(z, x, y)` and the tile's byte range in the archive instead of the
    /// bytes, so a caller can index tiles across several archives first and
    /// read them later in id order (#385).
    fn for_each_tile_range<F>(&self, mut f: F) -> Result<(), PyramidError>
    where
        F: FnMut(u64, u8, u32, u32, std::ops::Range<usize>) -> Result<(), PyramidError>,
    {
        for tile in self.index.tiles() {
            let t = tile.map_err(|e| in_band(self.index.path(), e))?;
            f(t.id, t.z, t.x, t.y, t.range)?;
        }
        Ok(())
    }

    /// A tile's still-compressed bytes by range (from
    /// [`Self::for_each_tile_range`]).
    fn tile(&self, range: std::ops::Range<usize>) -> Result<Vec<u8>, PyramidError> {
        Ok(self.index.read_range(range)?)
    }
}

/// What [`parse_layers`] lifts out of a band archive's metadata.
struct ParsedLayers {
    /// The matching (or fallback) entry's `fields`, or `{}`.
    fields: Value,
    /// Every `vector_layers[*].id`.
    ids: Vec<String>,
    /// Every entry's validated `(minzoom, maxzoom)`.
    zooms: Vec<(u8, u8)>,
    /// The chosen layer's `tilestats` feature count.
    count: Option<u64>,
}

/// Lift the `vector_layers` entry whose `id` matches `label` — the band's
/// `--band LO-HI:PATH:LAYER` name — and every `vector_layers[*].id`, out of a
/// band archive's JSON metadata.
///
/// Parsed with `serde_json` rather than scanned for `"fields":` and brace
/// counted. The hand-rolled version had two failure modes: its depth counter
/// underflowed on a `}` seen before any `{` (a panic in debug, a wrap and a
/// silent `{}` in release), and it counted braces inside string literals, so a
/// field *named* with a `}` truncated the object into invalid JSON.
///
/// An archive can carry several `vector_layers` entries (the shared-zoom
/// path merges bands of different layers into one file, #385, and a band
/// re-read from a previous pyramid run is exactly such a file). Picking
/// `[0]` unconditionally lifted whichever layer happened to be first,
/// regardless of which one `label` actually names — silently wrong the
/// moment a band's label is not that first entry. `label` is matched
/// against `id` instead; `[0]` is kept only as a last-resort fallback, with
/// a warning naming the mismatch, for the case where nothing matches (e.g. a
/// hand-built archive whose metadata never declared the label at all).
///
/// Also returns every entry's validated `(minzoom, maxzoom)` (see
/// [`layer_zoom_range`], with `header_zooms` as the fallback), which
/// [`RangeFit`] folds into the archive's declared range.
fn parse_layers(
    raw: &[u8],
    internal: Compression,
    header_zooms: (u8, u8),
    path: &Path,
    label: &str,
    diagnostics: &crate::diagnostics::Diagnostics,
) -> Result<ParsedLayers, PyramidError> {
    let plain =
        compression::decompress_capped(raw, internal, MAX_INTERNAL_BYTES).map_err(|error| {
            crate::archive_index::ArchiveError::Metadata {
                path: path.to_path_buf(),
                error,
            }
        })?;
    // Unparseable metadata is not fatal: the band's tiles are still usable,
    // they just end up declaring no field types.
    let parsed: Value = match serde_json::from_slice(&plain) {
        Ok(v) => v,
        Err(e) => {
            diagnostics.warn(format!(
                "{}: metadata is not valid JSON ({e}); merged layer will declare no fields, \
                 and no name, description or attribution is inherited from it",
                crate::input::redact_path(path)
            ));
            return Ok(ParsedLayers {
                fields: json!({}),
                ids: Vec::new(),
                zooms: Vec::new(),
                count: None,
            });
        }
    };
    let layers = parsed.get("vector_layers").and_then(Value::as_array);
    let matching = layers.and_then(|v| {
        v.iter()
            .find(|l| l.get("id").and_then(Value::as_str) == Some(label))
    });
    let chosen = match (matching, layers.and_then(|v| v.first())) {
        (Some(m), _) => Some(m),
        (None, Some(first)) => {
            diagnostics.warn(format!(
                "{}: no vector_layers entry named {label:?}; using {:?} instead \
                 ({} field(s) may not match this band's actual layer)",
                crate::input::redact_path(path),
                first.get("id").and_then(Value::as_str).unwrap_or("?"),
                first
                    .get("fields")
                    .and_then(Value::as_object)
                    .map_or(0, serde_json::Map::len),
            ));
            Some(first)
        }
        (None, None) => None,
    };
    let fields = chosen
        .and_then(|l| l.get("fields"))
        .filter(|f| f.is_object())
        .cloned()
        .unwrap_or_else(|| json!({}));
    let ids = layers
        .map(|v| {
            v.iter()
                .filter_map(|l| l.get("id").and_then(Value::as_str))
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    let zooms = layers
        .map(|v| {
            v.iter()
                .filter(|l| l.is_object())
                .map(|l| layer_zoom_range(l, header_zooms, path, diagnostics))
                .collect()
        })
        .unwrap_or_default();
    let chosen_id = chosen.and_then(|l| l.get("id")).and_then(Value::as_str);
    let count = chosen_id.and_then(|id| tilestats_count(&parsed, id));
    Ok(ParsedLayers {
        fields,
        ids,
        zooms,
        count,
    })
}

/// What a pyramid build produced.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct PyramidReport {
    /// Aggregated diagnostics for this pyramid only.
    pub diagnostics: Vec<crate::diagnostics::Diagnostic>,
    /// Distinct tile ids written to the merged archive.
    pub total_tiles: usize,
    /// `(layer, min_zoom, max_zoom, tiles)` for every band, in merge order:
    /// argument order when bands share a zoom, coarsest band first otherwise
    /// (#404).
    ///
    /// The counts can sum to more than [`Self::total_tiles`] (#403). A tile id
    /// several bands wrote at a shared zoom is one tile in the archive, its
    /// layers concatenated, so it counts once in `total_tiles` but once for
    /// each of those bands here.
    pub per_band_tiles: Vec<(String, u8, u8, usize)>,
    /// Tiles found in a band archive at a zoom outside that band's declared
    /// range, and therefore dropped. Non-zero means the band declares a
    /// subrange of what its archive actually holds (#495) — the documented
    /// way to split one pre-tiled archive across several bands.
    pub skipped: usize,
    /// A label (`"layer (path)"`) for every band whose archive header carried
    /// no usable bounds, and so was excluded from the merged archive's bounds
    /// union (#495). Empty when every band contributed real bounds. When this
    /// is non-empty but not every band's label appears, the missing ones did
    /// contribute; when it names every band, the merged archive's bounds are
    /// left unset entirely (see the "no band archive carried usable bounds"
    /// warning).
    pub bands_without_bounds: Vec<String>,
    /// The publication metadata written to the merged archive: the
    /// overrides over what the band archives carry.
    pub metadata: TilesetMetadata,
    /// The publication fields (`"name"`, `"description"`) the band archives
    /// disagreed on, and which the merged archive therefore leaves out.
    pub metadata_conflicts: Vec<String>,
    /// A label (`"layer (path)"`) for every band whose archive metadata is
    /// not valid JSON, and so passed on no name, description or attribution.
    pub bands_without_metadata: Vec<String>,
}

/// The `pyramid --report` JSON and the Python `pyramid()` dict: one shape for
/// both (#779), with each band as a `{layer, min_zoom, max_zoom, tiles}`
/// object and [`PyramidReport::skipped`] as `skipped_tiles`.
impl serde::Serialize for PyramidReport {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        #[derive(serde::Serialize)]
        struct BandReport<'a> {
            layer: &'a str,
            min_zoom: u8,
            max_zoom: u8,
            tiles: usize,
        }
        #[derive(serde::Serialize)]
        struct Report<'a> {
            diagnostics: &'a [crate::diagnostics::Diagnostic],
            total_tiles: usize,
            bands: Vec<BandReport<'a>>,
            skipped_tiles: usize,
            bands_without_bounds: &'a [String],
            metadata: &'a TilesetMetadata,
            metadata_conflicts: &'a [String],
            bands_without_metadata: &'a [String],
        }
        Report {
            diagnostics: &self.diagnostics,
            total_tiles: self.total_tiles,
            bands: self
                .per_band_tiles
                .iter()
                .map(|(layer, min_zoom, max_zoom, tiles)| BandReport {
                    layer,
                    min_zoom: *min_zoom,
                    max_zoom: *max_zoom,
                    tiles: *tiles,
                })
                .collect(),
            skipped_tiles: self.skipped,
            bands_without_bounds: &self.bands_without_bounds,
            metadata: &self.metadata,
            metadata_conflicts: &self.metadata_conflicts,
            bands_without_metadata: &self.bands_without_metadata,
        }
        .serialize(serializer)
    }
}

/// Knobs for [`merge_bands_with_options`].
#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub struct BandMergeOptions {
    /// Let a pre-tiled band's declared zoom range overshoot what its archive
    /// actually holds (#495) instead of failing. Off matches
    /// [`merge_bands`] exactly. A *disjoint* range (the band and its archive
    /// share no zoom at all) is always an error.
    pub allow_missing_zooms: bool,
    /// The merged archive's `name`, `description` and `attribution`, each
    /// overriding what the band archives carry for that field (`Some("")`
    /// included). An unset field is inherited: one value the bands agree on
    /// is kept, a name or description they disagree on is left out
    /// ([`PyramidReport::metadata_conflicts`]), and every distinct
    /// attribution credit is kept, sorted and joined with `" | "`. A band
    /// that uses only some of its archive's zooms still passes on the
    /// archive's whole credit.
    pub metadata: TilesetMetadata,
    /// Where the merge spools tile bytes before writing the archive.
    /// `None` is the system temporary directory.
    pub spill_dir: Option<PathBuf>,
    /// Shared-zoom combine concurrency: every rayon worker for Speed, at most
    /// eight for Auto, and sequentially on the calling thread for Bounded.
    pub profile: MemoryProfile,
}

with_setters!(BandMergeOptions {
    with_allow_missing_zooms => allow_missing_zooms: bool,
    with_metadata => metadata: TilesetMetadata,
    with_spill_dir => spill_dir: Option<PathBuf>,
    with_profile => profile: MemoryProfile,
});

/// How the one-shot pyramid tiles each GeoParquet band.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
#[cfg_attr(feature = "cli", derive(clap::Args))]
#[non_exhaustive]
pub struct PyramidOptions {
    /// Convert knobs applied to every source band, with the band's own zoom
    /// range substituted for [`ConvertOptions::levels`].
    ///
    /// Defaults to [`ConvertOptions::verbatim`]: a pyramid band is an input
    /// that already *is* the right resolution for the zooms it owns — that is
    /// the whole premise of banding — so generalizing it would re-introduce
    /// the problem the pyramid exists to avoid. Callers that want the ladder
    /// inside a band pass a non-verbatim config.
    #[cfg_attr(feature = "cli", arg(skip = Self::default().convert))]
    pub convert: ConvertOptions,
    /// Export knobs applied to every source band, with the band's own layer
    /// name substituted for [`ExportOptions::layer_name`].
    /// Each `string_properties` column must appear in at least one band.
    /// GeoParquet bands without it omit the option with a warning; pre-tiled
    /// bands keep existing types and warn if the property is not text.
    #[cfg_attr(feature = "cli", arg(skip = Self::default().export))]
    pub export: ExportOptions,
    /// Directory for the per-band intermediates (one overview GeoParquet and
    /// one PMTiles archive per source band, all removed on the way out).
    /// `None` uses the system temp directory.
    #[cfg_attr(feature = "cli", arg(long, value_name = "DIR"))]
    #[cfg_attr(feature = "cli", arg(help = "Directory for temporary per-band files, deleted after the build. Defaults to the system temp directory", long_help = None))]
    pub work_dir: Option<PathBuf>,
    /// Allow a pre-tiled band's declared zoom range to overshoot what its
    /// archive actually holds (#495). Off by default: an overshooting band
    /// declares zooms the archive does not have, and those zooms would
    /// render silently empty — almost always a `--band` range that
    /// disagrees with what the archive was tiled with, so it is a hard
    /// error unless this is set. Has no effect on a *disjoint* range (the
    /// band and archive share no zoom at all), which is always an error —
    /// see [`crate::pyramid::merge_bands_with_options`].
    #[cfg_attr(feature = "cli", arg(long))]
    #[cfg_attr(feature = "cli", arg(help = "Accept a pre-tiled band with fewer zooms than declared. Missing zooms render empty; use only for a sparse pyramid", long_help = None))]
    pub allow_missing_zooms: bool,
    /// The final archive's `name`, `description` and `attribution`, each
    /// overriding what the pre-tiled band archives carry for that field
    /// (`Some("")` included); see [`BandMergeOptions::metadata`] for how an
    /// unset field is inherited.
    ///
    /// This is the only publication metadata `build_pyramid` writes:
    /// [`PyramidOptions::validate`] refuses a set `export.metadata`
    /// ([`ConfigError::OptionIgnored`](crate::overview::config::ConfigError::OptionIgnored)),
    /// so a GeoParquet band's intermediate archive carries none and passes
    /// none on.
    #[cfg_attr(feature = "cli", arg(skip = Self::default().metadata))]
    pub metadata: TilesetMetadata,
    /// Numeric aggregates for every cell band; requires a cell band.
    /// Each `COL:OP` writes a Float64 column named `COL`, with `OP` one of
    /// `sum`, `min`, `max`, `mean`.
    #[serde(
        rename = "accumulate_attributes",
        with = "crate::overview::config::accumulation"
    )]
    #[cfg_attr(feature = "cli", arg(long = "accumulate-attribute", id = "accumulate_attributes", value_name = "COL:OP", value_parser = crate::overview::convert::parse_accumulate))]
    #[cfg_attr(feature = "cli", arg(help = "Aggregate a numeric column in every cell band as COL:OP, where OP is sum, min, max, or mean (repeatable). Requires a cell band. With `--cell-column` and `h3` or `a5`, use `pct_area:pct_cell` to aggregate child-cell area percentages as `sum(value * child area) / parent area`", long_help = None))]
    pub accumulate: Vec<crate::overview::cluster::AccumulateSpec>,
    /// Category counts applied to every cell band; requires a cell band.
    /// Writes `COL:label` columns for the top categories plus `other`, ranked
    /// as in tiles' `--cluster-categories`; zero counts are null.
    #[cfg_attr(feature = "cli", arg(long, value_name = "COL"))]
    #[cfg_attr(feature = "cli", arg(help = "Count a string column's values in every cell band as COL:label columns (up to 100 values plus 'other'). Requires a cell band; ranks categories as in tiles", long_help = None))]
    pub cluster_categories: Option<String>,
    /// The column of cell ids in an input that is already a table of cells,
    /// for every cell band (#945). Rows roll up by id to their cell's
    /// ancestors, and the geometry is not read. The ids are the band's
    /// system's, all of one resolution: H3, S2 and A5 tokens or 64-bit
    /// integers, or `res/x/y` grid cells. The tiles keep the column's name
    /// in place of `cell`, with the ids as tokens.
    #[cfg_attr(feature = "cli", arg(long, value_name = "COL"))]
    #[cfg_attr(feature = "cli", arg(help = "Read all cell-band inputs as cell tables with IDs in this column; geometry is not needed. IDs must share the band's system and one resolution. Accepts string tokens, 64-bit integers, or grid 'res/x/y' strings. Null IDs are skipped with a warning. Tiles retain the column as string tokens; finer zooms draw input cells", long_help = None))]
    pub cell_column: Option<String>,
    /// The integer column that says how many features each input row stands
    /// for, for every cell band (#945). The count is its sum, under its own
    /// name in place of `point_count`; `mean` and the category counts are
    /// weighted by it. A null counts as 0.
    #[cfg_attr(feature = "cli", arg(long, value_name = "COL"))]
    #[cfg_attr(feature = "cli", arg(help = "Use this integer column as row weights in all cell bands. Null means 0; negative values fail. Counts sum weights and retain the column's name in tiles. Weights affect mean and category counts, not sum, min, or max. Works without --cell-column", long_help = None))]
    pub weight_column: Option<String>,
}

with_setters!(PyramidOptions {
    with_convert => convert: ConvertOptions,
    with_export => export: ExportOptions,
    with_work_dir => work_dir: Option<PathBuf>,
    with_allow_missing_zooms => allow_missing_zooms: bool,
    with_metadata => metadata: TilesetMetadata,
    with_accumulate => accumulate: Vec<crate::overview::cluster::AccumulateSpec>,
    with_cluster_categories => cluster_categories: Option<String>,
    with_cell_column => cell_column: Option<String>,
    with_weight_column => weight_column: Option<String>,
});

impl Default for PyramidOptions {
    fn default() -> Self {
        Self {
            convert: ConvertOptions::default().verbatim(),
            // Every feature of an aggregate band must be drawn, so the default
            // per-tile size valve — which sheds features to fit a byte budget
            // — is off on both caps, matching `tiles --verbatim` (#761).
            export: ExportOptions::default().verbatim(),
            work_dir: None,
            allow_missing_zooms: false,
            metadata: TilesetMetadata::default(),
            accumulate: Vec::new(),
            cluster_categories: None,
            cell_column: None,
            weight_column: None,
        }
    }
}

/// Export fields [`build_pyramid`] substitutes per band, or does not use,
/// for [`check_ignored_export_fields`], with why. A band's export cannot
/// honour any of them.
const PYRAMID_IGNORED_EXPORT_FIELDS: [(ExportField, &str); 5] = [
    (
        ExportField::LayerName,
        "each band's layer comes from its --band spec",
    ),
    (
        ExportField::MinZoom,
        "each band declares its own --band zoom range",
    ),
    (
        ExportField::TileRange,
        "a pyramid band is not a shard; tile each band whole",
    ),
    (
        ExportField::ZoomCeiling,
        "a pyramid band is not a shard; each band's --band range bounds its zooms",
    ),
    (
        ExportField::Metadata,
        "the output's name, description and attribution are PyramidOptions::metadata",
    ),
];

impl PyramidOptions {
    /// The defaults for a build that tiles its GeoParquet bands verbatim
    /// (`generalize: false`, [`PyramidOptions::default`]) or through the
    /// normal generalization ladder (`--generalize`). Neither puts a size
    /// cap on a band unless one is asked for (#761).
    pub fn new(generalize: bool) -> Self {
        let mut options = Self::default();
        if generalize {
            options.convert = ConvertOptions::default();
        }
        options
    }

    /// Check every option rule that needs no band (#779): the convert and
    /// export knobs every band runs with, and the export fields a band's
    /// export cannot honour (its layer, zoom range and the archive's
    /// metadata come from elsewhere; a band is never a shard).
    /// [`build_pyramid`] runs this first.
    ///
    /// # Errors
    ///
    /// [`PyramidError::Config`], or [`PyramidError::InvalidConfig`] for a convert knob.
    /// Validate these options and return the immutable engine configuration.
    #[doc(hidden)]
    pub fn validate(
        &self,
    ) -> Result<crate::overview::config::ValidatedConfig<'_, Self>, PyramidError> {
        crate::overview::config::validate_pyramid(self)
    }

    pub(crate) fn check(&self) -> Result<(), PyramidError> {
        // #876: the pure resource rules before `check_work_dir`'s probe
        // file. The export's resources are the run's; each band's convert
        // takes them (`tile_source_band`), so convert's own must stay unset.
        crate::overview::config::check_run_resources(
            self.export.workers,
            self.export.memory_limit,
        )?;
        if self.convert.workers.is_some() || self.convert.memory_limit.is_some() {
            return Err(crate::overview::config::ConfigError::InvalidSpec {
                option: "convert.workers / convert.memory_limit",
                message: "a pyramid's worker count and memory limit are \
                          PyramidOptions::export's workers and memory_limit; leave the \
                          convert's unset"
                    .to_string(),
            }
            .into());
        }
        crate::overview::config::check_work_dir(self.work_dir.as_deref())?;
        self.metadata
            .check_size()
            .map_err(crate::overview::config::ConfigError::MetadataTooLarge)?;
        // Before the export's own checks, which would name an export option
        // the bands' verbatim defaults turn off.
        if self.export.variable_depth {
            return Err(
                crate::overview::config::ConfigError::VariableDepthConflict {
                    conflict: "pyramid bands".to_string(),
                }
                .into(),
            );
        }
        self.export.check()?;
        self.convert.check().map_err(|e| {
            PyramidError::InvalidConfig(crate::InvalidConfigError::BandConvertOptions(Box::new(e)))
        })?;
        check_ignored_export_fields(&self.export, "pyramid", &PYRAMID_IGNORED_EXPORT_FIELDS)?;
        crate::overview::cells::check_rollup_columns(self.cell_rollup())?;
        Ok(())
    }

    /// What every cell band rolls up.
    fn cell_rollup(&self) -> CellRollup<'_> {
        CellRollup {
            accumulate: &self.accumulate,
            categories: self.cluster_categories.as_deref(),
            cell_column: self.cell_column.as_deref(),
            weight_column: self.weight_column.as_deref(),
            resolution: None,
        }
    }
}

/// What a pyramid of `bands` reads and writes.
#[must_use]
pub fn path_roles(bands: &[Band], output: &Path) -> crate::path_roles::PathRoles {
    let roles = crate::path_roles::PathRoles::default().archive("OUTPUT", output);
    bands.iter().fold(roles, |roles, band| {
        let input = crate::TilesInput::Path(band.input.clone());
        roles.input_of("--band", &input)
    })
}

/// Build a pyramid in one shot: tile every GeoParquet band into its own zoom
/// range, then merge the results with any already-tiled bands (#345).
///
/// This is the form the issue asks for —
/// `--band "0-5:cells_r5.parquet:aggregate"` — and it is deliberately thin:
/// each source band runs the ordinary convert → export chain restricted to its
/// zoom range, and [`merge_bands`] stitches the archives by tile id. Bands of
/// the same layer must not share a zoom; bands in different layers may, and at
/// a shared zoom the tile's layers are concatenated (tiles only one band wrote
/// pass through untouched).
///
/// Bands may mix kinds freely: a band pointing at a PMTiles archive is used
/// as-is (the two-step form), one pointing at anything else is tiled here.
/// [`classify_band_input`] decides, by content.
///
/// Intermediates live in `work_dir` and are removed whether the build succeeds
/// or fails.
///
/// # Errors
///
/// Returns an error if the bands are invalid, if a band's input cannot be
/// classified, converted, or exported, or if the merge fails.
pub fn build_pyramid(
    bands: &[Band],
    output: &Path,
    opts: &PyramidOptions,
) -> Result<PyramidReport, PyramidError> {
    let config = opts.validate()?;
    let report = build_pyramid_validated(bands, output, &config)?;
    crate::diagnostics::Diagnostics::log_reduced(&report.diagnostics);
    Ok(report)
}

fn build_pyramid_validated(
    bands: &[Band],
    output: &Path,
    config: &crate::overview::config::ValidatedConfig<'_, PyramidOptions>,
) -> Result<PyramidReport, PyramidError> {
    let diagnostics = &crate::diagnostics::Diagnostics::default();
    let opts = config.options();
    // Validates every band up front, including (#482) that none names a
    // remote `.pmtiles` archive — pure string work, so it is cheap to run for
    // every band before any band is tiled, rather than interleaved with
    // tiling below where a late band's bad input would only surface after
    // every earlier band had already converted.
    validate_bands_with_diagnostics(bands, diagnostics)?;
    path_roles(bands, output).check()?;
    // #452: the archive is created only after every band is tiled and
    // merged; an unwritable output must not cost all of that first.
    crate::atomic_output::check_writable(output)?;

    // Classified once, here, and reused below for the tiling loop: a band
    // that is about to be tiled loses the filename it was declared with —
    // `tiled` below replaces its `input` with a randomly-named temp archive
    // — so `implicit_layer_overlaps`'s file-stem heuristic can no longer see
    // it once that happens. Any overlapping pair with a to-be-tiled band on
    // either side has to be warned about now, from the pre-conversion
    // `bands`, or it is silently lost. Pairs where BOTH bands are already
    // archives keep their real filenames in `tiled` unchanged, so
    // `merge_bands`'s own check (below, via its `pub` entry point for
    // library callers too) catches those — warning about them here as well
    // would repeat the same finding twice.
    let kinds: Vec<BandSource> = bands
        .iter()
        .map(|b| classify_band_input_with_diagnostics(&b.input, diagnostics))
        .collect();
    let source_involved: Vec<(String, String)> = implicit_overlap_pairs(bands)
        .into_iter()
        .filter(|&(i, j)| kinds[i] == BandSource::Source || kinds[j] == BandSource::Source)
        .map(|(i, j)| (bands[i].layer.clone(), bands[j].layer.clone()))
        .collect();
    warn_pairs(&source_involved, diagnostics);

    check_cell_bands(bands, &kinds, opts, diagnostics)?;

    // #514: validate every pre-tiled Archive band's declared zoom range now,
    // before any Source band below is tiled. The equivalent check inside
    // `merge_bands_with_options` runs only after every GeoParquet band has been
    // converted and exported, too late for a typo'd `--band` range.
    //
    // KNOWN DUPLICATED I/O (#527 review): `BandArchive::open` reads the
    // root directory, walks *every* leaf directory and parses the metadata,
    // so for a deep archive it is megabytes of directory, expanded into an
    // entry per tile run — and `merge_bands_with_options` opens the same
    // archives again moments later, because a direct `merge_bands` caller
    // that never goes through `build_pyramid` must get the same check.
    //
    // The handle is deliberately dropped rather than threaded into the
    // merge. Keeping it would hold every band's expanded directory resident
    // for the whole tiling phase, and the disjoint-zoom merge path below
    // opens one band at a time on purpose (#498). Paying one extra directory walk
    // per Archive band is the cheaper half of that trade — it is bounded by
    // the directories alone, never the tile bodies, and it buys failing
    // before any band is converted or any tile is read.
    // The properties the bands not tiled from their own columns hold.
    let mut held: BTreeSet<String> = BTreeSet::new();
    let mut tiled_with = vec![BTreeSet::new(); bands.len()];
    for ((band, kind), has) in bands.iter().zip(&kinds).zip(&mut tiled_with) {
        if *kind == BandSource::Archive {
            *has = check_archive_band(band, opts, diagnostics)?;
            held.extend(has.iter().cloned());
        }
    }

    // The publication metadata too: credits from the archive bands that
    // cannot fit an archive's metadata fail here rather than after every
    // source band has been tiled. The merge resolves it again, and logs it,
    // from the archives it actually reads.
    let mut collector = MetadataCollector::new(&opts.metadata);
    for (band, kind) in bands.iter().zip(&kinds) {
        if *kind == BandSource::Archive {
            collect_band_metadata(&mut collector, band)?;
        }
    }
    collector.resolve().map_err(|message| {
        PyramidError::InvalidConfig(crate::InvalidConfigError::MetadataTooLarge { message })
    })?;

    // #949: the export's columns too, from each GeoParquet band's footer. A
    // cell band takes only the names its tables hold.
    let exports = band_exports(bands, &kinds, &tiled_with, opts, &mut held, diagnostics)?;

    // Keeps every intermediate alive for the merge and unlinks them on drop —
    // including the early-return paths below. TempPaths, not open
    // NamedTempFiles: convert and export publish by renaming a sibling over
    // the path, which Windows refuses while a handle to it is open (#678).
    let mut scratch: Vec<Reserved> = Vec::new();
    let mut tiled: Vec<Band> = Vec::with_capacity(bands.len());
    let mut joint_sources = Vec::with_capacity(bands.len());
    let shared_zooms = shared_cap_zooms(bands, &opts.export);

    for (i, ((band, kind), export)) in bands.iter().zip(&kinds).zip(&exports).enumerate() {
        if *kind == BandSource::Archive {
            log::info!(
                "[pyramid] z{}-{} layer {:?}: using the pre-tiled archive {}",
                band.min_zoom,
                band.max_zoom,
                band.layer,
                crate::input::redact_path(&band.input),
            );
            tiled.push(band.clone());
            joint_sources.push(Vec::new());
            continue;
        }

        log::info!(
            "[pyramid] z{}-{} layer {:?}: tiling {}{}",
            band.min_zoom,
            band.max_zoom,
            band.layer,
            redact_query(&band.input.to_string_lossy()),
            if opts.convert.is_verbatim() {
                " (verbatim)"
            } else {
                ""
            },
        );

        let named = |suffix: &str| -> Result<Reserved, PyramidError> {
            crate::atomic_output::reserve_path(
                "tylertoo-pyramid-",
                suffix,
                opts.work_dir.as_deref(),
            )
            .map_err(|error| PyramidError::BandWorkFile {
                layer: band.layer.clone(),
                error,
            })
        };
        let later = &exports[i + 1..];
        let tile = |input: &Path,
                    (lo, hi): (u8, u8),
                    convert: &ConvertOptions,
                    export: &ExportOptions,
                    held: &mut BTreeSet<String>| {
            tile_source_band(
                input,
                band,
                (lo, hi),
                convert,
                opts,
                diagnostics,
                SourceBandWork {
                    named: &named,
                    shared_zooms: &shared_zooms,
                    export,
                    held,
                    later,
                },
            )
        };

        let range = (band.min_zoom, band.max_zoom);
        let (archive, retained) = match band.cells {
            None => tile(&band.input, range, &opts.convert, export, &mut held)?,
            Some(system) => {
                // #332: one cell table per zoom, or one for the zooms that
                // share a fixed resolution, each tiled verbatim at its own
                // zooms, then stitched into the band's one archive.
                let (spans, drawn) = match band.cell_resolution {
                    Some(_) => (vec![range], (band.max_zoom, band.max_zoom)),
                    None => (
                        (band.min_zoom..=band.max_zoom).map(|z| (z, z)).collect(),
                        range,
                    ),
                };
                let tables = (spans.iter())
                    .map(|_| named(".parquet"))
                    .collect::<Result<Vec<_>, _>>()?;
                let paths: Vec<&Path> = tables.iter().map(|t| &**t).collect();
                let rollup = crate::overview::cells::CellRollup {
                    resolution: band.cell_resolution,
                    ..opts.cell_rollup()
                };
                let resources = cell_resources(opts);
                let source = crate::input_set::ConvertSource::resolve_path(&band.input)
                    .map_err(|e| PyramidError::band_convert(band.layer.clone(), e.into()))?;
                crate::overview::cells::write_cell_tables(
                    &source,
                    None,
                    system,
                    drawn,
                    rollup,
                    &paths,
                    &resources,
                    diagnostics,
                )
                .map_err(|error| PyramidError::band_convert(band.layer.clone(), error))?;
                let verbatim = resources.for_cell_table();
                let mut names = BTreeSet::new();
                let exports = (tables.iter())
                    .map(|table| cell_table_export(table, &band.layer, export, &mut names))
                    .collect::<Result<Vec<_>, _>>()?;
                if let FeatureOrder::Column { name, .. } = &export.feature_order {
                    if !names.contains(name) {
                        diagnostics.once(Diagnostic::FeatureOrderColumnAbsent {
                            count: 1,
                            name: name.clone(),
                            layer: band.layer.clone(),
                            available: names.iter().cloned().collect(),
                        });
                    }
                }
                held.append(&mut names);
                cells_lack(band, export, &exports, &held, later, diagnostics)?;
                let mut zooms = Vec::with_capacity(tables.len());
                for ((&span, table), export) in spans.iter().zip(&tables).zip(&exports) {
                    zooms.push((span, tile(table, span, &verbatim, export, &mut held)?));
                }
                drop(tables);
                let parts: Vec<Band> = zooms
                    .iter()
                    .map(|((lo, hi), (a, _))| {
                        Band::new(a.to_path_buf(), band.layer.clone(), *lo, *hi)
                    })
                    .collect();
                let archive = named(".pmtiles")?;
                diagnostics.extend(merge_bands(&parts, &archive)?.diagnostics);
                let retained = zooms
                    .into_iter()
                    .flat_map(|(_, (_, retained))| retained)
                    .collect();
                (archive, retained)
            }
        };
        tiled.push(Band::new(
            archive.to_path_buf(),
            band.layer.clone(),
            band.min_zoom,
            band.max_zoom,
        ));
        let (paths, sources): (Vec<_>, Vec<_>) = retained.into_iter().unzip();
        joint_sources.push(sources);
        scratch.extend(paths);
        // The archive and its overviews must outlive the merge.
        scratch.push(archive);
    }

    let mut report = merge_bands_with_sources(
        &tiled,
        output,
        &BandMergeOptions {
            allow_missing_zooms: opts.allow_missing_zooms,
            profile: opts.export.profile,
            metadata: opts.metadata.clone(),
            spill_dir: opts
                .export
                .spill_dir
                .clone()
                .or_else(|| opts.work_dir.clone()),
        },
        &opts.export,
        &joint_sources,
        &shared_zooms,
        None,
    )?;
    drop(scratch);
    diagnostics.extend(report.diagnostics);
    report.diagnostics = diagnostics.snapshot();
    Ok(report)
}

/// The rules of cell bands that need the whole band set (#332).
fn check_cell_bands(
    bands: &[Band],
    kinds: &[BandSource],
    opts: &PyramidOptions,
    diagnostics: &crate::diagnostics::Diagnostics,
) -> Result<(), PyramidError> {
    // #332: the rollups are a cell band's, and a cell band aggregates a
    // GeoParquet source, never an archive.
    if bands.iter().all(|b| b.cells.is_none()) && opts.cell_rollup().names_columns() {
        return Err(PyramidError::Bands(
            "--accumulate-attribute, --cluster-categories, --cell-column and \
             --weight-column apply to cell bands \
             (LO-HI:SYSTEM:INPUT[:LAYER]), and no band is one"
                .to_string(),
        ));
    }
    if bands.iter().any(|b| b.cells.is_some())
        && (opts.convert.filter.is_some() || opts.convert.bbox.is_some())
    {
        return Err(PyramidError::Bands(
            "a cell band counts every feature of its input: it does not take the \
             convert options' filter or bbox"
                .to_string(),
        ));
    }
    for (band, kind) in bands.iter().zip(kinds) {
        if band.cells.is_some() && *kind == BandSource::Archive {
            return Err(PyramidError::Bands(format!(
                "band {}: a cell band aggregates a GeoParquet source, not a PMTiles archive",
                band_label(band)
            )));
        }
        let pct = (opts.accumulate.iter())
            .find(|spec| spec.op == crate::overview::cluster::AccumulateOp::PctCell);
        if let (Some(system), Some(spec)) = (band.cells, pct) {
            if !system.has_area() {
                return Err(PyramidError::Bands(format!(
                    "band {}: --accumulate-attribute {}:pct_cell needs h3 or a5 cells, not {}",
                    band_label(band),
                    spec.column,
                    system.name()
                )));
            }
        }
        let (Some(system), Some(res)) = (band.cells, band.cell_resolution) else {
            continue;
        };
        let finest = |zoom| system.finest_drawn(zoom, opts.export.extent);
        if res > finest(band.min_zoom) {
            let whole = (band.min_zoom..=band.max_zoom).find(|&z| res <= finest(z));
            diagnostics.warn(format!(
                "band {}: {}@{res} cells can be too small to draw {}, and tiles leave out \
                 those that are; use a resolution of at most {} for z{}",
                band_label(band),
                system.name(),
                whole.map_or("at its zooms".to_string(), |z| format!("below z{z}")),
                finest(band.min_zoom),
                band.min_zoom,
            ));
        }
    }
    Ok(())
}

/// Check that a pre-tiled `band` can join the merge, and return its
/// properties, warning about each `--string-property` it holds as another
/// type, which the merge copies as it is (#953), and each
/// `--property-min-zoom` that would leave one out of it (#794).
fn check_archive_band(
    band: &Band,
    opts: &PyramidOptions,
    diagnostics: &crate::diagnostics::Diagnostics,
) -> Result<BTreeSet<String>, PyramidError> {
    let archive = BandArchive::open(&band.input, &band.layer, diagnostics)?;
    check_band_zoom_range(band, &archive, opts.allow_missing_zooms, diagnostics)?;
    // Before any band is tiled, which would otherwise be wasted on
    // a merge that refuses the mix.
    let tile_type = archive.index.header().tile_type;
    if tile_type != opts.export.tile_format.tile_type() {
        return Err(PyramidError::BandMismatch(format!(
            "band {}: holds {tile_type:?} tiles, but --tile-format is {}",
            band_label(band),
            opts.export.tile_format
        )));
    }
    let fields = archive.fields.as_object().into_iter();
    let has = fields.flat_map(|fields| fields.keys().cloned()).collect();
    for name in &opts.export.string_properties {
        let kept = archive.fields.get(name).map(field_type_str);
        if let Some(kept) = kept.filter(|ty| ty != "String") {
            diagnostics.once(Diagnostic::StringPropertyNotApplied {
                count: 1,
                name: name.clone(),
                band: band_label(band),
                kept: Some(kept),
            });
        }
    }
    for rule in &opts.export.property_min_zooms {
        if band.min_zoom < rule.zoom && archive.fields.get(&rule.name).is_some() {
            diagnostics.once(Diagnostic::PropertyMinZoomNotApplied {
                count: 1,
                name: rule.name.clone(),
                band: band_label(band),
            });
        }
    }
    Ok(has)
}

fn quoted(names: &BTreeSet<String>) -> String {
    let names: Vec<String> = names.iter().map(|name| format!("{name:?}")).collect();
    names.join(", ")
}

/// A `--string-property` that no band writes, beside the properties `held`.
fn unknown_string_property(name: &str, layer: &str, held: &BTreeSet<String>) -> PyramidError {
    PyramidError::BandExport {
        layer: layer.to_string(),
        error: ExportError::UnknownStringProperty {
            name: name.to_string(),
            available: quoted(held),
        },
    }
}

/// A `--property-min-zoom` rule that no band applies (#794).
fn unknown_rule(name: &str, layer: &str, available: String) -> PyramidError {
    PyramidError::BandExport {
        layer: layer.to_string(),
        error: ExportError::UnknownPropertyMinZoom {
            name: name.to_string(),
            available,
        },
    }
}

/// The warning that `band` is tiled without the `--string-property` `name`.
/// It gives the zooms: two bands of one file can differ in what they hold.
fn band_lacks(name: &str, band: &Band) -> Diagnostic {
    let (lo, hi) = (band.min_zoom, band.max_zoom);
    Diagnostic::StringPropertyNotApplied {
        count: 1,
        name: name.to_string(),
        band: format!("{} z{lo}-{hi}", band_label(band)),
        kept: None,
    }
}

/// Whether a band other than the one being tiled writes the property `name`
/// of a `--string-property` or `--property-min-zoom`, or still may: one
/// tiled before `later` `held` it, or one of the `later` exports asks for it.
fn may_be_held(name: &str, held: &BTreeSet<String>, later: &[ExportOptions]) -> bool {
    let asks = |export: &ExportOptions| {
        let rules = export.property_min_zooms.iter().map(|rule| &rule.name);
        export
            .string_properties
            .iter()
            .chain(rules)
            .any(|n| n == name)
    };
    held.contains(name) || later.iter().any(asks)
}

/// Warn of each `--string-property` of `export` that no table of the cell
/// `band` has, as its `tables` export, or refuse a name of it or of a
/// `--property-min-zoom` that no other band can have.
fn cells_lack(
    band: &Band,
    export: &ExportOptions,
    tables: &[ExportOptions],
    held: &BTreeSet<String>,
    later: &[ExportOptions],
    diagnostics: &crate::diagnostics::Diagnostics,
) -> Result<(), PyramidError> {
    for rule in &export.property_min_zooms {
        if !may_be_held(&rule.name, held, later) {
            return Err(unknown_rule(&rule.name, &band.layer, quoted(held)));
        }
    }
    for name in &export.string_properties {
        if !may_be_held(name, held, later) {
            return Err(unknown_string_property(name, &band.layer, held));
        }
        if !tables.iter().any(|t| t.string_properties.contains(name)) {
            diagnostics.once(band_lacks(name, band));
        }
    }
    Ok(())
}

/// The options each band exports with, refusing one that names a column a
/// GeoParquet band will not have, before any band is tiled (#949). A
/// `--feature-order` column a band lacks is not one: its export warns. Nor is
/// a `--string-property` that another band writes: a band without it is
/// tiled without the option, with a warning (#953). A `--property-min-zoom`
/// rule needs one band that has its property; the others have nothing to
/// withhold.
///
/// Each band's options keep the `--string-property` names it may write. The
/// data settles some, a `COL:value` count or `coalesced_count`, so the build
/// checks them again as each band is tiled ([`may_be_held`]). `held` has the
/// properties of the pre-tiled bands, and gains the cell bands' fixed ones;
/// `tiled_with` has the former by band.
fn band_exports(
    bands: &[Band],
    kinds: &[BandSource],
    tiled_with: &[BTreeSet<String>],
    opts: &PyramidOptions,
    held: &mut BTreeSet<String>,
    diagnostics: &crate::diagnostics::Diagnostics,
) -> Result<Vec<ExportOptions>, PyramidError> {
    let export = ExportOptions {
        top_zoom: bands.iter().map(|b| b.max_zoom).max(),
        ..opts.export.clone()
    };
    let rollup = opts.cell_rollup();
    // A lone band's own read fails as early.
    if bands.len() > 1 && rollup.names_columns() {
        let mut seen = BTreeSet::new();
        for band in (bands.iter()).filter(|b| b.cells.is_some() && seen.insert(&b.input)) {
            crate::input_set::ConvertSource::resolve_path(&band.input)
                .map_err(Into::into)
                .and_then(|source| crate::overview::cells::check_input(&source, rollup))
                .map_err(|e| PyramidError::band_convert(band.layer.clone(), e))?;
        }
    }
    let mut exports = vec![export; bands.len()];
    let names = &opts.export.string_properties;
    let rules = &opts.export.property_min_zooms;
    if opts.export.feature_id.is_none()
        && names.is_empty()
        && rules.is_empty()
        && opts.export.properties.is_identity()
    {
        return Ok(exports);
    }
    let mut absent: Vec<(&str, &Band, PyramidError)> = Vec::new();
    // What a GeoParquet band that lacks a rule's property has.
    let mut properties = None;
    for ((band, kind), export) in bands.iter().zip(kinds).zip(&mut exports) {
        if *kind == BandSource::Archive {
            export.string_properties.clear();
            export.property_min_zooms.clear();
            continue;
        }
        if band.cells.is_some() {
            export.string_properties.retain(|name| rollup.holds(name));
            export
                .property_min_zooms
                .retain(|rule| rollup.holds(&rule.name));
            held.extend(rollup.fixed_columns().map(str::to_string));
            continue;
        }
        let source = crate::input_set::ConvertSource::resolve_path(&band.input)
            .map_err(|e| PyramidError::band_convert(band.layer.clone(), e.into()))?;
        let check = |export: &ExportOptions| {
            crate::overview::export::check_columns(
                &source,
                &opts.convert,
                export,
                crate::overview::export::AbsentOrder::Warn,
            )
            .map_err(|error| PyramidError::band_convert(band.layer.clone(), error))
        };
        let failed = |error| PyramidError::BandExport {
            layer: band.layer.clone(),
            error,
        };
        export.string_properties.clear();
        loop {
            match check(export)? {
                Ok(()) => break,
                Err(ExportError::UnknownPropertyMinZoom { name, available }) => {
                    export.property_min_zooms.retain(|rule| rule.name != name);
                    properties.get_or_insert(available);
                }
                Err(error) => return Err(failed(error)),
            }
        }
        let mut kept = Vec::new();
        for name in names {
            export.string_properties = vec![name.clone()];
            match check(export)? {
                // The check passes over a category count, whatever the
                // selection does with it.
                Ok(()) if !export.properties.keeps(name) => {
                    return Err(failed(ExportError::PropertyRequiredByKnob {
                        name: name.clone(),
                        knob: "--string-property".to_string(),
                    }));
                }
                Ok(()) => kept.push(name.clone()),
                Err(error @ ExportError::UnknownStringProperty { .. }) => {
                    absent.push((name, band, failed(error)));
                }
                Err(error) => return Err(failed(error)),
            }
        }
        export.string_properties = kept;
    }
    let unheld = names.iter().find(|name| !may_be_held(name, held, &exports));
    if let Some(name) = unheld {
        return Err(
            match absent.iter().position(|(absent, ..)| absent == name) {
                Some(i) => absent.swap_remove(i).2,
                None => unknown_string_property(name, &bands[0].layer, held),
            },
        );
    }
    for (name, band, _) in absent {
        diagnostics.once(band_lacks(name, band));
    }
    let unheld = |rule: &&PropertyMinZoom| !may_be_held(&rule.name, held, &exports);
    if let Some(rule) = rules.iter().find(unheld) {
        let available = properties.unwrap_or_else(|| quoted(held));
        return Err(unknown_rule(&rule.name, &bands[0].layer, available));
    }
    let ends = bands.iter().zip(tiled_with).zip(&exports);
    let ends: Vec<_> = ends
        .map(|((band, whole), export)| RuledBand {
            of: (&band.layer, band.cells.is_some()),
            end: band.max_zoom,
            label: band_label(band),
            rules: &export.property_min_zooms,
            whole: Some(whole),
        })
        .collect();
    warn_rules_cut_short(&ends, diagnostics);
    Ok(exports)
}

/// The caller's resource settings for a cell band; the cell tables need no
/// others.
fn cell_resources(opts: &PyramidOptions) -> ConvertOptions {
    let c = &opts.convert;
    ConvertOptions {
        // #801: one memory profile governs the band, as in `tile_source_band`.
        profile: opts.export.profile,
        workers: opts.export.workers,
        memory_limit: opts.export.memory_limit,
        in_flight_batches: c.in_flight_batches,
        read_workers: c.read_workers,
        spill_dir: c.spill_dir.clone(),
        remote_staging: c.remote_staging,
        ..ConvertOptions::default()
    }
}

/// The options the cell table at `table` exports with: the run's, less
/// what names a column the table does not hold
/// ([`crate::overview::cells::cell_table_export`]). Adds the table's
/// properties to `held`.
fn cell_table_export(
    table: &Path,
    layer: &str,
    export: &ExportOptions,
    held: &mut BTreeSet<String>,
) -> Result<ExportOptions, PyramidError> {
    let columns = crate::input_set::ConvertSource::resolve_path(table)
        .and_then(|table| table.schema())
        .map_err(|e| PyramidError::band_convert(layer.to_string(), e.into()))?;
    let names = columns.fields().iter().map(|field| field.name());
    held.extend(
        names
            .filter(|name| *name != crate::resolved_schema::DEFAULT_GEOMETRY_COLUMN)
            .cloned(),
    );
    Ok(crate::overview::cells::cell_table_export(export, &columns))
}

type TiledSourceBand = (Reserved, Vec<(Reserved, JointSource)>);

struct SourceBandWork<'a> {
    named: &'a dyn Fn(&str) -> Result<Reserved, PyramidError>,
    shared_zooms: &'a [u8],
    /// The options the band exports with, before its own range, layer and
    /// spill: the run's for a source band, a cell table's for a cell band
    /// ([`crate::overview::cells::cell_table_export`]).
    export: &'a ExportOptions,
    /// The properties of the bands so far, which gain the band's
    /// `--string-property` ones.
    held: &'a mut BTreeSet<String>,
    /// The options of the bands after this one.
    later: &'a [ExportOptions],
}

/// Tile one GeoParquet `input` into `band`'s layer across zooms `lo..=hi`: the
/// ordinary convert → export chain, with intermediates from `named`. Returns
/// the band's archive.
fn tile_source_band(
    input: &Path,
    band: &Band,
    (lo, hi): (u8, u8),
    convert: &ConvertOptions,
    opts: &PyramidOptions,
    diagnostics: &crate::diagnostics::Diagnostics,
    work: SourceBandWork<'_>,
) -> Result<TiledSourceBand, PyramidError> {
    let SourceBandWork {
        named,
        shared_zooms,
        export,
        held,
        later,
    } = work;
    let layer = band.layer.as_str();
    let overview = named(".parquet")?;
    let archive = named(".pmtiles")?;

    let convert = ConvertOptions {
        levels: LevelPlan::ZoomRange {
            min_zoom: lo,
            max_zoom: hi,
        },
        // #801: one memory profile governs the band's convert and export,
        // and #876 one worker count and memory limit.
        profile: opts.export.profile,
        workers: opts.export.workers,
        memory_limit: opts.export.memory_limit,
        ..convert.clone()
    };
    let report = convert_to_overviews_for_archive(
        input,
        (&overview, export.extent),
        &convert,
        &archive,
        diagnostics,
    )
    .map_err(|error| PyramidError::BandConvert {
        layer: layer.to_string(),
        error,
    })?;
    diagnostics.extend(report.diagnostics);

    let mut export = ExportOptions {
        layer_name: layer.to_string(),
        // The band's own range, not a caller-wide value: a `min_zoom`
        // set on `opts.export` would apply to every band alike, and be
        // rejected by any band whose range starts finer (#380).
        min_zoom: Some(lo),
        // #427: the band's export spill goes where its intermediates go,
        // unless the caller placed it explicitly.
        spill_dir: export.spill_dir.clone().or_else(|| opts.work_dir.clone()),
        // The final archive's metadata is `opts.metadata`, applied by the
        // merge; an intermediate archive passes nothing on.
        metadata: TilesetMetadata::default(),
        ..export.clone()
    };
    let (report, members) = loop {
        match crate::overview::export::export_pmtiles_for_join(
            &overview,
            &archive,
            &export,
            shared_zooms,
            diagnostics,
            None,
        ) {
            Ok(done) => break done,
            // The export refuses the name before it reads a row (#953).
            Err(ExportError::UnknownPropertyMinZoom { name, .. })
                if may_be_held(&name, held, later) =>
            {
                export.property_min_zooms.retain(|rule| rule.name != name);
            }
            Err(ExportError::UnknownStringProperty { name, .. })
                if may_be_held(&name, held, later) =>
            {
                export.string_properties.retain(|n| *n != name);
                diagnostics.once(band_lacks(&name, band));
            }
            Err(error) => {
                return Err(PyramidError::BandExport {
                    layer: layer.to_string(),
                    error,
                })
            }
        }
    };
    held.extend(export.string_properties.iter().cloned());
    held.extend(export.property_min_zooms.iter().map(|r| r.name.clone()));
    diagnostics.extend(report.diagnostics);
    if !shared_zooms.iter().any(|&z| lo <= z && z <= hi) {
        return Ok((archive, Vec::new()));
    }
    let source = JointSource {
        members,
        path: overview.to_path_buf(),
        options: export,
        min_zoom: lo,
        max_zoom: hi,
    };
    Ok((archive, vec![(overview, source)]))
}

/// Add one band archive's publication metadata to `collector`, labelled
/// `"layer (path)"` as [`PyramidReport::bands_without_bounds`] labels a band.
///
/// Reads only the header and the metadata section
/// ([`ArchiveIndex::read_metadata_only`]), never the directories: the
/// disjoint-zoom merge opens one band at a time on purpose, and the metadata
/// has to be resolved from every band before the first one is copied.
/// Returns `false` for metadata that is not valid JSON, which contributes
/// nothing ([`parse_layers`] warns about it when the band is opened for its
/// tiles).
fn collect_band_metadata(
    collector: &mut MetadataCollector,
    band: &Band,
) -> Result<bool, PyramidError> {
    let plain = ArchiveIndex::read_metadata_only(&band.input)?;
    let Ok(root) = serde_json::from_slice::<Value>(&plain) else {
        return Ok(false);
    };
    collector
        .add_json(&band_label(band), &root)
        .map_err(|message| {
            PyramidError::InvalidConfig(crate::InvalidConfigError::MetadataTooLarge { message })
        })?;
    Ok(true)
}

/// How reports and messages name a band: `"layer (path)"`.
fn band_label(band: &Band) -> String {
    let input = band.input.to_string_lossy();
    format!("{} ({})", band.layer, redact_query(&input))
}

/// Merge per-band archives into one, in band order.
///
/// A tile only one band wrote is copied across still compressed. Only a tile
/// that several bands (in different layers) wrote at a shared zoom is
/// decompressed, so its layer messages can be concatenated, and recompressed;
/// no MVT is ever decoded. That is also why the merged metadata carries no
/// `tilestats` — reconstructing feature counts and attribute histograms would
/// mean parsing every MVT, which is exactly the cost this merge exists to
/// avoid.
///
/// # Errors
///
/// Returns an error in the cases [`merge_bands_with_options`] does with
/// default options.
pub fn merge_bands(bands: &[Band], output: &Path) -> Result<PyramidReport, PyramidError> {
    merge_bands_with_options(bands, output, &BandMergeOptions::default())
}

fn open_merge_archives(
    bands: &[Band],
    allow_missing_zooms: bool,
    diagnostics: &crate::diagnostics::Diagnostics,
) -> Result<(Vec<BandArchive>, Vec<RangeFit>), PyramidError> {
    let archives: Vec<BandArchive> = bands
        .iter()
        .map(|b| BandArchive::open(&b.input, &b.layer, diagnostics))
        .collect::<Result<_, _>>()?;
    // #495: catch a band whose declared range the archive cannot honor
    // before any tile is touched. The accepted classifications are kept
    // for `log_band_skip` below, which must not describe a band that
    // contributed nothing as ordinary subrange use.
    let fits = bands
        .iter()
        .zip(&archives)
        .map(|(band, archive)| {
            check_band_zoom_range(band, archive, allow_missing_zooms, diagnostics)
        })
        .collect::<Result<Vec<_>, _>>()?;
    Ok((archives, fits))
}

fn append_compressed_tile(
    writer: &mut StreamingPmtilesWriter,
    tile: crate::tile::TileCoord,
    data: &[u8],
    raw_len: usize,
) -> Result<(), PyramidError> {
    writer
        .add_tile_precompressed(tile, TileHasher::hash(data), data, raw_len, 0)
        .map_err(|e| crate::pmtiles_writer::WriteError::io("add tile", e).into())
}

struct MergeTileGroup {
    id: u64,
    coord: crate::tile::TileCoord,
    refs: Vec<(usize, std::ops::Range<usize>)>,
    raw: Vec<Vec<u8>>,
}

fn gzip_plain_bound(raw: &[u8]) -> u64 {
    raw.last_chunk::<4>()
        .map(|bytes| u64::from(u32::from_le_bytes(*bytes)).min(MAX_TILE_BYTES))
        .unwrap_or(0)
}

impl MergeTileGroup {
    fn combine(&self, bands: &[Band]) -> Result<JoinedBytes, PyramidError> {
        let mut buf = Vec::new();
        let gz = combine_joined_tile(&self.raw, &self.refs, self.coord, bands, true, &mut buf)?;
        Ok((buf, gz))
    }

    fn memory_bound(&self) -> usize {
        self.raw
            .iter()
            .map(|raw| {
                raw.len()
                    + if self.raw.len() > 1 {
                        // Cover joined buf/gzip allocation, growth and the per-copy decode scratch.
                        6 * gzip_plain_bound(raw) as usize + 256
                    } else {
                        0
                    }
            })
            .sum()
    }
}

/// Bytes a shared-zoom merge run may hold: feeds many cores while bounding raw + joined bytes,
/// plus one oversized group.
const RUN_BYTES: usize = 128 * 1024 * 1024;

/// Tile groups per shared-zoom merge run. Bounded combines serially, so a longer run would
/// only hold tiles the serial merge never held.
fn merge_run_groups(profile: MemoryProfile) -> usize {
    if profile == MemoryProfile::Bounded {
        1
    } else {
        1024
    }
}

fn prepare_combine_pool(
    pool: &mut Option<rayon::ThreadPool>,
    profile: MemoryProfile,
    run: &[MergeTileGroup],
) -> Result<(), PyramidError> {
    if profile != MemoryProfile::Bounded
        && pool.is_none()
        && run.iter().any(|tile| tile.raw.len() > 1)
    {
        // Combine RSS was 393/666/1800 MB at 8/16/64 workers (~25 MB each), so Auto caps at eight.
        let cap = if profile == MemoryProfile::Speed {
            usize::MAX
        } else {
            8
        };
        *pool = Some(
            rayon::ThreadPoolBuilder::new()
                .num_threads(rayon::current_num_threads().min(cap))
                .build()
                .map_err(std::io::Error::other)?,
        );
    }
    Ok(())
}

/// A combined join: its plain MVT bytes and their gzip.
type JoinedBytes = (Vec<u8>, Vec<u8>);

/// The shared-zoom merge's serial append step, in tile-id order: a single
/// band's tile is copied still compressed, and a join is refitted from the
/// source overviews or capped at merge (#838).
struct MergeAppend<'a> {
    bands: &'a [Band],
    tile_type: TileType,
    joint: Option<(&'a ExportOptions, &'a [Vec<JointSource>])>,
    shared_zooms: &'a [u8],
    retry: JoinedTileRetry<'a>,
    diagnostics: &'a crate::diagnostics::Diagnostics,
    /// What the valves did to the tiles that are written, of all bands.
    valves: crate::diagnostics::Diagnostics,
    /// Features the joins gained or lost against the bands' own counts;
    /// `None` once a tile could not be counted.
    recounted: Option<LayerFeatures>,
    /// The joined tile; one buffer reused across a serial merge, so bounded
    /// runs do not re-fault a fresh allocation per tile.
    buf: Vec<u8>,
}

impl MergeAppend<'_> {
    /// The features `tile`'s bands wrote to it, before a refit.
    fn part_features(&self, tile: &MergeTileGroup) -> Option<LayerFeatures> {
        let mut all = LayerFeatures::new();
        for part in &tile.raw {
            for (layer, n) in layer_features(part, self.tile_type)? {
                *all.entry(layer).or_default() += n;
            }
        }
        Some(all)
    }

    /// Count a tile that holds `after` in place of its bands' `before`.
    fn recount(&mut self, before: Option<LayerFeatures>, after: Option<LayerFeatures>) {
        self.recounted =
            self.recounted
                .take()
                .zip(before)
                .zip(after)
                .map(|((mut sum, before), after)| {
                    let before = before.into_iter().map(|(layer, n)| (layer, -n));
                    for (layer, n) in before.chain(after) {
                        *sum.entry(layer).or_default() += n;
                    }
                    sum
                });
    }

    /// Combine a run's joins on `pool`, in tile-id order so errors are
    /// returned by tile id, not worker completion order. A join the retry
    /// will replace is only counted. Without a pool (bounded) nothing is combined
    /// here: `append` combines each join into its reused buffer.
    fn combine_run(
        &self,
        pool: Option<&rayon::ThreadPool>,
        run: &[MergeTileGroup],
    ) -> Vec<Option<Prepared>> {
        let combine = |tile: &MergeTileGroup| {
            (tile.raw.len() > 1).then(|| {
                if self.retry.will_replace(tile.coord.z, tile.id) {
                    Prepared::Replaced(self.part_features(tile))
                } else {
                    Prepared::Joined(tile.combine(self.bands))
                }
            })
        };
        pool.map_or_else(Vec::new, |pool| {
            pool.install(|| run.par_iter().map(combine).collect())
        })
    }

    /// Append one gathered tile; `false` for a join the joint valve emptied,
    /// which is omitted (#814). A join without a `combined` result from a
    /// parallel run is combined here, into the reused buffer.
    fn append(
        &mut self,
        writer: &mut StreamingPmtilesWriter,
        tile: MergeTileGroup,
        prepared: Option<Prepared>,
    ) -> Result<bool, PyramidError> {
        let (coord, refs, joint) = (tile.coord, tile.refs.as_slice(), self.joint);
        if let Some((export, sources)) = joint {
            if !self.retry.will_replace(coord.z, tile.id) {
                for source in refs.iter().flat_map(|(bi, _)| &sources[*bi]) {
                    if let Some(valve) = source.members.reduced.get(&tile.id) {
                        valve.record(export.size_valve, coord.z, &self.valves);
                    }
                }
            }
        }
        if tile.raw.len() == 1 {
            let from_source =
                joint.is_some_and(|(_, sources)| has_joint_sources(refs, coord.z, sources));
            let export = joint
                .filter(|_| self.shared_zooms.contains(&coord.z))
                .map(|(export, _)| export);
            append_band_copy(
                writer,
                coord,
                &tile.raw[0],
                from_source,
                export,
                self.diagnostics,
            )?;
            return Ok(true);
        }
        // Over-cap source joins are refitted one wave at a time, in id order.
        self.retry.start_chunk(coord.z, tile.id, self.diagnostics)?;
        if let Some(mut fitted) = self.retry.replacements.remove(&tile.id) {
            let before = match prepared {
                Some(Prepared::Replaced(features)) => features,
                _ => self.part_features(&tile),
            };
            self.recount(before, fitted.features.take());
            let export = joint.expect("a refitted join has caps").0;
            fitted
                .valve
                .record(export.size_valve, coord.z, &self.valves);
            return append_fitted_tile(writer, coord, fitted, joint, self.diagnostics);
        }
        // A gzip trailer is only a hint: retry serially with the original cap
        // for trailing data, corrupt trailers and the original error messages.
        let gz = match prepared {
            Some(Prepared::Joined(Ok((buf, gz)))) => {
                self.buf = buf;
                gz
            }
            _ => combine_joined_tile(&tile.raw, refs, coord, self.bands, false, &mut self.buf)?,
        };
        let over = joint.is_some_and(|(e, _)| joined_over_limit(self.buf.len(), gz.len(), e));
        let before = over.then(|| gz.clone());
        let gz = cap_joined_tile(
            &mut self.buf,
            gz,
            refs,
            coord,
            self.tile_type,
            joint,
            self.diagnostics,
        )?;
        if let Some(before) = before.filter(|before| *before != gz) {
            let features = |gz: &[u8]| layer_features(gz, self.tile_type);
            self.recount(features(&before), features(&gz));
        }
        append_compressed_tile(writer, coord, &gz, self.buf.len())?;
        Ok(true)
    }
}

/// What a parallel run made of a tile that several bands wrote.
enum Prepared {
    Joined(Result<JoinedBytes, PyramidError>),
    /// The features its bands wrote, for a tile the retry replaces.
    Replaced(Option<LayerFeatures>),
}

fn gather_merge_tile(
    bands: &[Band],
    merged: &mut std::iter::Peekable<impl Iterator<Item = (usize, crate::Result<TileRef>)>>,
    (first_band, t): (usize, TileRef),
    group: &mut Vec<(usize, std::ops::Range<usize>)>,
    counts: &mut [usize],
    skipped: &mut [usize],
) -> Result<(), PyramidError> {
    let (id, z, x, y) = (t.id, t.z, t.x, t.y);
    // A peeked error is left for the next turn of the outer loop to return.
    group.clear();
    let mut prev_band = None;
    let mut next = Some((first_band, t.range));
    while let Some((bi, range)) = next.take() {
        let band = &bands[bi];
        // The merge emits (id, band) ascending, so a band repeating
        // an id inside its own directory shows up right after itself.
        if prev_band.replace(bi) == Some(bi) {
            return Err(out_of_order(band, id, id));
        }
        if z < band.min_zoom || z > band.max_zoom {
            skipped[bi] += 1;
        } else {
            if let Some((prev, _)) = group.iter().find(|(p, _)| bands[*p].layer == band.layer) {
                return Err(PyramidError::BandMismatch(format!(
                    "tile {z}/{x}/{y} claimed twice for layer {:?} (bands {} and {})",
                    band.layer,
                    crate::input::redact_path(&bands[*prev].input),
                    crate::input::redact_path(&band.input)
                )));
            }
            group.push((bi, range));
            counts[bi] += 1;
        }
        if let Some((bi, Ok(n))) =
            merged.next_if(|(_, peeked)| matches!(peeked, Ok(n) if n.id == id))
        {
            next = Some((bi, n.range));
        }
    }
    Ok(())
}

/// Band inputs of every combined join, so a test can see what was combined.
#[cfg(test)]
static COMBINED_INPUTS: std::sync::Mutex<Vec<PathBuf>> = std::sync::Mutex::new(Vec::new());

fn combine_joined_tile(
    raw: &[Vec<u8>],
    refs: &[(usize, std::ops::Range<usize>)],
    coord: crate::tile::TileCoord,
    bands: &[Band],
    bounded: bool,
    buf: &mut Vec<u8>,
) -> Result<Vec<u8>, PyramidError> {
    #[cfg(test)]
    COMBINED_INPUTS
        .lock()
        .unwrap()
        .extend(refs.iter().map(|(bi, _)| bands[*bi].input.clone()));
    let crate::tile::TileCoord { z, x, y } = coord;
    buf.clear();
    for (raw, (bi, _)) in raw.iter().zip(refs) {
        let limit = if bounded {
            gzip_plain_bound(raw)
        } else {
            MAX_TILE_BYTES
        };
        let plain =
            compression::decompress_capped(raw, Compression::Gzip, limit).map_err(|error| {
                PyramidError::TileDecompress {
                    z,
                    x,
                    y,
                    layer: bands[*bi].layer.clone(),
                    error,
                }
            })?;
        buf.extend_from_slice(&plain);
    }
    // Keep one compressed-byte dedup keyspace for joined and copied tiles (#403).
    compression::compress(buf, Compression::Gzip).map_err(|error| PyramidError::TileCompress {
        z,
        x,
        y,
        error,
    })
}

/// [`merge_bands`] with [`BandMergeOptions`]: a band's declared zoom range
/// may overshoot its archive, and the merged archive's publication metadata
/// can be set.
///
/// The publication metadata is resolved from every band before any tile is
/// read, so credits too large for an archive's metadata fail before the
/// merge does any real work.
///
/// # Errors
///
/// Returns an error if the bands are invalid, if a band's archive cannot be
/// opened or read, if a band's declared zoom range does not fit what its
/// archive holds, if two bands write one tile for the same layer, if the
/// publication metadata is too large for an archive's metadata, or if
/// writing the output fails.
pub fn merge_bands_with_options(
    bands: &[Band],
    output: &Path,
    options: &BandMergeOptions,
) -> Result<PyramidReport, PyramidError> {
    let diagnostics = &crate::diagnostics::Diagnostics::default();
    validate_bands_with_diagnostics(bands, diagnostics)?;
    path_roles(bands, output).check()?;
    crate::atomic_output::check_writable(output)?;
    merge_prepared_bands(bands, output, options, diagnostics, None, &[], None)
}

/// Shared owner for joined-tile caps, used by both layered facades. `undrawn`
/// is the extent of the rows in layers left out for want of a tile.
pub(crate) fn merge_bands_with_sources(
    bands: &[Band],
    output: &Path,
    options: &BandMergeOptions,
    export: &ExportOptions,
    sources: &[Vec<JointSource>],
    report_zooms: &[u8],
    undrawn: Option<TileBounds>,
) -> Result<PyramidReport, PyramidError> {
    let diagnostics = &crate::diagnostics::Diagnostics::default();
    validate_bands_with_diagnostics(bands, diagnostics)?;
    crate::atomic_output::check_writable(output)?;
    merge_prepared_bands(
        bands,
        output,
        options,
        diagnostics,
        Some((export, sources)),
        report_zooms,
        undrawn,
    )
}

fn joined_over_limit(raw: usize, gzip: usize, opts: &ExportOptions) -> bool {
    joined_tile_fit(raw, gzip, opts) < 1.0
}

fn joined_tile_fit(raw: usize, gzip: usize, opts: &ExportOptions) -> f64 {
    let mut fit = f64::INFINITY;
    if let Some(cap) = opts.tile_size_limit.filter(|&cap| cap > 0) {
        fit = fit.min(cap as f64 / raw as f64);
    }
    if let Some(cap) = opts.compressed_tile_size_limit.filter(|&cap| cap > 0) {
        fit = fit.min(cap as f64 / gzip as f64);
    }
    fit
}

fn merge_cap_zooms(
    bands: &[Band],
    joint: Option<(&ExportOptions, &[Vec<JointSource>])>,
    report_zooms: &[u8],
) -> Vec<u8> {
    joint.map_or_else(Vec::new, |(export, _)| {
        // Keep the original ownership when another layer exports nothing
        // at a zoom, or leaves the whole merge with one nonempty layer.
        let mut zooms = shared_cap_zooms(bands, export);
        zooms.extend_from_slice(report_zooms);
        zooms.sort_unstable();
        zooms.dedup();
        zooms
    })
}

/// Check a join without a fitted replacement, dropping only archive joins.
/// Source joins are retried one wave at a time during the streaming write.
fn cap_joined_tile(
    raw: &mut Vec<u8>,
    mut gzip: Vec<u8>,
    refs: &[(usize, std::ops::Range<usize>)],
    coord: crate::tile::TileCoord,
    tile_type: TileType,
    joint: Option<(&ExportOptions, &[Vec<JointSource>])>,
    diagnostics: &crate::diagnostics::Diagnostics,
) -> Result<Vec<u8>, PyramidError> {
    let Some((export, sources)) = joint else {
        return Ok(gzip);
    };
    if !joined_over_limit(raw.len(), gzip.len(), export) {
        return Ok(gzip);
    }
    let can_retry = has_joint_sources(refs, coord.z, sources);
    if !can_retry && tile_type == TileType::Mvt {
        // DIVERGENCE FROM TIPPECANOE: tile-join.cpp:884 skips oversized
        // joined tiles. Without every band's overview, we drop features
        // across layers, copying geometry commands without re-clipping.
        // A join retried by the source valve is left to that valve, whose
        // own fallbacks (#873) decide what still exceeds a cap.
        let count = drop_joined_tile(raw, &mut gzip, export).map_err(|error| {
            PyramidError::TileCompress {
                z: coord.z,
                x: coord.x,
                y: coord.y,
                error,
            }
        })?;
        diagnostics.record(crate::diagnostics::Diagnostic::FeaturesReduced {
            count,
            valve: export.size_valve,
            merged: 0,
        });
        diagnostics.record(crate::diagnostics::Diagnostic::ValveDropped { count });
    }
    // Unsupported encodings and exhausted valves keep the tile and warn.
    report_joined_limit(raw.len(), gzip.len(), coord, false, export, diagnostics);
    Ok(gzip)
}

fn report_joined_limit(
    raw: usize,
    gzip: usize,
    coord: crate::tile::TileCoord,
    merged: bool,
    export: &ExportOptions,
    diagnostics: &crate::diagnostics::Diagnostics,
) {
    if joined_over_limit(raw, gzip, export) {
        diagnostics.record(crate::diagnostics::Diagnostic::TilesOverLimit {
            count: 1,
            largest: vec![crate::stats::LargestTile {
                z: coord.z,
                x: coord.x,
                y: coord.y,
                bytes: gzip as u64,
            }],
            merged_tiles: usize::from(merged),
        });
    }
}

fn append_fitted_tile(
    writer: &mut StreamingPmtilesWriter,
    coord: crate::tile::TileCoord,
    tile: JoinedTile,
    joint: Option<(&ExportOptions, &[Vec<JointSource>])>,
    diagnostics: &crate::diagnostics::Diagnostics,
) -> Result<bool, PyramidError> {
    // #814: a joint valve that quantized every feature away leaves an empty
    // carrier, which the export writer omits; so does the merge.
    if tile.data.is_empty() {
        return Ok(false);
    }
    if let Some((export, _)) = joint {
        report_joined_limit(
            tile.raw_len,
            tile.data.len(),
            coord,
            tile.valve.over_limit_merged,
            export,
            diagnostics,
        );
    }
    append_compressed_tile(writer, coord, &tile.data, tile.raw_len)?;
    Ok(true)
}

fn has_joint_sources(
    refs: &[(usize, std::ops::Range<usize>)],
    zoom: u8,
    sources: &[Vec<JointSource>],
) -> bool {
    refs.iter().all(|(bi, _)| {
        sources[*bi]
            .iter()
            .any(|s| s.min_zoom <= zoom && zoom <= s.max_zoom)
    })
}

/// Gzip ISIZE, without decompressing. Exported tiles are single gzip members
/// below 4 GiB. For archive inputs it only feeds a copy's raw-cap warning;
/// archive joins still take the bounded decode.
fn gzip_raw_len(data: &[u8]) -> usize {
    data.last_chunk::<4>()
        .map_or(0, |bytes| u32::from_le_bytes(*bytes) as usize)
}

/// ISIZE sets the writer's raw length only for in-run exports; archive copies
/// use stored bytes, and ISIZE only for the raw-cap warning, which a crafted
/// or multi-member trailer can hide or fake.
fn append_band_copy(
    writer: &mut StreamingPmtilesWriter,
    coord: crate::tile::TileCoord,
    data: &[u8],
    from_source: bool,
    export: Option<&ExportOptions>,
    diagnostics: &crate::diagnostics::Diagnostics,
) -> Result<(), PyramidError> {
    let raw_len = if from_source {
        gzip_raw_len(data)
    } else {
        data.len()
    };
    if let Some(export) = export {
        // A copy is only reported, never changed, so the gzip trailer's size
        // is enough: decoding every archive copy cost a bounded pyramid ~1 s.
        // A crafted trailer can hide this warning but not alter the output.
        report_joined_limit(
            gzip_raw_len(data),
            data.len(),
            coord,
            false,
            export,
            diagnostics,
        );
    }
    append_compressed_tile(writer, coord, data, raw_len)
}

/// Screen with gzip trailers: a join whose summed raw size cannot deflate
/// past a cap is skipped. Only candidates are joined and measured exactly.
/// Retain over-cap ids; the merge fits one wave at a time.
fn screen_joined_tiles(
    bands: &[Band],
    archives: &[BandArchive],
    joint: Option<(&ExportOptions, &[Vec<JointSource>])>,
    profile: MemoryProfile,
) -> Result<BTreeMap<u8, BTreeSet<u64>>, PyramidError> {
    let Some((export, sources)) = joint else {
        return Ok(BTreeMap::new());
    };
    if shared_cap_zooms(bands, export).is_empty() || sources.iter().all(Vec::is_empty) {
        return Ok(BTreeMap::new());
    }
    let mut pending: BTreeMap<u8, BTreeSet<u64>> = BTreeMap::new();
    let mut cache = vec![None; bands.len()];
    let mut refs = Vec::with_capacity(bands.len());
    // Candidates are joined and measured in bounded parallel runs, like the
    // merge's combine (#902): serial under bounded.
    let (mut run, mut run_bytes, mut pool) = (Vec::<MergeTileGroup>::new(), 0, None);
    // Serial (bounded) runs reuse one joined buffer, as the merge does.
    let mut scratch = Vec::new();
    let mut measure = |run: &mut Vec<MergeTileGroup>,
                       pending: &mut BTreeMap<u8, BTreeSet<u64>>|
     -> Result<(), PyramidError> {
        prepare_combine_pool(&mut pool, profile, run)?;
        let over = |tile: &MergeTileGroup, raw: &mut Vec<u8>| {
            let (raw_parts, refs, coord) = (&tile.raw, &tile.refs, tile.coord);
            let gzip = combine_joined_tile(raw_parts, refs, coord, bands, true, raw)
                .or_else(|_| combine_joined_tile(raw_parts, refs, coord, bands, false, raw))?;
            Ok::<_, PyramidError>(joined_over_limit(raw.len(), gzip.len(), export))
        };
        // Collected in id order, so the first error is the lowest id's.
        let results: Vec<_> = match &pool {
            Some(pool) => {
                pool.install(|| run.par_iter().map(|t| over(t, &mut Vec::new())).collect())
            }
            None => run.iter().map(|t| over(t, &mut scratch)).collect(),
        };
        for (tile, over) in run.drain(..).zip(results) {
            if over? {
                pending.entry(tile.coord.z).or_default().insert(tile.id);
            }
        }
        Ok(())
    };
    let mut merged =
        MergedTiles::new(archives.iter().map(|a| a.index.tiles()).collect()).peekable();
    let gathered = (|| -> Result<(), PyramidError> {
        while let Some((bi, tile)) = merged.next() {
            let tile = tile.map_err(|e| in_band(&bands[bi].input, e))?;
            let coord = crate::tile::TileCoord::new(tile.x, tile.y, tile.z);
            let id = tile.id;
            refs.clear();
            let mut next = Some((bi, tile.range));
            while let Some((bi, range)) = next.take() {
                if bands[bi].min_zoom <= coord.z && coord.z <= bands[bi].max_zoom {
                    refs.push((bi, range));
                }
                if let Some((bi, Ok(t))) = merged.next_if(|(_, t)| matches!(t, Ok(t) if t.id == id))
                {
                    next = Some((bi, t.range));
                }
            }
            if refs.len() < 2 || !has_joint_sources(&refs, coord.z, sources) {
                continue;
            }
            // These plans cannot be reconstructed by the retry. Keep the source
            // valve's result, with the existing warning if it still exceeds a cap.
            if refs.iter().any(|(bi, _)| {
                sources[*bi].iter().any(|s| {
                    s.min_zoom <= coord.z && coord.z <= s.max_zoom && s.options.variable_depth
                })
            }) {
                continue;
            }
            // has_joint_sources above excludes archive inputs: only our own
            // single-member exports can be screened with ISIZE.
            let raw_len = refs.iter().try_fold(0, |sum, (bi, r)| {
                let trailer = archives[*bi]
                    .index
                    .read_range(r.end.saturating_sub(4).max(r.start)..r.end)?;
                Ok::<_, PyramidError>(sum + gzip_raw_len(&trailer))
            })?;
            // The parts' gzip sizes do not bound the join's: one deflate block
            // then codes both layers' symbols (+20% in the test below).
            let gzip_bound = compression::gzip_size_bound(raw_len);
            if !joined_over_limit(raw_len, gzip_bound, export) {
                continue;
            }
            let raw = refs
                .iter()
                .map(|(bi, r)| read_cached(&archives[*bi], &mut cache[*bi], r.clone()))
                .collect::<Result<Vec<_>, _>>()?;
            let tile = MergeTileGroup {
                id,
                coord,
                refs: refs.clone(),
                raw,
            };
            let tile_bytes = tile.memory_bound();
            if !run.is_empty() && run_bytes + tile_bytes > RUN_BYTES {
                measure(&mut run, &mut pending)?;
                run_bytes = 0;
            }
            run_bytes += tile_bytes;
            run.push(tile);
            if run_bytes >= RUN_BYTES || run.len() >= merge_run_groups(profile) {
                measure(&mut run, &mut pending)?;
                run_bytes = 0;
            }
        }
        Ok(())
    })();
    // An earlier queued decode failure must precede a later directory/read failure.
    measure(&mut run, &mut pending)?;
    gathered?;
    Ok(pending)
}

/// Keep the reusable input plans for the merge, but fitted bytes for only
/// one wave. The next chunk is fitted only when its first id is reached.
struct JoinedTileRetry<'a> {
    pending: BTreeMap<u8, PendingJoinedTiles>,
    fitter: Option<JoinedTileFitter<'a>>,
    export: Option<&'a ExportOptions>,
    replacements: BTreeMap<u64, JoinedTile>,
}

struct PendingJoinedTiles {
    tiles: BTreeSet<u64>,
    width: usize,
}

impl<'a> JoinedTileRetry<'a> {
    fn new(
        bands: &[Band],
        archives: &[BandArchive],
        joint: Option<(&'a ExportOptions, &'a [Vec<JointSource>])>,
        profile: MemoryProfile,
        diagnostics: &crate::diagnostics::Diagnostics,
    ) -> Result<Self, PyramidError> {
        let pending = screen_joined_tiles(bands, archives, joint, profile)?;
        let fitter = if let Some((_, sources)) = joint.filter(|_| !pending.is_empty()) {
            let inputs = sources.iter().flatten().filter(|s| {
                !s.options.variable_depth
                    && pending.keys().any(|&z| s.min_zoom <= z && z <= s.max_zoom)
            });
            Some(JoinedTileFitter::open(inputs).map_err(joined_export_error)?)
        } else {
            None
        };
        Ok(Self {
            pending: pending
                .into_iter()
                .filter_map(|(zoom, tiles)| {
                    let fitter = fitter.as_ref().expect("pending joins have a fitter");
                    let tiles = match fitter.within_memory(tiles, diagnostics) {
                        Ok(tiles) => tiles,
                        Err(e) => return Some(Err(joined_export_error(e))),
                    };
                    let width = fitter.tile_wave(&tiles, joint.expect("pending joins have caps").0);
                    (!tiles.is_empty()).then_some(Ok((zoom, PendingJoinedTiles { tiles, width })))
                })
                .collect::<Result<_, _>>()?,
            fitter,
            export: joint.map(|(export, _)| export),
            replacements: BTreeMap::new(),
        })
    }

    /// Whether the merge will append a fitted replacement for this id.
    fn will_replace(&self, zoom: u8, id: u64) -> bool {
        self.replacements.contains_key(&id)
            || self
                .pending
                .get(&zoom)
                .is_some_and(|p| p.tiles.contains(&id))
    }

    fn start_chunk(
        &mut self,
        zoom: u8,
        id: u64,
        diagnostics: &crate::diagnostics::Diagnostics,
    ) -> Result<(), PyramidError> {
        let Some(PendingJoinedTiles { tiles, width }) = self.pending.get_mut(&zoom) else {
            return Ok(());
        };
        if tiles.first().is_none_or(|&first| first != id) {
            return Ok(());
        }
        debug_assert!(
            self.replacements.is_empty(),
            "unconsumed joined replacements"
        );
        let export = self.export.expect("pending joins have caps");
        let chunk = (0..*width).filter_map(|_| tiles.pop_first()).collect();
        self.replacements = self
            .fitter
            .as_ref()
            .expect("pending joins have a fitter")
            .fit_joined_tiles(zoom, &chunk, export, diagnostics)
            .map_err(joined_export_error)?;
        Ok(())
    }
}

fn joined_export_error(error: ExportError) -> PyramidError {
    PyramidError::BandExport {
        layer: "joined tiles".into(),
        error,
    }
}

/// Rank `f`, the next of a joined tile, as the export ranks its members. A
/// `unit` of its layer is a share of the tile.
fn push_mvt_feature(order: &mut DropOrder, f: &crate::vector_tile::tile::Feature, unit: f64) {
    use crate::vector_tile::tile::GeomType;
    let rank = point_rank(order.len() as u64);
    let parts = crate::mvt::parts(&f.geometry);
    let parts = parts.iter().map(|part| {
        let place = |&(x, y): &(i32, i32)| (f64::from(x) * unit, f64::from(y) * unit);
        part.iter().map(place)
    });
    match f.r#type() {
        GeomType::Linestring => order.line(parts),
        GeomType::Point => order.point(rank),
        _ => {
            let none = (f64::MAX, f64::MAX, f64::MIN, f64::MIN);
            let b = parts.flatten().fold(none, |b, (x, y)| {
                (b.0.min(x), b.1.min(y), b.2.max(x), b.3.max(y))
            });
            order.polygon(rank, (b.2 - b.0 + b.3 - b.1).max(0.0));
        }
    }
}

/// Fit an archive join with no overview to retry: search the ranked prefix
/// (points in bit-reversed order) for the largest fit, within
/// `MAX_DROP_PASSES` encodes, with one feature as the floor.
fn drop_joined_tile(
    raw: &mut Vec<u8>,
    gzip: &mut Vec<u8>,
    opts: &ExportOptions,
) -> Result<usize, std::io::Error> {
    let Ok(tile) = crate::vector_tile::Tile::decode(raw.as_slice()) else {
        return Ok(0);
    };
    // Bad tag pairs are not safe to remap, even if protobuf decoding succeeded.
    if tile.layers.iter().any(|layer| {
        layer.features.iter().any(|f| {
            let (pairs, remainder) = f.tags.as_chunks::<2>();
            !remainder.is_empty()
                || pairs.iter().any(|pair| {
                    pair[0] as usize >= layer.keys.len() || pair[1] as usize >= layer.values.len()
                })
        })
    }) {
        return Ok(0);
    }
    let total: usize = tile.layers.iter().map(|l| l.features.len()).sum();
    let fit = joined_tile_fit(raw.len(), gzip.len(), opts);
    if fit >= 1.0 || total <= 1 {
        return Ok(0);
    }
    let Ok(fields) = joined_mvt_fields(raw) else {
        return Ok(0);
    };
    let original = std::mem::take(raw);
    let features: Vec<_> = tile
        .layers
        .iter()
        .flat_map(|l| &l.features)
        .enumerate()
        .collect();
    // Rank once, as the export does; every keep count below keeps a prefix of
    // this ranking, so the search's selections nest. A feature ranks by its
    // position in the tile, not by its input row (#768): a joined tile is
    // decoded from finished band archives, whose features no longer carry it.
    let mut order = DropOrder::default();
    for layer in &tile.layers {
        let unit = 1.0 / f64::from(layer.extent.unwrap_or(4096));
        for f in &layer.features {
            push_mvt_feature(&mut order, f, unit);
        }
    }
    let order = order.finish();
    let ranked: Vec<_> = order.iter().map(|&i| &features[i]).collect();
    let encode = |kept: &[&(usize, &crate::vector_tile::tile::Feature)],
                  raw: &mut Vec<u8>|
     -> Result<Vec<u8>, std::io::Error> {
        let mut selected = vec![false; total];
        for (index, _) in kept {
            selected[*index] = true;
        }
        raw.clear();
        let (mut layer_index, mut offset) = (0, 0);
        for (tag, range) in &fields {
            if *tag != 3 {
                raw.extend_from_slice(&original[range.clone()]);
                continue;
            }
            let layer = &tile.layers[layer_index];
            let mask = &selected[offset..offset + layer.features.len()];
            if mask.iter().all(|&keep| keep) {
                raw.extend_from_slice(&original[range.clone()]);
            } else {
                prost::encoding::message::encode(3, &joined_layer_subset(layer, mask), raw);
            }
            offset += layer.features.len();
            layer_index += 1;
        }
        #[cfg(test)]
        tests::JOINED_DROP_PASSES.with(|passes| passes.set(passes.get() + 1));
        compression::compress(raw, Compression::Gzip)
    };
    // The byte budget picks the first keep count. When that misses, search
    // the ranked prefix below it: one probe scaled by the measured overshoot,
    // then bisection until the largest fit is within 1/16 of the smallest
    // miss. Like the export valve, a tile gets at most MAX_DROP_PASSES encode
    // and gzip passes; the last one falls to the one-feature floor when
    // nothing has fit yet.
    let passes = crate::overview::export::MAX_DROP_PASSES as usize;
    let first = joined_budget_keep(&tile, &ranked, original.len(), fit);
    *gzip = encode(&ranked[..first], raw)?;
    let mut kept = first;
    if joined_over_limit(raw.len(), gzip.len(), opts) {
        // low fits (0: no fit yet, one feature is the floor); high misses.
        let (mut low, mut high) = (0, first);
        let mut scaled = (first as f64 * joined_tile_fit(raw.len(), gzip.len(), opts)) as usize;
        let mut best: Option<(Vec<u8>, Vec<u8>)> = None;
        for pass in 2..=passes {
            if high - low <= 1 || (low > 0 && high - low <= high / 16) {
                break;
            }
            let keep = if low == 0 && pass == passes {
                1
            } else if low < scaled && scaled < high {
                scaled
            } else {
                low + (high - low) / 2
            };
            scaled = 0;
            *gzip = encode(&ranked[..keep], raw)?;
            kept = keep;
            if joined_over_limit(raw.len(), gzip.len(), opts) {
                high = keep;
            } else {
                best = Some((std::mem::take(raw), std::mem::take(gzip)));
                low = keep;
            }
        }
        // Without a fit, the last probe was the one-feature floor.
        if let Some((best_raw, best_gzip)) = best {
            (kept, *raw, *gzip) = (low, best_raw, best_gzip);
        }
    }
    Ok(total - kept)
}

/// Budget the ranked prefix by encoded bytes. At most 3/4 survive, so the
/// first pass always drops features.
fn joined_budget_keep(
    tile: &crate::vector_tile::Tile,
    ranked: &[&(usize, &crate::vector_tile::tile::Feature)],
    raw_bytes: usize,
    fit: f64,
) -> usize {
    let feature_bytes = |f: &crate::vector_tile::tile::Feature| {
        let len = f.encoded_len();
        1 + prost::length_delimiter_len(len) + len
    };
    let payload: usize = ranked.iter().map(|(_, f)| feature_bytes(f)).sum();
    // raw * fit converts the gzip cap using this tile's measured
    // gzip/raw ratio, and also respects an enabled raw cap.
    // Dictionaries can disappear with the dropped features. Reserve only
    // the other framing here; the search below measures the kept tags.
    let dictionaries: usize = tile
        .layers
        .iter()
        .map(|layer| {
            layer
                .keys
                .iter()
                .map(|key| prost::encoding::string::encoded_len(3, key))
                .sum::<usize>()
                + layer
                    .values
                    .iter()
                    .map(|value| prost::encoding::message::encoded_len(4, value))
                    .sum::<usize>()
        })
        .sum();
    let overhead = raw_bytes
        .saturating_sub(payload)
        .saturating_sub(dictionaries);
    let budget = (raw_bytes as f64 * fit).floor() as usize;
    let budget = budget.saturating_sub(overhead);
    let mut used = 0;
    ranked
        .iter()
        .take_while(|(_, f)| {
            used += feature_bytes(f);
            used <= budget
        })
        .count()
        .clamp(1, (ranked.len() * 3 / 4).max(1))
}

/// Preserve untouched layers (including unknown fields and field ordering),
/// and any tile extensions, rather than re-encoding the whole protobuf tile.
fn joined_mvt_fields(raw: &[u8]) -> Result<Vec<(u32, std::ops::Range<usize>)>, prost::DecodeError> {
    use prost::encoding::{decode_key, skip_field, DecodeContext};
    let mut buf = raw;
    let mut fields = Vec::new();
    while !buf.is_empty() {
        let start = raw.len() - buf.len();
        let (tag, wire) = decode_key(&mut buf)?;
        skip_field(wire, tag, &mut buf, DecodeContext::default())?;
        fields.push((tag, start..raw.len() - buf.len()));
    }
    Ok(fields)
}

/// The layer with only the masked features. It copies only the dictionary
/// entries they use, in dictionary order, and remaps their tag pairs.
fn joined_layer_subset(
    layer: &crate::vector_tile::tile::Layer,
    mask: &[bool],
) -> crate::vector_tile::tile::Layer {
    fn used<T: Clone>(entries: &[T], remap: &mut [u32]) -> Vec<T> {
        let mut kept = Vec::new();
        for (entry, slot) in entries.iter().zip(remap) {
            if *slot != u32::MAX {
                *slot = kept.len() as u32;
                kept.push(entry.clone());
            }
        }
        kept
    }
    let mut features: Vec<_> = (layer.features.iter().zip(mask))
        .filter(|&(_, &keep)| keep)
        .map(|(f, _)| f.clone())
        .collect();
    let mut keys = vec![u32::MAX; layer.keys.len()];
    let mut values = vec![u32::MAX; layer.values.len()];
    for feature in &features {
        for pair in feature.tags.as_chunks::<2>().0 {
            keys[pair[0] as usize] = 0;
            values[pair[1] as usize] = 0;
        }
    }
    let (kept_keys, kept_values) = (
        used(&layer.keys, &mut keys),
        used(&layer.values, &mut values),
    );
    for feature in &mut features {
        for pair in feature.tags.as_chunks_mut::<2>().0 {
            pair[0] = keys[pair[0] as usize];
            pair[1] = values[pair[1] as usize];
        }
    }
    crate::vector_tile::tile::Layer {
        version: layer.version,
        name: layer.name.clone(),
        features,
        keys: kept_keys,
        values: kept_values,
        extent: layer.extent,
    }
}

fn merge_prepared_bands(
    bands: &[Band],
    output: &Path,
    options: &BandMergeOptions,
    diagnostics: &crate::diagnostics::Diagnostics,
    joint: Option<(&ExportOptions, &[Vec<JointSource>])>,
    report_zooms: &[u8],
    undrawn: Option<TileBounds>,
) -> Result<PyramidReport, PyramidError> {
    let allow_missing_zooms = options.allow_missing_zooms;
    // The single call site for this warning: a direct library caller of this
    // `pub fn` gets it here. `build_pyramid` calls this too, but has already
    // warned (above, before conversion) about any pair involving a band it
    // is about to tile — those lose their file-stem signal once `input`
    // becomes a temp archive path, so this check would silently miss them.
    // What this check still catches for a `build_pyramid` caller is a pair
    // of pre-tiled archives passed straight through: their `input` is
    // untouched, so the heuristic still applies, and it has not been checked
    // yet at this point.
    warn_implicit_layer_overlaps(bands, diagnostics);

    let mut collector = MetadataCollector::new(&options.metadata);
    let mut bands_without_metadata = Vec::new();
    for band in bands {
        if !collect_band_metadata(&mut collector, band)? {
            bands_without_metadata.push(band_label(band));
        }
    }
    let publication = collector.resolve().map_err(|message| {
        PyramidError::InvalidConfig(crate::InvalidConfigError::MetadataTooLarge { message })
    })?;
    collector.log_resolution();

    // StreamingPmtilesWriter, not PmtilesWriter: it spools tile bytes to a temp
    // file instead of holding every tile in RAM, and it deduplicates. The merge
    // is exactly the workload that needs both — an aggregate band is mostly
    // identical tiles, and re-expanding its runs without dedup turned a
    // 300-byte band archive into 164 KiB.
    let spool = options.spill_dir.clone().unwrap_or_else(std::env::temp_dir);
    let mut writer = StreamingPmtilesWriter::with_temp_dir(Compression::Gzip, spool)
        .map_err(|e| crate::pmtiles_writer::WriteError::io("create streaming writer", e))?;
    // The writer appends tile data in add order and stamps the header
    // `clustered`, which promises offsets monotonic in tile id. Both paths
    // below add in ascending id order — the shared-zoom path by k-way merge,
    // the disjoint path by sorting bands coarsest first (#404) — and
    // [`ensure_ascending`] refuses a band directory that breaks it, so #506's
    // check can be on.
    writer.set_expect_clustered(true);
    writer.set_metadata(publication.metadata.clone());
    // No `set_declared_min_zoom`/`set_declared_max_zoom` here: #380's
    // declared band range (a band's coarse zooms may generalize to nothing;
    // `--allow-missing-zooms` lets a band declare deeper zooms than its
    // archive holds) reaches the merged archive through each band's
    // `LayerMeta` below, which carries the band's own `min_zoom`/`max_zoom`
    // into `vector_layers` via `finish_merge`'s `set_vector_layers_json` --
    // which takes precedence over the writer's declared range anyway. The
    // merged header is always the tiles actually copied (#529, #522).
    let mut layers: Vec<LayerMeta> = Vec::new();
    let mut per_band = Vec::new();
    let mut skipped_total = 0usize;
    let mut union = undrawn;
    let mut bands_without_bounds: Vec<String> = Vec::new();
    let mut tile_type = None;

    let shared_zooms = merge_cap_zooms(bands, joint, report_zooms);
    if bands_share_zooms(bands) || !shared_zooms.is_empty() {
        // #385: bands in different layers share zooms, so one tile id can
        // come from several bands. A k-way merge over the bands' directories
        // (#403) emits each id once, in ascending order: a tile only one band
        // wrote is copied still-compressed exactly as the single-pass path
        // below does; a tile several bands wrote is decompressed, its layer
        // messages concatenated in band order (an MVT tile is a protobuf
        // message whose only field is a repeated `layers`, so byte
        // concatenation IS layer concatenation), and recompressed. Each
        // band's index is held for the duration — header, directories and
        // metadata — plus one look-ahead tile per band and a bounded run.
        // The old map entry per tile id of every band was O(tiles), where
        // this is O(bands + run bound).
        let (archives, fits) = open_merge_archives(bands, allow_missing_zooms, diagnostics)?;
        // validate_bands only sees the labels, not what is actually inside
        // each archive's tiles; this is the check that catches the mismatch.
        check_shared_zoom_layer_labels(bands, &archives)?;
        for (band, archive) in bands.iter().zip(&archives) {
            agree_tile_type(&mut tile_type, band, archive, &mut writer)?;
            track_band_bounds(
                band,
                archive,
                &mut union,
                &mut bands_without_bounds,
                diagnostics,
            );
            layers.push(archive.layer_meta(band));
        }
        let tile_type = tile_type.expect("archives agreed on tile type");
        let mut counts = vec![0usize; bands.len()];
        let mut skipped = vec![0usize; bands.len()];
        let (mut total, mut combined) = (0usize, 0usize);
        // Every in-range band copy of the current id, in band order.
        let mut group: Vec<(usize, std::ops::Range<usize>)> = Vec::with_capacity(bands.len());
        let mut last_id: Option<u64> = None;
        let mut append = MergeAppend {
            bands,
            tile_type,
            joint,
            shared_zooms: &shared_zooms,
            retry: JoinedTileRetry::new(bands, &archives, joint, options.profile, diagnostics)?,
            diagnostics,
            valves: crate::diagnostics::Diagnostics::silent(),
            recounted: Some(LayerFeatures::new()),
            buf: Vec::new(),
        };
        // One cached (range, bytes) per band, for the same reason
        // `for_each_tile` caches: a run-length entry gives every id of the run
        // the same byte range, and those ids are adjacent in the merge, so
        // without this each one re-reads the identical body.
        let mut cache: Vec<Option<(std::ops::Range<usize>, Vec<u8>)>> = vec![None; archives.len()];
        let mut merged =
            MergedTiles::new(archives.iter().map(|a| a.index.tiles()).collect()).peekable();

        let run_groups = merge_run_groups(options.profile);
        let mut run = Vec::<MergeTileGroup>::new();
        let mut run_bytes = 0;
        let mut combine_pool: Option<rayon::ThreadPool> = None;
        let mut flush = |run: &mut Vec<MergeTileGroup>| -> Result<(), PyramidError> {
            prepare_combine_pool(&mut combine_pool, options.profile, run)?;
            let mut results = append.combine_run(combine_pool.as_ref(), run).into_iter();
            for tile in run.drain(..) {
                let joined = tile.raw.len() > 1;
                if append.append(&mut writer, tile, results.next().flatten())? {
                    total += 1;
                    combined += usize::from(joined);
                }
            }
            Ok(())
        };

        let gathered = (|| -> Result<(), PyramidError> {
            while let Some((first_band, tile)) = merged.next() {
                let t = tile.map_err(|e| in_band(&bands[first_band].input, e))?;
                let (id, z, x, y) = (t.id, t.z, t.x, t.y);
                let coord = crate::tile::TileCoord { z, x, y };
                ensure_ascending(&mut last_id, id, &bands[first_band])?;

                gather_merge_tile(
                    bands,
                    &mut merged,
                    (first_band, t),
                    &mut group,
                    &mut counts,
                    &mut skipped,
                )?;

                if group.is_empty() {
                    continue;
                }
                let raw = group
                    .iter()
                    .map(|(bi, range)| read_cached(&archives[*bi], &mut cache[*bi], range.clone()))
                    .collect::<Result<Vec<_>, _>>()?;
                let tile = MergeTileGroup {
                    id,
                    coord,
                    refs: group.clone(),
                    raw,
                };
                let tile_bytes = tile.memory_bound();
                if !run.is_empty() && run_bytes + tile_bytes > RUN_BYTES {
                    flush(&mut run)?;
                    run_bytes = 0;
                }
                run_bytes += tile_bytes;
                run.push(tile);
                if run_bytes >= RUN_BYTES || run.len() >= run_groups {
                    flush(&mut run)?;
                    run_bytes = 0;
                }
            }
            Ok(())
        })();
        // An earlier queued decode failure must precede a later directory/read failure.
        flush(&mut run)?;
        gathered?;
        diagnostics.record_all(&append.valves);
        log::info!(
            "[pyramid] {} tile id(s) shared by several layers were merged; {} tile(s) copied as-is",
            combined,
            total - combined
        );
        for (bi, band) in bands.iter().enumerate() {
            log_band_skip(band, skipped[bi], fits[bi]);
            skipped_total += skipped[bi];
            per_band.push((band.layer.clone(), band.min_zoom, band.max_zoom, counts[bi]));
        }
        return finish_merge(
            writer,
            union,
            layers,
            per_band,
            MergeTally {
                skipped_total,
                recounted: append.recounted,
                bands_without_bounds,
                total_tiles: total,
                publication,
                bands_without_metadata,
            },
            output,
            diagnostics,
        );
    }

    // Disjoint zoom ranges mean no band can overwrite another's tile, and a
    // repeat inside one band's directory fails [`ensure_ascending`]: strictly
    // ascending ids are the whole collision check, with no per-tile map (the
    // `(z, x, y)` map this replaced was O(tiles), #403).
    let mut last_id: Option<u64> = None;
    let mut total_tiles = 0usize;

    // #404: coarsest band first, whatever order the caller listed them in.
    // The writer appends tile data in add order and stamps the header
    // `clustered`, which promises offsets monotonic in tile id — and tile ids
    // ascend with zoom. `--band 6-13:fine --band 0-5:coarse` therefore wrote
    // z6-13's bytes before z0-5's and go-pmtiles `verify` rejected the result
    // as "out-of-order entry in clustered archive". The ranges are disjoint
    // here (the shared-zoom path returned above), so sorting by `min_zoom`
    // puts every band's tiles in ascending tile-id order. `validate_bands`
    // sorts a copy of the same slice for its overlap check.
    //
    // This reordering is also what "first" means for [`union_fields`]'s
    // keep-the-first-type-on-conflict rule on *this* path: `layers` below is
    // pushed in this coarsest-first order, not listing order, so on a field
    // type conflict the coarsest band's type wins — unlike the shared-zoom
    // path above, where `layers` is pushed in the caller's own argument
    // order (that path never reorders `bands`).
    let mut ordered: Vec<&Band> = bands.iter().collect();
    ordered.sort_by_key(|b| (b.min_zoom, b.max_zoom));

    for band in ordered {
        let archive = BandArchive::open(&band.input, &band.layer, diagnostics)?;
        // #495: catch a band whose declared range the archive cannot honor
        // before any tile is touched.
        let fit = check_band_zoom_range(band, &archive, allow_missing_zooms, diagnostics)?;
        agree_tile_type(&mut tile_type, band, &archive, &mut writer)?;
        track_band_bounds(
            band,
            &archive,
            &mut union,
            &mut bands_without_bounds,
            diagnostics,
        );
        let mut n = 0usize;
        let mut skipped = 0usize;
        archive.for_each_tile(|z, x, y, data| {
            if z < band.min_zoom || z > band.max_zoom {
                skipped += 1;
                return Ok(());
            }
            ensure_ascending(&mut last_id, crate::pmtiles_writer::tile_id(z, x, y), band)?;
            // Hash the COMPRESSED bytes. Nothing is decompressed here, so the
            // uncompressed hash the writer's own path keys on is unavailable.
            // This is conservative: identical compressed bytes are certainly
            // identical tiles, so it can miss a duplicate (two band archives
            // written with different gzip settings) but never invents one.
            append_compressed_tile(
                &mut writer,
                crate::tile::TileCoord { z, x, y },
                data,
                data.len(),
            )?;
            n += 1;
            Ok(())
        })?;
        log_band_skip(band, skipped, fit);
        skipped_total += skipped;
        total_tiles += n;
        per_band.push((band.layer.clone(), band.min_zoom, band.max_zoom, n));
        layers.push(archive.layer_meta(band));
    }

    finish_merge(
        writer,
        union,
        layers,
        per_band,
        MergeTally {
            skipped_total,
            recounted: Some(LayerFeatures::new()),
            bands_without_bounds,
            total_tiles,
            publication,
            bands_without_metadata,
        },
        output,
        diagnostics,
    )
}

/// Fold one band's `fields` object into the layer's accumulated one (#372).
///
/// A layer's bands are meant to be the same layer at different zooms, so
/// `vector_layers[].fields` — what a client introspects to discover a layer's
/// attributes — has to be their union. Keeping the first non-empty object
/// instead dropped every other band's attributes, and #389 made even
/// identical schemas diverge legitimately (`coalesced_count` is withheld from
/// a band whose counter never went above 1).
///
/// A field two bands type differently is a genuine schema disagreement: keep
/// the first and say so, rather than resolve it silently. "First" means
/// whichever band this function was called for *first* — i.e. whichever
/// band's `fields` was folded into `into` earliest by the `for l in layers`
/// loop in [`finish_merge`] — and that loop order is **not** the same on the
/// two merge paths: on the shared-zoom path (bands share a zoom, #385) it is
/// argument order, the order `bands` was given to [`merge_bands`]; on the
/// disjoint path it is coarsest-band-first, the `min_zoom`-sorted order
/// `merge_bands` builds for tile-id ordering (#404), regardless of how the
/// caller listed the bands. Both are "first bands processed", not "first
/// bands as typed" — the disjoint path's sort runs before this ever sees a
/// field.
pub(crate) fn union_fields(
    into: &mut Value,
    from: Value,
    layer: &str,
    diagnostics: &crate::diagnostics::Diagnostics,
) {
    let Value::Object(from) = from else { return };
    if !into.is_object() {
        *into = json!({});
    }
    let Some(target) = into.as_object_mut() else {
        return;
    };
    for (name, ty) in from {
        match target.get(&name) {
            None => {
                target.insert(name, ty);
            }
            // `{first}`/`{ty}` would print through `Value`'s JSON `Display`,
            // wrapping a string type like "Number" in literal double quotes
            // ("Number" not Number). `field_type_str` unwraps a JSON string
            // to its bare text and only falls back to the JSON form for a
            // field type that is not (or no longer) a plain string.
            Some(first) if *first != ty => diagnostics.warn(format!(
                "layer {layer:?}: bands disagree on the type of field {name:?} \
                 ({} and {}); keeping {}",
                field_type_str(first),
                field_type_str(&ty),
                field_type_str(first),
            )),
            Some(_) => {}
        }
    }
}

/// A `vector_layers[].fields` value's bare text, without the JSON quoting
/// `Value`'s `Display` would add around a string type like `"Number"`.
fn field_type_str(v: &Value) -> String {
    v.as_str()
        .map(str::to_owned)
        .unwrap_or_else(|| v.to_string())
}

/// Bookkeeping neither branch of [`merge_bands_with_options`] can finish
/// alone, threaded into [`finish_merge`] as one value to keep its argument
/// count down.
struct MergeTally {
    skipped_total: usize,
    /// [`MergeAppend::recounted`].
    recounted: Option<LayerFeatures>,
    bands_without_bounds: Vec<String>,
    total_tiles: usize,
    publication: Resolved,
    bands_without_metadata: Vec<String>,
}

/// The merged archive's per-layer `tilestats` (#821): each layer's feature
/// count summed over its bands, and its merged field count. `None`, and no
/// `tilestats` at all, unless every band carried a count and gave every tile
/// it holds to the merge: a band cut to part of its archive's zooms would
/// overstate its layer.
fn layer_stats(
    vector_layers: &Value,
    counts: &std::collections::BTreeMap<String, Option<u64>>,
    skipped_total: usize,
) -> Option<Vec<(String, u64, usize)>> {
    if skipped_total > 0 {
        return None;
    }
    vector_layers
        .as_array()?
        .iter()
        .map(|l| {
            let id = l["id"].as_str()?;
            let fields = l["fields"].as_object().map_or(0, serde_json::Map::len);
            Some((id.to_string(), (*counts.get(id)?)?, fields))
        })
        .collect()
}

/// A layer's `tilestats` feature count in an archive's metadata.
pub(crate) fn tilestats_count(metadata: &Value, layer: &str) -> Option<u64> {
    metadata["tilestats"]["layers"]
        .as_array()?
        .iter()
        .find(|l| l["layer"].as_str() == Some(layer))?["count"]
        .as_u64()
}

/// Write the merged `vector_layers` and `tilestats` of `layers`, for
/// `pyramid` and `merge` alike. A layer holds what its inputs counted and
/// what `recounted` adds; `None` writes no `tilestats`.
pub(crate) fn set_merged_layers(
    writer: &mut StreamingPmtilesWriter,
    layers: Vec<LayerMeta>,
    skipped_total: usize,
    recounted: Option<&LayerFeatures>,
    diagnostics: &crate::diagnostics::Diagnostics,
) {
    // Several bands may share a layer name (the aggregate bands do). Collapse
    // them into one entry spanning their combined zooms, or a client sees the
    // same layer declared twice with conflicting ranges.
    let mut counts = std::collections::BTreeMap::<String, Option<u64>>::new();
    for l in &layers {
        let sum = counts.entry(l.id.clone()).or_insert(Some(0));
        // Untrusted metadata: an overflowing sum writes no tilestats.
        *sum = sum.zip(l.feature_count).and_then(|(a, b)| a.checked_add(b));
    }
    for (layer, sum) in &mut counts {
        let more = recounted.map(|r| r.get(layer).copied().unwrap_or(0));
        *sum = sum
            .zip(more)
            .and_then(|(n, more)| n.checked_add_signed(more));
    }
    let vector_layers = vector_layers_json(layers, diagnostics);
    if let Some(stats) = layer_stats(&vector_layers, &counts, skipped_total) {
        writer.set_layer_stats(stats);
    }
    writer.set_vector_layers_json(vector_layers.to_string());
}

/// The tail shared by both merge paths: bounds, `vector_layers`, finalize.
fn finish_merge(
    mut writer: StreamingPmtilesWriter,
    union: Option<TileBounds>,
    layers: Vec<LayerMeta>,
    per_band: Vec<(String, u8, u8, usize)>,
    tally: MergeTally,
    output: &Path,
    diagnostics: &crate::diagnostics::Diagnostics,
) -> Result<PyramidReport, PyramidError> {
    match union {
        Some(b) => writer.set_bounds(&b),
        // Leaving the header bounds unset is no worse than the degenerate box
        // an unusable union would write, and it does not invent an extent.
        None => diagnostics.warn(
            "no band archive carried usable bounds; the merged archive's bounds are left unset"
                .to_owned(),
        ),
    }

    set_merged_layers(
        &mut writer,
        layers,
        tally.skipped_total,
        tally.recounted.as_ref(),
        diagnostics,
    );
    writer.finalize(output).map_err(|e| Error::at(output, e))?;

    let sink = diagnostics;
    sink.record(Diagnostic::PyramidSharedTiles {
        count: per_band
            .iter()
            .map(|b| b.3)
            .sum::<usize>()
            .saturating_sub(tally.total_tiles),
    });
    sink.record(Diagnostic::PyramidSkippedTiles {
        count: tally.skipped_total,
    });
    sink.record(Diagnostic::PyramidMissingBounds {
        count: tally.bands_without_bounds.len(),
    });
    sink.record(Diagnostic::PyramidMetadataConflict {
        count: tally.publication.conflicts.len(),
    });
    sink.record(Diagnostic::PyramidMissingMetadata {
        count: tally.bands_without_metadata.len(),
    });
    Ok(PyramidReport {
        diagnostics: sink.snapshot(),
        total_tiles: tally.total_tiles,
        per_band_tiles: per_band,
        skipped: tally.skipped_total,
        bands_without_bounds: tally.bands_without_bounds,
        metadata: tally.publication.metadata,
        metadata_conflicts: tally.publication.conflicts,
        bands_without_metadata: tally.bands_without_metadata,
    })
}

/// Fuzz hook (#424): treat `bytes` as a whole PMTiles archive and put it
/// through everything `merge_bands` does to a `--band` input short of
/// writing output: [`BandArchive::open`] (header, directory walk, metadata
/// layer parse), the zoom-range and bounds queries, and a full
/// [`BandArchive::for_each_tile`] pass reading every addressed tile body.
///
/// Returns the number of tiles handed out. The archive goes through a temp
/// file because the reader is `pread`-based by design (#498). Only the
/// `fuzz/` crate calls this; the `fuzzing` feature is never on in a normal
/// build.
#[cfg(feature = "fuzzing")]
#[doc(hidden)]
pub fn fuzz_band_archive(bytes: &[u8]) -> Result<u64, PyramidError> {
    use std::io::Write as _;
    let mut file = tempfile::NamedTempFile::new().map_err(PyramidError::Io)?;
    file.write_all(bytes).map_err(PyramidError::Io)?;
    file.flush().map_err(PyramidError::Io)?;

    let diagnostics = &crate::diagnostics::Diagnostics::default();
    let band = BandArchive::open(file.path(), "", diagnostics)?;
    let _ = band.bounds();
    let actual = band.actual_zoom_range()?;
    let _ = band.declared_zoom_range(actual.is_some());
    let mut tiles = 0u64;
    band.for_each_tile(|_z, _x, _y, _data| {
        tiles += 1;
        Ok(())
    })?;
    Ok(tiles)
}

/// Fuzz hook (#633): read `bytes` as an input archive's metadata JSON, the
/// way `pyramid` and `merge` read its `vector_layers`.
///
/// The first two bytes are the archive header's `(min_zoom, max_zoom)`,
/// folded into the range `Header::from_bytes` guarantees (`lo <= hi <=
/// MAX_TILE_ID_ZOOM`); the rest is the JSON. Runs the `--band` metadata parse
/// ([`parse_layers`], both with no label and with the first layer's id), then
/// `merge`'s layer collection: [`layer_zoom_range`] on every entry,
/// [`declared_zoom_range`], and [`vector_layers_json`] over the layers twice
/// so every id collides and [`union_fields`] runs. Panics if any range that
/// comes back is not a zoom range. Only the `fuzz/` crate calls this; the
/// `fuzzing` feature is never on in a normal build.
#[cfg(feature = "fuzzing")]
#[doc(hidden)]
pub fn fuzz_layer_zooms(bytes: &[u8]) -> Result<Value, PyramidError> {
    let check = |(lo, hi): (u8, u8)| {
        assert!(
            lo <= hi && hi <= MAX_TILE_ID_ZOOM,
            "z{lo}..z{hi} is not a zoom range"
        );
    };
    let [a, b, json @ ..] = bytes else {
        return Err(PyramidError::Bands("short input".into()));
    };
    let (a, b) = (a % (MAX_TILE_ID_ZOOM + 1), b % (MAX_TILE_ID_ZOOM + 1));
    let header = (a.min(b), a.max(b));
    let path = Path::new("fuzz.pmtiles");

    let diagnostics = &crate::diagnostics::Diagnostics::silent();
    let parsed = parse_layers(json, Compression::None, header, path, "", diagnostics)?;
    parsed.zooms.iter().copied().for_each(check);
    check(declared_zoom_range(header, true, parsed.zooms.clone()));
    check(declared_zoom_range(header, false, parsed.zooms));
    if let Some(first) = parsed.ids.first() {
        parse_layers(json, Compression::None, header, path, first, diagnostics)?;
    }

    let Ok(meta) = serde_json::from_slice::<Value>(json) else {
        return Ok(Value::Null);
    };
    let mut layers = Vec::new();
    for l in meta
        .get("vector_layers")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let Some(id) = l.get("id").and_then(Value::as_str) else {
            continue;
        };
        let (minzoom, maxzoom) = layer_zoom_range(l, header, path, diagnostics);
        check((minzoom, maxzoom));
        layers.push(LayerMeta {
            id: id.to_string(),
            minzoom,
            maxzoom,
            fields: l
                .get("fields")
                .filter(|f| f.is_object())
                .cloned()
                .unwrap_or_else(|| Value::Object(Default::default())),
            feature_count: None,
        });
    }
    check(declared_zoom_range(
        header,
        true,
        layers.iter().map(|l| (l.minzoom, l.maxzoom)),
    ));
    let doubled = layers
        .iter()
        .cloned()
        .chain(layers.iter().cloned())
        .collect();
    Ok(vector_layers_json(doubled, diagnostics))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::archive_index::ArchiveError;
    use crate::overview::config::ConfigError;
    use crate::pmtiles_writer::{
        decode_directory, offsets_are_clustered, tile_id_to_zxy, DirEntry, MAX_LEAF_DIRECTORIES,
    };
    use prost::Message;
    use std::collections::HashMap;

    /// #445: `parse_bands` names a missing local input instead of letting
    /// the reader fail later without a path.

    #[test]
    fn cell_band_uses_the_selected_profile() {
        let mut opts = PyramidOptions::default();
        opts.export.profile = crate::MemoryProfile::Speed;
        assert_eq!(cell_resources(&opts).profile, crate::MemoryProfile::Speed);
    }
    #[test]
    fn parse_bands_names_a_missing_input() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("nope.parquet");
        let err = parse_bands(&[format!("0-5:{}", missing.display())]).unwrap_err();
        assert!(err.starts_with("band input not found: "), "{err}");
        assert!(err.contains("nope.parquet"), "{err}");
        assert!(!err.contains("hint"), "{err}");
    }

    /// The `=LAYER` escape form strips a trailing `=X`; when the unstripped
    /// path exists, the error says so.
    #[test]
    fn parse_bands_hints_at_a_stripped_equals_layer() {
        let dir = tempfile::tempdir().unwrap();
        let hive = dir.path().join("admin:country_code=BR");
        std::fs::create_dir(&hive).unwrap();
        let spec = format!("0-13={}", hive.display());
        let err = parse_bands(&[spec]).unwrap_err();
        assert!(err.starts_with("band input not found: "), "{err}");
        assert!(err.contains("hint: "), "{err}");
        assert!(err.contains("exists"), "{err}");

        // Same spelling, nothing on disk: still the hint, without "exists".
        let gone = dir.path().join("other:country_code=FR");
        let err = parse_bands(&[format!("0-13={}", gone.display())]).unwrap_err();
        assert!(err.contains("hint: the trailing \"=FR\""), "{err}");
    }

    /// Remote URLs and globs are resolved by the reader, so they skip the
    /// existence check.
    #[test]
    fn parse_bands_defers_urls_and_globs() {
        let bands = parse_bands(&[
            "0-5:s3://bucket/a.parquet:a",
            "6-9:/nonexistent/dir/*.parquet:b",
        ])
        .unwrap();
        assert_eq!(bands.len(), 2);
        assert_eq!(bands[0].layer, "a");
        assert_eq!((bands[1].min_zoom, bands[1].max_zoom), (6, 9));
    }

    /// #820: a presigned band URL keeps its whole query (the reader sends
    /// it) in both spellings, takes its layer from its path, and is never
    /// shown with its query.
    #[test]
    fn a_presigned_band_url_keeps_its_query_but_never_shows_it() {
        let url = "https://h/a.parquet?X-Amz-Signature=SECRET&X-Amz-Expires=60";
        for spec in [format!("0-5={url}"), format!("0-5:{url}")] {
            let bands = parse_bands(&[spec.as_str()]).unwrap();
            assert_eq!(
                (bands[0].input.to_str(), bands[0].layer.as_str()),
                (Some(url), "a")
            );
            assert_eq!(band_label(&bands[0]), "a (https://h/a.parquet?<redacted>)");
        }
        // A separator inside the query is not a layer separator.
        for spec in [
            "0-5=https://h/a.parquet?X-Amz-Signature=SECRET",
            "0-5:https://h/a.parquet?st=00:00&sig=SECRET",
            "0-5:https://h/a.parquet?sv=1&se=2026-11-11T12:00:00Z&sig=SECRET",
            "0-5:https://h/a.parquet?sig=SECRET&se=2026-11-11T12:00:00Z",
            "0-5=https://h/a.parquet?token=prefix=SECRET",
            "0-5=https://h/a.parquet?X-Amz-Signature=SECRET=",
        ] {
            let bands = parse_bands(&[spec]).unwrap();
            assert_eq!(bands[0].layer, "a", "{spec}");
            let input = bands[0].input.to_string_lossy();
            assert_eq!(input, spec[4..], "{spec}");
        }
        // An implicit layer comes from the URL's path, not its query.
        let bands = parse_bands(&["0-5:https://h/download?path=/dataset&sig=SECRET"]).unwrap();
        assert_eq!(bands[0].layer, "download");
        let err = remote_archive_rejection(Path::new("https://h/a.pmtiles?sig=SECRET")).unwrap();
        assert!(!err.contains("SECRET"), "{err}");
        // A refused spec is named without its query too.
        for spec in [
            format!("9-5:{url}:a"),
            format!("9-5: {url}:a"),
            format!("9-5:\u{2003}{url}:a"),
            format!("0-5{url}"),
            "9-5:http://bob:SECRET@h/a".into(),
            "0-5http://bob:SECRET@h/a".into(),
        ] {
            let err = parse_bands(&[spec]).unwrap_err();
            assert!(
                err.contains("<redacted") && !err.contains("SECRET"),
                "{err}"
            );
        }
    }

    /// Spec and set errors come through unchanged, before any existence
    /// check.
    #[test]
    fn parse_bands_propagates_parse_and_validation_errors() {
        let none: [&str; 0] = [];
        assert!(parse_bands(&none).unwrap_err().contains("at least one"));
        assert!(parse_bands(&["nonsense"]).is_err());
        let err = parse_bands(&["0-5:/x/a.parquet:l", "5-9:/x/b.parquet:l"]).unwrap_err();
        assert!(err.contains("overlap"), "{err}");
    }

    /// A band input is classified by content, not by name: `.pmtiles` is a
    /// convention and a source can be a glob, a directory or a URL that no
    /// extension rule would get right.
    #[test]
    fn band_input_kind_is_detected_by_content() {
        let dir = tempfile::tempdir().unwrap();

        // Real PMTiles magic, misleading extension.
        let archive = dir.path().join("looks-like-data.parquet");
        std::fs::write(&archive, b"PMTiles\x03rest-of-header").unwrap();
        assert_eq!(classify_band_input(&archive), BandSource::Archive);

        // Real parquet magic, misleading extension.
        let source = dir.path().join("looks-like-an-archive.pmtiles");
        std::fs::write(&source, b"PAR1........").unwrap();
        assert_eq!(classify_band_input(&source), BandSource::Source);

        // A glob, a directory and a remote URL are all sources: a band archive
        // is always one local file.
        assert_eq!(
            classify_band_input(Path::new("/data/cells/*.parquet")),
            BandSource::Source
        );
        assert_eq!(classify_band_input(dir.path()), BandSource::Source);
        assert_eq!(
            classify_band_input(Path::new("s3://bucket/cells.parquet")),
            BandSource::Source
        );

        // A file too short to hold the magic is not an archive.
        let stub = dir.path().join("tiny");
        std::fs::write(&stub, b"PM").unwrap();
        assert_eq!(classify_band_input(&stub), BandSource::Source);
    }

    /// The one-shot form (#345): GeoParquet in, one banded archive out. Each
    /// band contributes tiles only within its own zoom range, and the bands
    /// share a layer name — the FIRMS shape, where a coarse aggregate
    /// and a fine one are the same layer to a client.
    #[test]
    fn build_pyramid_tiles_geoparquet_bands_into_one_archive() {
        let dir = tempfile::tempdir().unwrap();
        let coarse = dir.path().join("coarse.parquet");
        let fine = dir.path().join("fine.parquet");
        write_cell_source(&coarse, 40, 0.6);
        write_cell_source(&fine, 120, 0.2);

        let out = dir.path().join("pyramid.pmtiles");
        let bands = vec![
            Band {
                input: coarse.clone(),
                layer: "aggregate".to_string(),
                min_zoom: 0,
                max_zoom: 2,
                cells: None,
                cell_resolution: None,
            },
            Band {
                input: fine.clone(),
                layer: "aggregate".to_string(),
                min_zoom: 3,
                max_zoom: 4,
                cells: None,
                cell_resolution: None,
            },
        ];
        let report = build_pyramid(
            &bands,
            &out,
            &PyramidOptions {
                work_dir: Some(dir.path().to_path_buf()),
                ..Default::default()
            },
        )
        .unwrap();

        assert_eq!(report.per_band_tiles.len(), 2);
        assert!(report.total_tiles > 0);
        assert_eq!(
            report.skipped, 0,
            "every tile must fall inside its band's declared range"
        );

        // Each band owns its zooms exclusively.
        let zooms = archive_zooms(&out);
        assert_eq!(
            zooms,
            vec![0, 1, 2, 3, 4],
            "the merged archive must span every band's range"
        );

        // #791: each band's intermediate overview and archive are published
        // onto a missing path, not over a placeholder file (ext4 flushes the
        // whole file inside a rename over an existing one).
        let (published, over_existing) =
            crate::atomic_output::renames_over_existing(dir.path(), "tylertoo-pyramid-");
        assert_eq!(published, 4, "two bands publish an overview and an archive");
        assert!(
            over_existing.is_empty(),
            "renamed over an existing file: {over_existing:?}"
        );

        // Intermediates are cleaned up: only the output remains.
        let leftovers: Vec<String> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.starts_with("tylertoo-pyramid-"))
            .collect();
        assert!(leftovers.is_empty(), "left behind {leftovers:?}");
    }

    /// #385: two GeoParquet bands that name different layers may cover the
    /// same zooms — tippecanoe's `-L`. Each is tiled on its own ladder and
    /// the archive carries both layers at the shared zooms.
    #[test]
    fn build_pyramid_layers_two_sources_over_the_same_zooms() {
        use prost::Message;

        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.parquet");
        let b = dir.path().join("b.parquet");
        write_cell_source(&a, 40, 0.6);
        write_cell_source(&b, 40, 0.6);

        let out = dir.path().join("layers.pmtiles");
        let bands = vec![
            Band {
                input: a,
                layer: "2024".to_string(),
                min_zoom: 0,
                max_zoom: 3,
                cells: None,
                cell_resolution: None,
            },
            Band {
                input: b,
                layer: "2025".to_string(),
                min_zoom: 0,
                max_zoom: 3,
                cells: None,
                cell_resolution: None,
            },
        ];
        let report = build_pyramid(
            &bands,
            &out,
            &PyramidOptions {
                work_dir: Some(dir.path().to_path_buf()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(report.per_band_tiles.len(), 2);
        assert_eq!(archive_zooms(&out), vec![0, 1, 2, 3]);

        // Identical sources ⇒ identical tile sets ⇒ every tile carries both
        // layers, in band order. Reading the merged output back like this
        // has no single band label to match, so "" and the fallback-to-
        // first-entry path are expected here.
        let archive =
            BandArchive::open(&out, "", &crate::diagnostics::Diagnostics::default()).unwrap();
        let mut tiles = 0;
        archive
            .for_each_tile(|_, _, _, data| {
                let plain = compression::decompress_capped(data, Compression::Gzip, MAX_TILE_BYTES)
                    .unwrap();
                let names: Vec<String> = crate::vector_tile::Tile::decode(plain.as_slice())
                    .unwrap()
                    .layers
                    .into_iter()
                    .map(|l| l.name)
                    .collect();
                assert_eq!(names, vec!["2024", "2025"]);
                tiles += 1;
                Ok(())
            })
            .unwrap();
        assert_eq!(tiles, report.total_tiles);

        let meta: Value = serde_json::from_str(&read_metadata(&out)).unwrap();
        let ids: Vec<&str> = meta["vector_layers"]
            .as_array()
            .unwrap()
            .iter()
            .map(|l| l["id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, vec!["2024", "2025"]);
    }

    /// Bands may mix kinds: an already-tiled archive alongside a source that
    /// this call tiles. Both spellings are `--band LO-HI:PATH[:LAYER]`.
    #[test]
    fn build_pyramid_mixes_pre_tiled_and_source_bands() {
        let dir = tempfile::tempdir().unwrap();

        // Band 1: tile a source the normal way, standing in for an archive a
        // previous run produced.
        let src = dir.path().join("pre.parquet");
        write_cell_source(&src, 30, 0.6);
        let pre = dir.path().join("pre.pmtiles");
        build_pyramid(
            &[Band {
                input: src,
                layer: "aggregate".to_string(),
                min_zoom: 0,
                max_zoom: 1,
                cells: None,
                cell_resolution: None,
            }],
            &pre,
            &PyramidOptions {
                work_dir: Some(dir.path().to_path_buf()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(classify_band_input(&pre), BandSource::Archive);

        // Band 2: a source, tiled now.
        let fine = dir.path().join("fine.parquet");
        write_cell_source(&fine, 90, 0.25);

        let out = dir.path().join("mixed.pmtiles");
        let report = build_pyramid(
            &[
                Band {
                    input: pre,
                    layer: "aggregate".to_string(),
                    min_zoom: 0,
                    max_zoom: 1,
                    cells: None,
                    cell_resolution: None,
                },
                Band {
                    input: fine,
                    layer: "features".to_string(),
                    min_zoom: 2,
                    max_zoom: 3,
                    cells: None,
                    cell_resolution: None,
                },
            ],
            &out,
            &PyramidOptions {
                work_dir: Some(dir.path().to_path_buf()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(report.skipped, 0);
        assert_eq!(archive_zooms(&out), vec![0, 1, 2, 3]);
    }

    /// The premise of a band is that its input is already the right resolution
    /// for the zooms it owns, so the default must not generalize it away —
    /// that is the #360 failure the pyramid exists to sidestep.
    #[test]
    fn build_pyramid_defaults_to_verbatim_bands() {
        assert!(
            PyramidOptions::default().convert.is_verbatim(),
            "a pyramid band must be tiled as given by default"
        );
        assert_eq!(
            PyramidOptions::default().export.tile_size_limit,
            None,
            "a size valve that sheds features is not verbatim either"
        );
        assert_eq!(
            PyramidOptions::default().export.compressed_tile_size_limit,
            None,
            "nor is one on the compressed tile (#761 made it a default)"
        );
    }

    /// An overlapping range is caught before any band is tiled, so a mistake
    /// costs an error rather than a full conversion.
    #[test]
    fn build_pyramid_rejects_overlap_before_doing_work() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("cells.parquet");
        write_cell_source(&src, 20, 0.5);
        let out = dir.path().join("out.pmtiles");

        let err = build_pyramid(
            &[
                Band {
                    input: src.clone(),
                    layer: "a".to_string(),
                    min_zoom: 0,
                    max_zoom: 3,
                    cells: None,
                    cell_resolution: None,
                },
                Band {
                    input: src,
                    layer: "a".to_string(),
                    min_zoom: 3,
                    max_zoom: 5,
                    cells: None,
                    cell_resolution: None,
                },
            ],
            &out,
            &PyramidOptions::default(),
        )
        .unwrap_err();
        assert!(format!("{err}").contains("overlap at zoom 3"), "{err}");
        assert!(!out.exists(), "nothing should be written on a bad plan");
    }

    /// #514 issue #4: a pre-tiled Archive band's zoom range is validated
    /// before any Source band is tiled, not only inside `merge_bands` after
    /// every GeoParquet band has already been fully converted and exported.
    ///
    /// Ordering observable: the Source band here points at a GeoParquet file
    /// that does not exist, so tiling it fails immediately with a "convert
    /// failed" error. The Archive band's range is disjoint from its
    /// archive's declared header. If the archive's range were only checked
    /// at the merge site, `build_pyramid`'s sequential
    /// loop would reach and fail on the Source band first, and the error
    /// returned would be the "convert failed" one. Getting the zoom-range
    /// error instead proves the Archive band was validated up front, before
    /// the Source band was ever touched.
    #[test]
    fn build_pyramid_validates_archive_band_ranges_before_tiling_source_bands() {
        let dir = tempfile::tempdir().unwrap();

        let archive = dir.path().join("archive.pmtiles");
        write_band(
            &archive,
            "pre",
            &[(3, 1, 1), (4, 2, 2), (5, 4, 4)],
            TileBounds::new(-1.0, -1.0, 1.0, 1.0),
            &[],
        );

        // Never written -- if this band were tiled at all, `convert` would
        // fail on the missing file before the archive band's range is even
        // looked at.
        let missing_source = dir.path().join("does-not-exist.parquet");
        let out = dir.path().join("out.pmtiles");

        let err = build_pyramid(
            &[
                Band {
                    input: missing_source,
                    layer: "fine".to_string(),
                    min_zoom: 6,
                    max_zoom: 7,
                    cells: None,
                    cell_resolution: None,
                },
                Band {
                    input: archive,
                    layer: "pre".to_string(),
                    min_zoom: 8,
                    max_zoom: 10,
                    cells: None,
                    cell_resolution: None,
                },
            ],
            &out,
            &PyramidOptions::default(),
        )
        .unwrap_err();
        let msg = format!("{err}");
        assert!(
            msg.contains("z8-10") && msg.contains("z3-5") && msg.contains("declares"),
            "expected the archive band's zoom-range error, got: {msg}"
        );
        assert!(
            !msg.contains("convert failed"),
            "the Source band must not have been tiled yet: {msg}"
        );
        assert!(!out.exists(), "nothing should be written on a bad plan");
    }

    /// #814: `max_zoom_simplify_factor` reaches each band's export, so it
    /// simplifies each band's own finest zoom and leaves every other zoom
    /// byte-identical.
    #[test]
    fn build_pyramid_max_zoom_simplify_changes_only_each_bands_finest_zoom() {
        use geo::{Geometry, LineString, Polygon};
        let dir = tempfile::tempdir().unwrap();
        // Each band's wiggle survives quantization at its finest zoom but sits
        // under one GSD there: z2 has GSD 0.088° and 0.022° units, z4 0.022°
        // and 0.0055° units. RDP sees twice the amplitude across a wiggle.
        let wiggly = |name: &str, amplitude: f64| {
            let geoms: Vec<Option<Geometry<f64>>> = (0..4)
                .map(|i| {
                    let ring: Vec<(f64, f64)> = (0..400)
                        .map(|k| {
                            let a = f64::from(k) / 400.0 * std::f64::consts::TAU;
                            let r = 3.0 + if k % 2 == 0 { amplitude } else { -amplitude };
                            (-20.0 + f64::from(i) * 8.0 + r * a.cos(), 10.0 + r * a.sin())
                        })
                        .collect();
                    Some(Geometry::Polygon(Polygon::new(
                        LineString::from(ring),
                        vec![],
                    )))
                })
                .collect();
            let path = dir.path().join(name);
            crate::overview::testutil::write_input(&path, &geoms, true, None);
            path
        };
        let band = |input: PathBuf, min_zoom, max_zoom| Band {
            input,
            layer: "wiggly".to_string(),
            min_zoom,
            max_zoom,
            cells: None,
            cell_resolution: None,
        };
        let bands = vec![
            band(wiggly("coarse.parquet", 0.03), 0, 2),
            band(wiggly("fine.parquet", 0.008), 3, 4),
        ];
        let build = |factor: Option<f64>, name: &str| {
            let out = dir.path().join(name);
            let mut opts = PyramidOptions {
                work_dir: Some(dir.path().to_path_buf()),
                ..Default::default()
            };
            opts.export.max_zoom_simplify_factor = factor;
            build_pyramid(&bands, &out, &opts).unwrap();
            decoded_tiles(&out)
        };
        let (plain, simplified) = (
            build(Some(0.0), "plain.pmtiles"),
            build(Some(1.0), "s.pmtiles"),
        );
        assert_eq!(
            plain.keys().collect::<Vec<_>>(),
            simplified.keys().collect::<Vec<_>>()
        );
        let mut changed = std::collections::BTreeSet::new();
        for (id, raw) in &plain {
            if simplified[id] != *raw {
                changed.insert(crate::pmtiles_writer::tile_id_to_zxy(*id).unwrap().0);
            }
        }
        assert_eq!(
            changed.into_iter().collect::<Vec<_>>(),
            vec![2, 4],
            "only each band's finest zoom may change"
        );
    }

    /// Every addressed tile's decompressed bytes, by tile id.
    fn decoded_tiles(path: &Path) -> std::collections::BTreeMap<u64, Vec<u8>> {
        let bytes = std::fs::read(path).unwrap();
        let header = Header::from_bytes(&bytes[..127]).unwrap();
        let mut out = std::collections::BTreeMap::new();
        for e in crate::pmtiles_writer::read_all_entries(&bytes, &header).unwrap() {
            let start = (header.tile_data_offset + e.offset) as usize;
            let raw = compression::decompress(
                &bytes[start..start + e.length as usize],
                header.tile_compression,
            )
            .unwrap();
            for r in 0..u64::from(e.run_length) {
                out.insert(e.tile_id + r, raw.clone());
            }
        }
        out
    }

    #[test]
    fn pyramid_retains_overviews_only_for_shared_capped_zooms() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("input.parquet");
        write_cell_source(&input, 10, 0.6);
        for (cap, other_min, expected) in [
            (None, 0, 0),
            (Some(0), 0, 0),
            (Some(1000), 3, 0),
            (Some(1000), 0, 1),
        ] {
            let opts = PyramidOptions {
                export: ExportOptions {
                    tile_size_limit: cap,
                    compressed_tile_size_limit: None,
                    ..Default::default()
                },
                work_dir: Some(dir.path().to_path_buf()),
                ..Default::default()
            };
            let bands = [
                Band::new(&input, "a", 0, 2),
                Band::new(&input, "b", other_min, 3),
            ];
            let shared_zooms = shared_cap_zooms(&bands, &opts.export);
            let named = |suffix: &str| {
                crate::atomic_output::reserve_path("retained-", suffix, Some(dir.path())).map_err(
                    |error| PyramidError::BandWorkFile {
                        layer: "a".into(),
                        error,
                    },
                )
            };
            let (archive, overviews) = tile_source_band(
                &input,
                &bands[0],
                (0, 2),
                &opts.convert,
                &opts,
                &crate::diagnostics::Diagnostics::default(),
                SourceBandWork {
                    named: &named,
                    shared_zooms: &shared_zooms,
                    export: &opts.export,
                    held: &mut BTreeSet::new(),
                    later: &[],
                },
            )
            .unwrap();
            assert_eq!(overviews.len(), expected);
            assert!(overviews.iter().all(|(path, _)| path.exists()));
            if expected > 0 {
                // Another layer can have no tiles at a shared zoom.
                // Its shorter actual range must not transfer ownership.
                let actual = [Band::new(&input, "a", 0, 2), Band::new(&input, "b", 3, 3)];
                assert_eq!(
                    merge_cap_zooms(&actual, Some((&opts.export, &[])), &shared_zooms),
                    shared_zooms
                );
            }
            // Input plus the archive's private directory and any retained
            // overview directories. No other overview remains on disk.
            assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), expected + 2);
            drop((archive, overviews));
            assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
        }
    }

    /// #872: a band exports its archive while its intermediate exists, so the
    /// disk preflight prices the archive too.
    #[test]
    fn a_source_band_prices_its_archive_in_the_disk_preflight() {
        let logging = crate::test_log::install();
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("band.parquet");
        write_cell_source(&input, 40, 0.6);
        let opts = PyramidOptions {
            work_dir: Some(dir.path().to_path_buf()),
            ..Default::default()
        };
        let named = |suffix: &str| -> Result<Reserved, PyramidError> {
            Ok(
                crate::atomic_output::reserve_path("tylertoo-pyramid-", suffix, Some(dir.path()))
                    .unwrap(),
            )
        };
        crate::test_log::take_thread_lines();
        tile_source_band(
            &input,
            &Band::new(&input, "layer", 0, 2),
            (0, 2),
            &ConvertOptions::default(),
            &opts,
            &crate::diagnostics::Diagnostics::default(),
            SourceBandWork {
                named: &named,
                shared_zooms: &[],
                export: &opts.export,
                held: &mut BTreeSet::new(),
                later: &[],
            },
        )
        .unwrap();
        if logging {
            let lines = crate::test_log::take_thread_lines();
            assert!(
                lines
                    .iter()
                    .any(|l| l.starts_with("[disk] after pass 1") && l.contains("output archive")),
                "{lines:#?}"
            );
        }
    }

    /// A grid of uniform cells: the shape of a DGGS aggregate band.
    fn write_cell_source(path: &Path, n: usize, size: f64) {
        use geo::{Geometry, LineString, Polygon};

        let side = (n as f64).sqrt().ceil() as usize;
        let geoms: Vec<Option<Geometry<f64>>> = (0..n)
            .map(|i| {
                let (x, y) = (
                    -20.0 + (i % side) as f64 * size * 1.2,
                    10.0 + (i / side) as f64 * size * 1.2,
                );
                Some(Geometry::Polygon(Polygon::new(
                    LineString::from(vec![
                        (x, y),
                        (x + size, y),
                        (x + size, y + size),
                        (x, y + size),
                        (x, y),
                    ]),
                    vec![],
                )))
            })
            .collect();
        crate::overview::testutil::write_input(path, &geoms, true, None);
    }

    /// The distinct zooms present in a PMTiles archive, ascending.
    fn archive_zooms(path: &Path) -> Vec<u8> {
        let bytes = std::fs::read(path).unwrap();
        let header = Header::from_bytes(&bytes[..127]).unwrap();
        let root = compression::decompress_capped(
            &bytes[header.root_dir_offset as usize
                ..(header.root_dir_offset + header.root_dir_length) as usize],
            Compression::Gzip,
            MAX_INTERNAL_BYTES,
        )
        .unwrap();
        let mut zooms: Vec<u8> = decode_directory(&root)
            .unwrap()
            .iter()
            .filter(|e| e.run_length > 0)
            .map(|e| tile_id_to_zxy(e.tile_id).unwrap().0)
            .collect();
        zooms.sort_unstable();
        zooms.dedup();
        zooms
    }

    /// #332: `SYSTEM:` after the range makes a cell band, in both forms;
    /// anything else is the plain band it always was.
    #[test]
    fn band_parses_a_cell_system() {
        let b = Band::parse("0-7:h3:places.parquet:density").unwrap();
        assert_eq!(b.cells, Some(CellSystem::H3));
        assert_eq!(b.input, PathBuf::from("places.parquet"));
        assert_eq!(
            (b.layer.as_str(), b.min_zoom, b.max_zoom),
            ("density", 0, 7)
        );

        let b = Band::parse("0-5:grid:s3://bucket/pts.parquet").unwrap();
        assert_eq!(b.cells, Some(CellSystem::Grid));
        assert_eq!(b.input, PathBuf::from("s3://bucket/pts.parquet"));
        assert_eq!(b.layer, "pts");

        let b = Band::parse("2-4=a5=data/x=1/p.parquet=cells").unwrap();
        assert_eq!(b.cells, Some(CellSystem::A5));
        assert_eq!(b.input, PathBuf::from("data/x=1/p.parquet"));
        assert_eq!(b.layer, "cells");

        let b = Band::parse("0-3:s2:pts.parquet").unwrap();
        assert_eq!(b.cells, Some(CellSystem::S2));

        for (spec, resolution) in [
            ("0-3:h3@4:pts.parquet", 4),
            ("0-3=h3@4=pts.parquet", 4),
            ("0-3:a5@0:pts.parquet:x", 0),
        ] {
            let b = Band::parse(spec).unwrap();
            assert!(b.cells.is_some());
            assert_eq!(b.cell_resolution, Some(resolution), "{spec}");
            assert_eq!(b.input, PathBuf::from("pts.parquet"));
        }
        for bad in ["0-3:h3@:p", "0-3:h3@x:p", "0-3:h3@-1:p", "0-3:h3@256:p"] {
            assert!(
                matches!(
                    Band::parse(bad),
                    Err(BandSpecError::BadCellResolution { .. })
                ),
                "{bad}"
            );
        }
        for (system, finest) in [("grid", 30), ("h3", 15), ("s2", 30), ("a5", 29)] {
            let band = |res| Band::parse(&format!("0-3:{system}@{res}:p")).unwrap();
            validate_bands(&[band(finest)]).unwrap();
            let err = validate_bands(&[band(finest + 1)]).unwrap_err().to_string();
            assert!(err.contains(&format!("resolutions 0 to {finest}")), "{err}");
        }
        assert!(validate_bands(&[Band::new("p", "l", 0, 1).with_cell_resolution(3)]).is_err());

        let opts = PyramidOptions::default()
            .with_cell_column(Some("id".to_string()))
            .with_accumulate(vec![crate::overview::cluster::AccumulateSpec::new(
                "pct",
                crate::overview::cluster::AccumulateOp::PctCell,
            )]);
        for system in CellSystem::ALL {
            let band = Band::new("p", "l", 0, 1).with_cells(system);
            let checked = check_cell_bands(
                &[band],
                &[BandSource::Source],
                &opts,
                &crate::diagnostics::Diagnostics::default(),
            );
            let takes = matches!(system, CellSystem::H3 | CellSystem::A5);
            assert_eq!(checked.is_ok(), takes, "{system:?}");
        }

        // A cell under a tile unit wide collapses, whatever the tile's extent.
        let opts = PyramidOptions::default();
        for (spec, extent, warning) in [
            ("3-5:h3@7:p", 4096, None),
            ("0-5:h3@7:p", 4096, Some("at most 5 for z0")),
            ("0-5:h3@7:p", 4096, Some("below z3")),
            ("0-1:h3@7:p", 4096, Some("at its zooms")),
            ("0-5:grid@12:p", 256, Some("below z5")),
            ("0-5:grid@12:p", 256, Some("at most 7 for z0")),
            ("1-5:grid@12:p", 4096, None),
            ("5-8:grid@12:p", 32, Some("below z8")),
            ("0-5:grid@6:p", 32, Some("below z2")),
            ("0-5:grid@4:p", 32, None),
            ("5-8:grid@12:p", 32, Some("at most 9 for z5")),
        ] {
            let diagnostics = crate::diagnostics::Diagnostics::default();
            let band = Band::parse(spec).unwrap();
            let export = ExportOptions {
                extent,
                ..Default::default()
            };
            let opts = opts.clone().with_export(export);
            check_cell_bands(&[band], &[BandSource::Source], &opts, &diagnostics).unwrap();
            let found = diagnostics.snapshot();
            assert_eq!(found.len(), usize::from(warning.is_some()), "{found:?}");
            for (found, want) in found.iter().zip(warning) {
                assert!(found.to_string().contains(want), "{found}");
            }
        }

        for plain in [
            "0-5:./h3@4:x",
            "0-5:me@host/p.parquet:x",
            "0-5:cells_r5.parquet:aggregate",
            "0-5:h3.parquet:x",
            "0-5:./h3:x",
            "0-5:H3:x",
        ] {
            assert_eq!(Band::parse(plain).unwrap().cells, None, "{plain}");
        }
        assert!(matches!(
            Band::parse("0-5:h3:"),
            Err(BandSpecError::EmptyLayer { .. })
        ));
    }

    /// Points on a 0.01° lattice, with an `id` and a `name` column.
    fn write_points(path: &Path, n: usize) {
        let geoms: Vec<Option<geo::Geometry<f64>>> = (0..n)
            .map(|i| {
                let (x, y) = (
                    -74.0 + (i % 40) as f64 * 0.01,
                    40.6 + (i / 40) as f64 * 0.01,
                );
                Some(geo::Geometry::Point(geo::Point::new(x, y)))
            })
            .collect();
        crate::overview::testutil::write_input(path, &geoms, false, None);
    }

    /// Decoded `(zoom, cell) -> (point_count, id, name counts)` of a cell
    /// band archive, one entry per cell however many tiles hold it.
    fn decoded_cells(archive: &Path, dir: &Path) -> HashMap<(u8, String), (f64, f64, f64)> {
        use arrow_array::cast::AsArray;
        use arrow_array::types::Float64Type;
        use arrow_array::Array;
        let out = dir.join("decoded.parquet");
        crate::decode::decode_pmtiles(archive, &out, &crate::decode::DecodeOptions::default())
            .unwrap();
        let source = crate::input_set::ConvertSource::resolve_path(&out).unwrap();
        let plan = crate::input_set::ReadPlan {
            batch_size: 1 << 16,
            projection: None,
            row_groups: None,
        };
        let mut cells = HashMap::new();
        for batch in source.open_stream(&plan).unwrap() {
            let batch = batch.unwrap();
            let f64s = |name: &str| {
                let col = batch.column(batch.schema().index_of(name).unwrap());
                arrow_cast::cast(col, &arrow_schema::DataType::Float64).unwrap()
            };
            let zoom = f64s("zoom");
            let count = f64s("point_count");
            let id = f64s("id");
            let names: Vec<_> = batch
                .schema()
                .fields()
                .iter()
                .filter(|f| f.name().starts_with("name:"))
                .map(|f| f64s(f.name()))
                .collect();
            let cell = batch
                .column(batch.schema().index_of("cell").unwrap())
                .clone();
            let cell = cell.as_string::<i32>();
            for r in 0..batch.num_rows() {
                let named: f64 = names
                    .iter()
                    .map(|c| c.as_primitive::<Float64Type>())
                    .filter(|c| c.is_valid(r))
                    .map(|c| c.value(r))
                    .sum();
                let row = (
                    count.as_primitive::<Float64Type>().value(r),
                    id.as_primitive::<Float64Type>().value(r),
                    named,
                );
                let key = (
                    zoom.as_primitive::<Float64Type>().value(r) as u8,
                    cell.value(r).to_string(),
                );
                assert_eq!(
                    *cells.entry(key).or_insert(row),
                    row,
                    "a cell differs between tiles"
                );
            }
        }
        cells
    }

    /// #332 end to end: every zoom of a cell band partitions the input, its
    /// rollups add up, and finer zooms hold more cells.
    #[test]
    fn cell_bands_partition_the_input_at_every_zoom() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("pts.parquet");
        let n = 1000usize;
        write_points(&src, n);
        let id_sum = (0..n).sum::<usize>() as f64;
        for system in CellSystem::ALL {
            let out = dir.path().join(format!("{}.pmtiles", system.name()));
            let band = Band::new(&src, "density", 2, 9).with_cells(system);
            let report = build_pyramid(
                &[band],
                &out,
                &PyramidOptions {
                    work_dir: Some(dir.path().to_path_buf()),
                    accumulate: vec![crate::overview::cluster::AccumulateSpec::new(
                        "id",
                        crate::overview::cluster::AccumulateOp::Sum,
                    )],
                    cluster_categories: Some("name".to_string()),
                    ..Default::default()
                },
            )
            .unwrap();
            assert_eq!(report.per_band_tiles.len(), 1, "{system:?}");
            assert_eq!(
                archive_zooms(&out),
                (2..=9).collect::<Vec<u8>>(),
                "{system:?}"
            );
            let cells = decoded_cells(&out, dir.path());
            let mut per_zoom = vec![0usize; 10];
            for z in 2..=9u8 {
                let at: Vec<_> = cells
                    .iter()
                    .filter(|(k, _)| k.0 == z)
                    .map(|(_, v)| *v)
                    .collect();
                per_zoom[usize::from(z)] = at.len();
                assert_eq!(
                    at.iter().map(|v| v.0).sum::<f64>(),
                    n as f64,
                    "{system:?} z{z}"
                );
                assert_eq!(
                    at.iter().map(|v| v.1).sum::<f64>(),
                    id_sum,
                    "{system:?} z{z}"
                );
                for v in &at {
                    assert_eq!(
                        v.2, v.0,
                        "{system:?} z{z}: category counts sum to point_count"
                    );
                }
            }
            assert!(per_zoom[9] > per_zoom[2], "{system:?}: {per_zoom:?}");
        }
    }

    /// The rollups belong to cell bands, and a cell band needs a source.
    #[test]
    fn cell_band_rules_are_checked_before_tiling() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("pts.parquet");
        write_points(&src, 10);
        let opts = PyramidOptions {
            work_dir: Some(dir.path().to_path_buf()),
            cluster_categories: Some("name".to_string()),
            ..Default::default()
        };
        let out = dir.path().join("out.pmtiles");
        let err = build_pyramid(&[Band::new(&src, "pts", 0, 3)], &out, &opts).unwrap_err();
        assert!(err.to_string().contains("cell bands"), "{err}");

        let fake = dir.path().join("a.pmtiles");
        std::fs::write(&fake, b"PMTiles\x03rest-of-header").unwrap();
        let band = Band::new(&fake, "pts", 0, 3).with_cells(CellSystem::Grid);
        let err = build_pyramid(&[band], &out, &opts).unwrap_err();
        assert!(err.to_string().contains("not a PMTiles archive"), "{err}");

        let twice = PyramidOptions {
            accumulate: vec![
                crate::overview::cluster::AccumulateSpec::new(
                    "id",
                    crate::overview::cluster::AccumulateOp::Sum,
                ),
                crate::overview::cluster::AccumulateSpec::new(
                    "id",
                    crate::overview::cluster::AccumulateOp::Max,
                ),
            ],
            ..Default::default()
        };
        assert!(twice.validate().is_err());
        let reserved = PyramidOptions {
            accumulate: vec![crate::overview::cluster::AccumulateSpec::new(
                "geometry",
                crate::overview::cluster::AccumulateOp::Sum,
            )],
            ..Default::default()
        };
        assert!(reserved.validate().is_err());
        let counted = PyramidOptions {
            accumulate: vec![crate::overview::cluster::AccumulateSpec::new(
                "kind:forest",
                crate::overview::cluster::AccumulateOp::Sum,
            )],
            cluster_categories: Some("kind".to_string()),
            ..Default::default()
        };
        assert!(counted.validate().is_err());

        let mut filtered = PyramidOptions {
            work_dir: Some(dir.path().to_path_buf()),
            ..Default::default()
        };
        filtered.convert.filter = Some("id > 3".to_string());
        let band = Band::new(&src, "pts", 0, 3).with_cells(CellSystem::H3);
        let err = build_pyramid(&[band], &out, &filtered).unwrap_err();
        assert!(err.to_string().contains("filter or bbox"), "{err}");

        // An input `point_count` column is not one the cell table writes.
        let counted = dir.path().join("counted.parquet");
        let geoms = vec![Some(geo::Geometry::Point(geo::Point::new(1.0, 2.0))); 3];
        crate::overview::testutil::write_input(&counted, &geoms, false, Some("point_count"));
        let band = Band::new(&counted, "pts", 0, 2).with_cells(CellSystem::S2);
        let opts = PyramidOptions {
            work_dir: Some(dir.path().to_path_buf()),
            ..Default::default()
        };
        build_pyramid(&[band], &out, &opts).unwrap();
    }

    #[test]
    fn band_parses_range_path_and_layer() {
        let b = Band::parse("0-5:cells_r5.parquet:aggregate").unwrap();
        assert_eq!(b.min_zoom, 0);
        assert_eq!(b.max_zoom, 5);
        assert_eq!(b.layer, "aggregate");
        assert_eq!(b.input, PathBuf::from("cells_r5.parquet"));
    }

    #[test]
    fn band_layer_defaults_to_file_stem() {
        let b = Band::parse("9-14:/data/points.parquet").unwrap();
        assert_eq!(b.layer, "points");
        assert_eq!(b.min_zoom, 9);
    }

    #[test]
    fn overlapping_bands_are_rejected() {
        // Two bands claiming z5 would each write the same tile ids and the
        // merge would keep whichever ran last -- silently.
        let bands = vec![
            Band::parse("0-5:a.parquet:agg").unwrap(),
            Band::parse("5-8:b.parquet:agg").unwrap(),
        ];
        let err = validate_bands(&bands).unwrap_err().to_string();
        assert!(err.contains("overlap at zoom 5"), "{err}");
    }

    /// #385: bands may share zooms when they name different layers — that is
    /// tippecanoe's `-L`, two layers in one tile. Same-layer overlap is still
    /// the silent-overwrite it always was.
    #[test]
    fn overlapping_bands_with_distinct_layers_are_accepted() {
        let bands = vec![
            Band::parse("0-13:a.parquet:2024").unwrap(),
            Band::parse("0-13:b.parquet:2025").unwrap(),
        ];
        validate_bands(&bands).unwrap();

        let bands = vec![
            Band::parse("0-13:a.parquet:2024").unwrap(),
            Band::parse("0-13:b.parquet:2025").unwrap(),
            Band::parse("10-13:c.parquet:2024").unwrap(),
        ];
        let err = validate_bands(&bands).unwrap_err().to_string();
        assert!(
            err.contains("overlap at zoom 10") && err.contains("\"2024\""),
            "{err}"
        );
    }

    /// A minimal MVT tile with one empty layer named `name` (version 2).
    fn layer_tile(name: &str) -> Vec<u8> {
        let mut layer = vec![0x0A, name.len() as u8];
        layer.extend_from_slice(name.as_bytes());
        layer.extend_from_slice(&[0x78, 0x02]); // version = 2
        let mut tile = vec![0x1A, layer.len() as u8];
        tile.extend_from_slice(&layer);
        tile
    }

    /// `declared_min_zoom` mimics what a real per-band export does under
    /// #380 -- a band's coarse zooms may hold no tiles at all, yet the
    /// archive still *declares* the band's full range in its
    /// `vector_layers[].minzoom` (never in its header, which always
    /// reflects the tiles actually written). Pass `None`
    /// when the test has no such gap.
    #[cfg(test)]
    fn write_band_with_payload(
        path: &Path,
        layer: &str,
        tiles: &[(u8, u32, u32)],
        payload: &[u8],
        declared_min_zoom: Option<u8>,
    ) {
        let mut w = StreamingPmtilesWriter::new(Compression::Gzip).unwrap();
        w.set_layer_name(layer);
        w.set_bounds(&TileBounds::new(-1.0, -1.0, 1.0, 1.0));
        w.set_fields(HashMap::from([(
            format!("{layer}_f"),
            "Number".to_string(),
        )]));
        if let Some(z) = declared_min_zoom {
            w.set_declared_min_zoom(z);
        }
        for (z, x, y) in tiles {
            w.add_tile(*z, *x, *y, payload).unwrap();
        }
        w.finalize(path).unwrap();
    }

    /// A tile's `(z, x, y)` and its uncompressed payload.
    type BandTile = ((u8, u32, u32), Vec<u8>);

    /// Like [`write_band_with_payload`], but each tile carries its own
    /// payload.
    fn write_band_tiles(path: &Path, layer: &str, tiles: &[BandTile]) {
        let mut w = StreamingPmtilesWriter::new(Compression::Gzip).unwrap();
        w.set_layer_name(layer);
        w.set_bounds(&TileBounds::new(-1.0, -1.0, 1.0, 1.0));
        for ((z, x, y), payload) in tiles {
            w.add_tile(*z, *x, *y, payload).unwrap();
        }
        w.finalize(path).unwrap();
    }

    // Archive-only callers use the facade's ExportOptions; the public merge stays uncapped.
    fn merge_archives_capped(
        bands: &[Band],
        output: &Path,
        export: &ExportOptions,
    ) -> Result<PyramidReport, PyramidError> {
        build_pyramid(
            bands,
            output,
            &PyramidOptions {
                export: export.clone(),
                work_dir: Some(output.parent().unwrap().to_path_buf()),
                ..Default::default()
            },
        )
    }

    #[test]
    fn joined_archive_single_copy_is_copied_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("a.pmtiles");
        let raw = layer_tile("a");
        let mut gzip = compression::compress(&raw, Compression::Gzip).unwrap();
        let end = gzip.len();
        gzip[end - 4..].copy_from_slice(&u32::MAX.to_le_bytes());
        let mut writer = StreamingPmtilesWriter::new(Compression::Gzip).unwrap();
        writer.set_layer_name("a");
        append_compressed_tile(
            &mut writer,
            crate::tile::TileCoord::new(0, 0, 2),
            &gzip,
            raw.len(),
        )
        .unwrap();
        writer.finalize(&input).unwrap();
        let other = dir.path().join("b.pmtiles");
        write_band_tiles(&other, "b", &[((2, 1, 0), layer_tile("b"))]);
        let bands = [Band::new(input, "a", 2, 2), Band::new(other, "b", 2, 2)];
        let output = dir.path().join("out.pmtiles");
        // An archive copy is never decoded, so even an invalid trailer is
        // preserved, with or without a raw cap. It is not the writer's raw
        // length either; at most it reports the copy over a raw cap.
        for (raw_cap, warned) in [(None, false), (Some(1024), true)] {
            let report = merge_archives_capped(
                &bands,
                &output,
                &ExportOptions {
                    tile_size_limit: raw_cap,
                    compressed_tile_size_limit: Some(1024),
                    ..Default::default()
                },
            )
            .unwrap();
            let index = ArchiveIndex::open(&output).unwrap();
            let tile = index.tiles().next().unwrap().unwrap();
            assert_eq!(index.read_range(tile.range).unwrap(), gzip);
            let over = report
                .diagnostics
                .iter()
                .any(|d| matches!(d, crate::diagnostics::Diagnostic::TilesOverLimit { .. }));
            assert_eq!(over, warned);
        }
    }

    /// A band whose features all round to nothing writes no count, and holds
    /// no feature: the other bands' counts still say all there is.
    #[test]
    fn a_band_without_tiles_leaves_the_tilestats_of_the_others() {
        let dir = tempfile::tempdir().unwrap();
        let drawn = dir.path().join("a.pmtiles");
        let mut w = StreamingPmtilesWriter::new(Compression::Gzip).unwrap();
        w.set_layer_name("a");
        w.set_layer_stats(vec![("a".to_string(), 3, 0)]);
        w.add_tile(2, 0, 0, &layer_tile("a")).unwrap();
        w.finalize(&drawn).unwrap();
        let empty = dir.path().join("b.pmtiles");
        write_band_tiles(&empty, "b", &[]);
        let output = dir.path().join("out.pmtiles");
        let bands = [Band::new(drawn, "a", 2, 2), Band::new(empty, "b", 0, 0)];
        let sparse = BandMergeOptions {
            allow_missing_zooms: true,
            ..Default::default()
        };
        merge_bands_with_options(&bands, &output, &sparse).unwrap();
        let index = ArchiveIndex::open(&output).unwrap();
        let json = compression::decompress(index.metadata_raw(), Compression::Gzip).unwrap();
        let metadata: Value = serde_json::from_slice(&json).unwrap();
        assert_eq!(tilestats_count(&metadata, "a"), Some(3), "{metadata}");
        assert_eq!(tilestats_count(&metadata, "b"), Some(0), "{metadata}");
    }

    #[test]
    fn joined_fitting_merge_preserves_single_band_compressed_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let bands: Vec<_> = ["a", "b"]
            .into_iter()
            .enumerate()
            .map(|(i, name)| {
                let path = dir.path().join(format!("{name}.pmtiles"));
                let mut writer = StreamingPmtilesWriter::new(Compression::Gzip).unwrap();
                writer.set_layer_name(name);
                let raw = layer_tile(name);
                let mut gzip = compression::compress(&raw, Compression::Gzip).unwrap();
                // A valid gzip header that recompression would change.
                gzip[4] = 42;
                for x in [0, i as u32 + 1] {
                    append_compressed_tile(
                        &mut writer,
                        crate::tile::TileCoord::new(x, 0, 2),
                        &gzip,
                        raw.len(),
                    )
                    .unwrap();
                }
                writer.finalize(&path).unwrap();
                Band::new(path, name, 2, 2)
            })
            .collect();
        let free = dir.path().join("free.pmtiles");
        let capped = dir.path().join("capped.pmtiles");
        merge_bands(&bands, &free).unwrap();
        merge_archives_capped(
            &bands,
            &capped,
            &ExportOptions {
                tile_size_limit: Some(1024),
                compressed_tile_size_limit: Some(1024),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(
            std::fs::read(free).unwrap(),
            std::fs::read(&capped).unwrap()
        );
        for (raw_cap, gzip_cap) in [(Some(1), None), (None, Some(1))] {
            let report = merge_archives_capped(
                &bands,
                &capped,
                &ExportOptions {
                    tile_size_limit: raw_cap,
                    compressed_tile_size_limit: gzip_cap,
                    ..Default::default()
                },
            )
            .unwrap();
            assert_eq!(
                report
                    .diagnostics
                    .iter()
                    .filter_map(|d| match d {
                        crate::diagnostics::Diagnostic::TilesOverLimit { count, .. } => Some(count),
                        _ => None,
                    })
                    .sum::<usize>(),
                3,
                "include both still-compressed single-band copies"
            );
        }
    }

    fn cap_archive_join(
        raw: &mut Vec<u8>,
        gzip: &mut Vec<u8>,
        tile_type: TileType,
        export: &ExportOptions,
    ) -> Result<usize, PyramidError> {
        let diagnostics = crate::diagnostics::Diagnostics::default();
        let joined = compression::compress(raw, Compression::Gzip).unwrap();
        *gzip = cap_joined_tile(
            raw,
            joined,
            &[(0, 0..0), (1, 0..0)],
            crate::tile::TileCoord { z: 0, x: 0, y: 0 },
            tile_type,
            Some((export, &[vec![], vec![]])),
            &diagnostics,
        )?;
        let events = diagnostics.snapshot();
        if joined_over_limit(raw.len(), gzip.len(), export) {
            assert!(events.iter().any(|d| matches!(
                d,
                crate::diagnostics::Diagnostic::TilesOverLimit { count: 1, .. }
            )));
        }
        Ok(events
            .iter()
            .filter_map(|d| match d {
                crate::diagnostics::Diagnostic::ValveDropped { count } => Some(*count),
                _ => None,
            })
            .sum())
    }

    #[test]
    fn merge_bands_caps_leave_fitting_archive_identical() {
        let dir = tempfile::tempdir().unwrap();
        let bands: Vec<_> = ["a", "b"]
            .into_iter()
            .map(|name| {
                let path = dir.path().join(format!("{name}.pmtiles"));
                write_band_tiles(&path, name, &[((0, 0, 0), layer_tile(name))]);
                Band::new(path, name.to_string(), 0, 0)
            })
            .collect();
        let original = dir.path().join("original.pmtiles");
        let capped = dir.path().join("capped.pmtiles");
        merge_bands(&bands, &original).unwrap();
        let report = merge_archives_capped(
            &bands,
            &capped,
            &ExportOptions {
                tile_size_limit: Some(1000),
                compressed_tile_size_limit: Some(1000),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(
            std::fs::read(original).unwrap(),
            std::fs::read(capped).unwrap()
        );
        assert!(!report.diagnostics.iter().any(|d| matches!(
            d,
            crate::diagnostics::Diagnostic::TilesOverLimit { .. }
                | crate::diagnostics::Diagnostic::ValveDropped { .. }
        )));
    }

    #[test]
    fn merge_bands_caps_leave_single_band_tiles_identical() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.pmtiles");
        write_band_tiles(&path, "a", &[((0, 0, 0), layer_tile("a"))]);
        let bands = [Band::new(path, "a", 0, 0)];
        let original = dir.path().join("original.pmtiles");
        let capped = dir.path().join("capped.pmtiles");
        merge_bands(&bands, &original).unwrap();
        let report = merge_archives_capped(
            &bands,
            &capped,
            &ExportOptions {
                tile_size_limit: Some(1),
                compressed_tile_size_limit: Some(1),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(
            std::fs::read(original).unwrap(),
            std::fs::read(capped).unwrap()
        );
        assert!(!report
            .diagnostics
            .iter()
            .any(|d| matches!(d, crate::diagnostics::Diagnostic::TilesOverLimit { .. })));
    }

    #[test]
    fn merge_bands_reports_unshrinkable_joined_tile() {
        let dir = tempfile::tempdir().unwrap();
        let bands: Vec<_> = ["a", "b"]
            .into_iter()
            .map(|name| {
                let path = dir.path().join(format!("{name}.pmtiles"));
                write_band_tiles(&path, name, &[((0, 0, 0), layer_tile(name))]);
                Band::new(path, name.to_string(), 0, 0)
            })
            .collect();
        let out = dir.path().join("out.pmtiles");
        let report = merge_archives_capped(
            &bands,
            &out,
            &ExportOptions {
                tile_size_limit: Some(1),
                ..Default::default()
            },
        )
        .unwrap();
        let diagnostic = report.diagnostics.iter().find(|d| matches!(
            d,
            crate::diagnostics::Diagnostic::TilesOverLimit { count: 1, largest, merged_tiles: 0 }
                if largest.len() == 1 && largest[0].z == 0
        )).expect("an unshrinkable joined tile must be reported");
        assert!(diagnostic.to_string().contains("written as is"));
        assert_eq!(merged_layer_names(&out, 0, 0, 0), ["a", "b"]);
    }

    fn line_feature(id: u64, vertices: usize) -> crate::vector_tile::tile::Feature {
        let mut geometry = vec![9, 0, 0, ((vertices as u32 - 1) << 3) | 2];
        geometry.extend(std::iter::repeat_n(2, (vertices - 1) * 2));
        crate::vector_tile::tile::Feature {
            id: Some(id),
            r#type: Some(crate::vector_tile::tile::GeomType::Linestring as i32),
            geometry,
            tags: vec![0, 0],
        }
    }

    fn feature_layer(
        name: &str,
        features: Vec<crate::vector_tile::tile::Feature>,
    ) -> crate::vector_tile::tile::Layer {
        let mut layer = crate::vector_tile::Tile::decode(layer_tile(name).as_slice())
            .unwrap()
            .layers
            .remove(0);
        layer.features = features;
        layer.keys = vec!["name".into()];
        layer.values = vec![crate::vector_tile::tile::Value {
            string_value: Some("retained dictionary".into()),
            ..Default::default()
        }];
        layer
    }

    #[test]
    fn merge_bands_drop_ranks_across_layers_and_preserves_survivors() {
        let original = crate::vector_tile::Tile {
            layers: vec![
                feature_layer("a", vec![line_feature(1, 2)]),
                feature_layer("b", vec![line_feature(2, 60), line_feature(3, 80)]),
            ],
        };
        let mut expected = original.clone();
        expected.layers[0].features.clear();
        expected.layers[0].keys.clear();
        expected.layers[0].values.clear();
        let mut raw = original.encode_to_vec();
        let mut gz = compression::compress(&raw, Compression::Gzip).unwrap();
        let dropped = cap_archive_join(
            &mut raw,
            &mut gz,
            TileType::Mvt,
            &ExportOptions {
                tile_size_limit: Some(expected.encoded_len()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(dropped, 1);
        assert_eq!(
            crate::vector_tile::Tile::decode(raw.as_slice()).unwrap(),
            expected
        );
        assert_eq!(
            compression::decompress_capped(&gz, Compression::Gzip, MAX_TILE_BYTES).unwrap(),
            raw
        );
    }

    #[test]
    fn merge_bands_caps_drop_and_report_pre_tiled_features() {
        let dir = tempfile::tempdir().unwrap();
        let bands: Vec<_> = ["a", "b"]
            .into_iter()
            .map(|name| {
                let path = dir.path().join(format!("{name}.pmtiles"));
                let tile = crate::vector_tile::Tile {
                    layers: vec![feature_layer(
                        name,
                        (1..=100)
                            .map(|id| line_feature(id, id as usize + 2))
                            .collect(),
                    )],
                };
                write_band_tiles(&path, name, &[((0, 0, 0), tile.encode_to_vec())]);
                Band::new(path, name, 0, 0)
            })
            .collect();
        let uncapped = dir.path().join("uncapped.pmtiles");
        merge_bands(&bands, &uncapped).unwrap();
        let cap = ArchiveIndex::open(&uncapped)
            .unwrap()
            .tiles()
            .next()
            .unwrap()
            .unwrap()
            .range
            .len()
            * 3
            / 4;
        let raw_cap = decoded_tiles(&uncapped)[&0].len() * 3 / 4;
        for (raw_limit, gzip_limit) in [
            (Some(raw_cap), None),
            (None, Some(cap)),
            (Some(raw_cap), Some(cap)),
        ] {
            let out = dir
                .path()
                .join(format!("capped-{raw_limit:?}-{gzip_limit:?}.pmtiles"));
            let report = merge_archives_capped(
                &bands,
                &out,
                &ExportOptions {
                    tile_size_limit: raw_limit,
                    compressed_tile_size_limit: gzip_limit,
                    ..Default::default()
                },
            )
            .unwrap();
            let written = ArchiveIndex::open(&out)
                .unwrap()
                .tiles()
                .next()
                .unwrap()
                .unwrap()
                .range
                .len();
            if gzip_limit.is_some() {
                assert!(written <= cap, "{written} > {cap}");
            }
            let raw = &decoded_tiles(&out)[&0];
            if raw_limit.is_some() {
                assert!(raw.len() <= raw_cap, "{} > {raw_cap}", raw.len());
            }
            let remaining: usize = crate::vector_tile::Tile::decode(raw.as_slice())
                .unwrap()
                .layers
                .iter()
                .map(|l| l.features.len())
                .sum();
            assert!(remaining < 200);
            assert!(report.diagnostics.iter().any(
            |d| matches!(d, crate::diagnostics::Diagnostic::ValveDropped { count } if *count == 200 - remaining)
        ));
            assert!(!report
                .diagnostics
                .iter()
                .any(|d| matches!(d, crate::diagnostics::Diagnostic::TilesOverLimit { .. })));
            let json = serde_json::to_value(&report).unwrap();
            assert!(json["diagnostics"]
                .as_array()
                .unwrap()
                .iter()
                .any(|d| d["kind"] == "valve_dropped" && d["count"] == 200 - remaining));
        }
    }

    /// A joined point tile ranks its features by bit-reversed position over
    /// all its layers at once (#768), so keeping half keeps the even
    /// positions of every layer.
    #[test]
    fn merge_bands_point_drop_ranks_across_layers() {
        let tile = crate::vector_tile::Tile {
            layers: ["a", "b"]
                .into_iter()
                .enumerate()
                .map(|(layer, name)| {
                    let mut layer = feature_layer(
                        name,
                        (0..10)
                            .map(|i| crate::vector_tile::tile::Feature {
                                id: Some((layer * 10 + i) as u64),
                                r#type: Some(crate::vector_tile::tile::GeomType::Point as i32),
                                geometry: vec![9, 0, 0],
                                tags: vec![],
                            })
                            .collect(),
                    );
                    layer.keys.clear();
                    layer.values.clear();
                    layer
                })
                .collect(),
        };
        let mut expected = tile.clone();
        for layer in &mut expected.layers {
            layer.features.retain(|f| f.id.unwrap() % 2 == 0);
        }
        let mut raw = tile.encode_to_vec();
        let mut gz = compression::compress(&raw, Compression::Gzip).unwrap();
        let dropped = cap_archive_join(
            &mut raw,
            &mut gz,
            TileType::Mvt,
            &ExportOptions {
                tile_size_limit: Some(expected.encoded_len()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(dropped, 10);
        let result = crate::vector_tile::Tile::decode(raw.as_slice()).unwrap();
        assert_eq!(result, expected);
        assert!(raw.len() <= expected.encoded_len());
    }

    #[test]
    fn merge_bands_unsupported_join_stays_over_and_unchanged() {
        let logging = crate::test_log::install();
        let mut invalid_tags =
            feature_layer("bad-tags", vec![line_feature(1, 2), line_feature(2, 3)]);
        invalid_tags.features[0].tags = vec![0, 50];
        for (tile_type, mut raw) in [
            (
                TileType::Mlt,
                crate::vector_tile::Tile {
                    layers: vec![feature_layer(
                        "mlt",
                        vec![line_feature(1, 2), line_feature(2, 3)],
                    )],
                }
                .encode_to_vec(),
            ),
            (TileType::Mvt, vec![0xff]),
            (
                TileType::Mvt,
                crate::vector_tile::Tile {
                    layers: vec![invalid_tags],
                }
                .encode_to_vec(),
            ),
        ] {
            let mut gz = compression::compress(&raw, Compression::Gzip).unwrap();
            let before = (raw.clone(), gz.clone());
            let options = ExportOptions {
                tile_size_limit: Some(1),
                compressed_tile_size_limit: Some(1),
                ..Default::default()
            };
            assert_eq!(
                cap_archive_join(&mut raw, &mut gz, tile_type, &options).unwrap(),
                0
            );
            assert!(joined_over_limit(raw.len(), gz.len(), &options));
            assert_eq!((raw, gz), before);
            if logging {
                assert!(crate::test_log::take_thread_lines()
                    .iter()
                    .any(|line| line.contains("still over the size limit")));
            }
        }
    }

    #[test]
    fn shared_zoom_merge_matches_serial_archive_in_one_and_eight_threads() {
        let dir = tempfile::tempdir().unwrap();
        let bounds = TileBounds::new(-1.0, -1.0, 1.0, 1.0);
        let names = ["a", "b", "c"];
        let mut expected = std::collections::BTreeMap::<_, Vec<u8>>::new();
        let bands: Vec<_> = names
            .iter()
            .enumerate()
            .map(|(bi, name)| {
                let tiles: Vec<_> = (0..1536)
                    .filter(|i| bi == 0 || (bi == 1 && i % 4 != 0) || i % 4 >= 2)
                    .map(|i| {
                        let coord = tile_id_to_zxy(1365 + i).unwrap();
                        let payload = layer_tile(&format!("{name}-{}", i / 8));
                        expected.entry(1365 + i).or_default().extend(&payload);
                        (coord, payload)
                    })
                    .collect();
                let path = dir.path().join(format!("{name}.pmtiles"));
                write_band_tiles(&path, name, &tiles);
                Band::new(path, *name, 6, 6)
            })
            .collect();

        let reference = dir.path().join("serial.pmtiles");
        let mut writer = StreamingPmtilesWriter::new(Compression::Gzip).unwrap();
        writer.set_expect_clustered(true);
        writer.set_metadata(TilesetMetadata::default());
        writer.set_bounds(&bounds);
        set_merged_layers(
            &mut writer,
            names
                .iter()
                .map(|name| LayerMeta {
                    id: (*name).to_string(),
                    minzoom: 6,
                    maxzoom: 6,
                    fields: json!({}),
                    feature_count: None,
                })
                .collect(),
            0,
            None,
            &crate::diagnostics::Diagnostics::default(),
        );
        for (id, buf) in &expected {
            let (z, x, y) = tile_id_to_zxy(*id).unwrap();
            let gz = compression::compress(buf, Compression::Gzip).unwrap();
            append_compressed_tile(
                &mut writer,
                crate::tile::TileCoord { z, x, y },
                &gz,
                buf.len(),
            )
            .unwrap();
        }
        writer.finalize(&reference).unwrap();
        let reference = std::fs::read(reference).unwrap();
        for threads in [1, 8] {
            let pool = rayon::ThreadPoolBuilder::new()
                .num_threads(threads)
                .build()
                .unwrap();
            for profile in [
                crate::MemoryProfile::Auto,
                crate::MemoryProfile::Speed,
                crate::MemoryProfile::Bounded,
            ] {
                let output = dir
                    .path()
                    .join(format!("merged-{threads}-{profile:?}.pmtiles"));
                let options = BandMergeOptions::default().with_profile(profile);
                let report = pool
                    .install(|| merge_bands_with_options(&bands, &output, &options))
                    .unwrap();
                assert_eq!(report.total_tiles, expected.len());
                assert_eq!(
                    std::fs::read(output).unwrap(),
                    reference,
                    "{threads} threads, {profile:?}"
                );
            }
        }
    }

    #[test]
    fn shared_zoom_merge_accepts_trailing_gzip_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let mut expected = Vec::new();
        let bands: Vec<_> = ["a", "b", "c"]
            .into_iter()
            .map(|layer| {
                let path = dir.path().join(format!("{layer}.pmtiles"));
                let mut writer = StreamingPmtilesWriter::new(Compression::Gzip).unwrap();
                writer.set_layer_name(layer);
                let plain = layer_tile(layer).repeat(4096);
                expected.extend_from_slice(&plain);
                let mut gz = compression::compress(&plain, Compression::Gzip).unwrap();
                gz.extend_from_slice(&[0; 4]);
                append_compressed_tile(
                    &mut writer,
                    crate::tile::TileCoord { z: 3, x: 0, y: 0 },
                    &gz,
                    plain.len(),
                )
                .unwrap();
                writer.finalize(&path).unwrap();
                Band::new(path, layer, 3, 3)
            })
            .collect();
        let output = dir.path().join("joined.pmtiles");
        merge_bands(&bands, &output).unwrap();
        assert_eq!(
            decoded_tiles(&output).into_values().collect::<Vec<_>>(),
            [expected]
        );
    }

    #[test]
    fn shared_zoom_merge_returns_first_tile_error_before_later_directory_error() {
        let dir = tempfile::tempdir().unwrap();
        let bad = vec![0; 24];
        let bands: Vec<_> = ["a", "b"]
            .into_iter()
            .map(|layer| {
                let path = dir.path().join(format!("{layer}.pmtiles"));
                let mut writer = StreamingPmtilesWriter::new(Compression::Gzip).unwrap();
                writer.set_layer_name(layer);
                for id in 21..24 {
                    let (z, x, y) = tile_id_to_zxy(id).unwrap();
                    let good =
                        compression::compress(&layer_tile(layer), Compression::Gzip).unwrap();
                    let gz = if layer == "b" && id > 21 { &bad } else { &good };
                    append_compressed_tile(&mut writer, crate::tile::TileCoord { z, x, y }, gz, 0)
                        .unwrap();
                }
                writer.finalize(&path).unwrap();
                Band::new(path, layer, 3, 3)
            })
            .collect();
        let expected_error =
            compression::decompress_capped(&bad, Compression::Gzip, MAX_TILE_BYTES)
                .unwrap_err()
                .to_string();
        for later_directory_error in [false, true] {
            if later_directory_error {
                let mut entry = ArchiveIndex::open(&bands[0].input).unwrap().entries()[0].clone();
                entry.run_length = 3;
                let mut repeated = entry.clone();
                repeated.tile_id = 23;
                repeated.run_length = 1;
                rewrite_directories(&bands[0].input, &[entry, repeated], &[]);
            }
            let pool = rayon::ThreadPoolBuilder::new()
                .num_threads(8)
                .build()
                .unwrap();
            let err = pool
                .install(|| merge_bands(&bands, &dir.path().join("out.pmtiles")))
                .unwrap_err();
            match err {
                PyramidError::TileDecompress {
                    z,
                    x,
                    y,
                    layer,
                    error,
                } => {
                    assert_eq!((z, x, y), tile_id_to_zxy(22).unwrap());
                    assert_eq!(layer, "b");
                    assert_eq!(error.to_string(), expected_error);
                }
                other => panic!("expected first tile's decompression error, got {other}"),
            }
        }
    }

    #[test]
    fn merge_bands_drop_prunes_dictionaries_and_remaps_tag_pairs() {
        use std::collections::BTreeSet;

        let original = crate::vector_tile::Tile {
            layers: ["a", "b"]
                .into_iter()
                .map(|name| {
                    let mut layer = feature_layer(
                        name,
                        (0..100)
                            .map(|id| {
                                let mut feature = line_feature(id, id as usize + 2);
                                feature.tags = vec![(id % 4) as u32, id as u32, 4, 100];
                                feature
                            })
                            .collect(),
                    );
                    layer.keys = (0..6).map(|i| format!("key-{i}")).collect();
                    layer.values = (0..102)
                        .map(|i| crate::vector_tile::tile::Value {
                            string_value: Some(format!("distinct-{i}-{}", "property".repeat(30))),
                            ..Default::default()
                        })
                        .collect();
                    layer
                })
                .collect(),
        };
        let mut raw = original.encode_to_vec();
        let mut gzip = compression::compress(&raw, Compression::Gzip).unwrap();
        let cap = raw.len() / 5;
        let dropped = cap_archive_join(
            &mut raw,
            &mut gzip,
            TileType::Mvt,
            &ExportOptions {
                tile_size_limit: Some(cap),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(dropped > 0);
        assert!(raw.len() <= cap, "{} > {cap}", raw.len());
        let result = crate::vector_tile::Tile::decode(raw.as_slice()).unwrap();
        for (layer, before) in result.layers.iter().zip(&original.layers) {
            assert!(layer.features.len() < before.features.len());
            let mut keys = BTreeSet::new();
            let mut values = BTreeSet::new();
            let mut last_id = None;
            for feature in &layer.features {
                assert!(last_id.is_none_or(|id| id < feature.id.unwrap()));
                last_id = feature.id;
                let source = &before.features[feature.id.unwrap() as usize];
                assert_eq!(feature.geometry, source.geometry);
                assert_eq!(feature.r#type, source.r#type);
                for (tags, old_tags) in feature
                    .tags
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .zip(source.tags.as_chunks::<2>().0)
                {
                    keys.insert(tags[0] as usize);
                    values.insert(tags[1] as usize);
                    assert_eq!(
                        layer.keys[tags[0] as usize],
                        before.keys[old_tags[0] as usize]
                    );
                    assert_eq!(
                        layer.values[tags[1] as usize],
                        before.values[old_tags[1] as usize]
                    );
                }
            }
            assert_eq!(keys, (0..layer.keys.len()).collect());
            assert_eq!(values, (0..layer.values.len()).collect());
        }
    }

    #[test]
    fn merge_bands_drop_reaches_one_feature_within_the_pass_budget() {
        JOINED_DROP_PASSES.with(|passes| passes.set(0));
        let original = crate::vector_tile::Tile {
            layers: vec![
                feature_layer("a", vec![line_feature(0, 10_000)]),
                feature_layer("b", (1..=30).map(|id| line_feature(id, 2)).collect()),
            ],
        };
        let cap = original.layers[0].encoded_len() - 1;
        let mut raw = original.encode_to_vec();
        let mut gzip = compression::compress(&raw, Compression::Gzip).unwrap();
        assert_eq!(
            cap_archive_join(
                &mut raw,
                &mut gzip,
                TileType::Mvt,
                &ExportOptions {
                    tile_size_limit: Some(cap),
                    ..Default::default()
                }
            )
            .unwrap(),
            30
        );
        let result = crate::vector_tile::Tile::decode(raw.as_slice()).unwrap();
        assert_eq!(result.layers[0], original.layers[0]);
        assert!(result.layers[1].features.is_empty());
        assert!(raw.len() > cap, "the last feature cannot fit");
        JOINED_DROP_PASSES.with(|passes| {
            assert!(
                passes.get() <= crate::overview::export::MAX_DROP_PASSES as usize,
                "{} passes",
                passes.get()
            )
        });
    }

    #[test]
    fn merge_bands_drop_pass_budget_holds_when_dictionaries_dominate() {
        // Each feature owns a large dictionary value, which the byte budget
        // cannot reserve: a re-ranking loop sheds only a quarter per pass, and
        // an unbounded bisection runs log2 n passes.
        let n = 2_000;
        let mut layer = feature_layer("b", Vec::new());
        layer.values = (0..n)
            .map(|i| crate::vector_tile::tile::Value {
                string_value: Some(format!("{i:04000}")),
                ..Default::default()
            })
            .collect();
        layer.features = (0..n)
            .map(|i| crate::vector_tile::tile::Feature {
                tags: vec![0, i as u32],
                ..line_feature(i as u64, 2)
            })
            .collect();
        let tile = crate::vector_tile::Tile {
            layers: vec![layer],
        };
        let cap = 4_200;
        let mut raw = tile.encode_to_vec();
        let mut gzip = compression::compress(&raw, Compression::Gzip).unwrap();
        JOINED_DROP_PASSES.with(|passes| passes.set(0));
        let dropped = drop_joined_tile(
            &mut raw,
            &mut gzip,
            &ExportOptions {
                tile_size_limit: Some(cap),
                compressed_tile_size_limit: None,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(dropped, n - 1);
        assert!(raw.len() <= cap, "{} > {cap}", raw.len());
        let budget = crate::overview::export::MAX_DROP_PASSES as usize;
        JOINED_DROP_PASSES
            .with(|passes| assert!(passes.get() <= budget, "{} passes", passes.get()));
    }

    #[test]
    fn merge_bands_drop_search_keeps_nested_point_selections() {
        // One point owns a large property. Strides of different counts pick
        // different points, so a stride search would see a miss at a count
        // above a fit, and bisection would throw the fit away.
        let mut layer = feature_layer("points", Vec::new());
        layer.values = ["small".to_string(), "x".repeat(10_000)]
            .map(|value| crate::vector_tile::tile::Value {
                string_value: Some(value),
                ..Default::default()
            })
            .to_vec();
        layer.features = (0..100_u32)
            .map(|i| crate::vector_tile::tile::Feature {
                id: Some(u64::from(i)),
                r#type: Some(crate::vector_tile::tile::GeomType::Point as i32),
                geometry: vec![9, i * 2, i * 2],
                tags: vec![0, u32::from(i == 37)],
            })
            .collect();
        let tile = crate::vector_tile::Tile {
            layers: vec![layer],
        };
        let cap = 1_200;
        let mut raw = tile.encode_to_vec();
        let mut gzip = compression::compress(&raw, Compression::Gzip).unwrap();
        let dropped = drop_joined_tile(
            &mut raw,
            &mut gzip,
            &ExportOptions {
                tile_size_limit: Some(cap),
                compressed_tile_size_limit: None,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(raw.len() <= cap, "{} > {cap}", raw.len());
        assert!(dropped <= 45, "kept only {} points", 100 - dropped);
    }

    /// A joined z0 tile holds a date-line point's two copies as one 2-point
    /// MultiPoint (#342). The tile is still points: the drop spreads its
    /// survivors over every part of it, rather than keeping every pair and
    /// a prefix of the plain points.
    #[test]
    fn merge_bands_point_drop_spreads_past_date_line_pairs() {
        let zz = |n: i32| ((n << 1) ^ (n >> 31)) as u32;
        let mut layer = feature_layer("points", Vec::new());
        layer.features = (0..100_u32)
            .map(|i| {
                let (x, y) = (i as i32 * 40, 2_000 + i as i32);
                crate::vector_tile::tile::Feature {
                    id: Some(u64::from(i)),
                    r#type: Some(crate::vector_tile::tile::GeomType::Point as i32),
                    geometry: if i >= 90 {
                        // The east copy and the west copy, one world apart.
                        vec![17, zz(x), zz(y), zz(-4_096), 0]
                    } else {
                        vec![9, zz(x), zz(y)]
                    },
                    tags: Vec::new(),
                }
            })
            .collect();
        let tile = crate::vector_tile::Tile {
            layers: vec![layer],
        };
        let mut raw = tile.encode_to_vec();
        let cap = raw.len() / 2;
        let mut gzip = compression::compress(&raw, Compression::Gzip).unwrap();
        let dropped = drop_joined_tile(
            &mut raw,
            &mut gzip,
            &ExportOptions {
                tile_size_limit: Some(cap),
                compressed_tile_size_limit: None,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(
            dropped > 0 && raw.len() <= cap,
            "{dropped} dropped, {} bytes",
            raw.len()
        );
        let kept = crate::vector_tile::Tile::decode(raw.as_slice()).unwrap();
        let plain: Vec<u64> = kept.layers[0]
            .features
            .iter()
            .filter_map(|f| f.id.filter(|&id| id < 90))
            .collect();
        assert!(
            plain.iter().any(|&id| id >= 60),
            "plain points kept only from the front: {plain:?}"
        );
    }

    thread_local! {
        pub(super) static JOINED_DROP_PASSES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

    #[test]
    fn joined_tiles_keep_the_foreign_tile_ceiling() {
        let dir = tempfile::tempdir().unwrap();
        let raw = vec![0; MAX_TILE_BYTES as usize + 1];
        let bands: Vec<_> = ["a", "b"]
            .into_iter()
            .map(|name| {
                let path = dir.path().join(format!("{name}.pmtiles"));
                write_band_tiles(&path, name, &[((0, 0, 0), raw.clone())]);
                Band::new(path, name, 0, 0)
            })
            .collect();
        let export = ExportOptions {
            tile_size_limit: Some(MAX_TILE_BYTES as usize * 4),
            compressed_tile_size_limit: None,
            ..Default::default()
        };
        let sources: Vec<_> = bands
            .iter()
            .map(|_| {
                vec![JointSource {
                    members: Default::default(),
                    path: dir.path().join("must-not-be-opened.parquet"),
                    options: export.clone(),
                    min_zoom: 0,
                    max_zoom: 0,
                }]
            })
            .collect();
        let error = merge_bands_with_sources(
            &bands,
            &dir.path().join("out.pmtiles"),
            &BandMergeOptions::default(),
            &export,
            &sources,
            &[0],
            None,
        )
        .unwrap_err();
        assert!(matches!(error, PyramidError::TileDecompress { .. }));
    }

    #[test]
    fn merge_bands_drop_large_join_stays_within_the_pass_budget() {
        let tile = crate::vector_tile::Tile {
            layers: vec![
                feature_layer("large", vec![line_feature(0, 100_000)]),
                feature_layer(
                    "small",
                    (1..=50_000).map(|id| line_feature(id, 2)).collect(),
                ),
            ],
        };
        for cap in [tile.layers[0].encoded_len() - 1, tile.encoded_len() - 1] {
            let mut raw = tile.encode_to_vec();
            let mut gzip = compression::compress(&raw, Compression::Gzip).unwrap();
            JOINED_DROP_PASSES.with(|passes| passes.set(0));
            let dropped = drop_joined_tile(
                &mut raw,
                &mut gzip,
                &ExportOptions {
                    tile_size_limit: Some(cap),
                    compressed_tile_size_limit: None,
                    ..Default::default()
                },
            )
            .unwrap();
            // At most floor(3n/4) survive each pass, even when a cap is
            // only one byte below the original tile's size.
            assert!(50_001 - dropped <= 50_001 * 3 / 4);
            let budget = crate::overview::export::MAX_DROP_PASSES as usize;
            JOINED_DROP_PASSES
                .with(|passes| assert!(passes.get() <= budget, "{} passes", passes.get()));
            if cap == tile.layers[0].encoded_len() - 1 {
                assert_eq!(dropped, 50_000);
                assert!(raw.len() > cap);
            } else {
                assert!(raw.len() <= cap);
            }
        }
    }

    #[test]
    fn merge_bands_drop_keeps_untouched_layer_wire_bytes() {
        let small = crate::vector_tile::Tile {
            layers: vec![feature_layer("a", vec![line_feature(1, 2)])],
        }
        .encode_to_vec();
        let untouched = feature_layer("b", vec![line_feature(2, 60), line_feature(3, 80)]);
        let mut body = untouched.encode_to_vec();
        // Unknown layer extension plus a noncanonical field order: prost would lose both.
        body.splice(0..0, [0xa0, 0x06, 0x01]);
        let mut suffix = Vec::new();
        prost::encoding::encode_key(3, prost::encoding::WireType::LengthDelimited, &mut suffix);
        prost::encoding::encode_varint(body.len() as u64, &mut suffix);
        suffix.extend(body);
        let mut raw = small;
        raw.extend(&suffix);
        let mut gzip = compression::compress(&raw, Compression::Gzip).unwrap();
        let cap = raw.len() - 1;
        assert_eq!(
            cap_archive_join(
                &mut raw,
                &mut gzip,
                TileType::Mvt,
                &ExportOptions {
                    tile_size_limit: Some(cap),
                    ..Default::default()
                }
            )
            .unwrap(),
            1
        );
        assert!(raw.ends_with(&suffix));
    }

    #[test]
    fn joined_mixed_archive_source_drops_without_reading_the_overview() {
        let tile = crate::vector_tile::Tile {
            layers: vec![
                feature_layer("source", vec![line_feature(1, 2)]),
                feature_layer("archive", vec![line_feature(2, 60), line_feature(3, 80)]),
            ],
        };
        let mut raw = tile.encode_to_vec();
        let export = ExportOptions {
            tile_size_limit: Some(raw.len() - 1),
            ..Default::default()
        };
        let dir = tempfile::tempdir().unwrap();
        let sources = [
            vec![JointSource {
                members: Default::default(),
                path: dir.path().join("must-not-be-opened.parquet"),
                options: export.clone(),
                min_zoom: 0,
                max_zoom: 0,
            }],
            vec![],
        ];
        let diagnostics = crate::diagnostics::Diagnostics::default();
        let joined = compression::compress(&raw, Compression::Gzip).unwrap();
        let gzip = cap_joined_tile(
            &mut raw,
            joined,
            &[(0, 0..0), (1, 0..0)],
            crate::tile::TileCoord { z: 0, x: 0, y: 0 },
            TileType::Mvt,
            Some((&export, &sources)),
            &diagnostics,
        )
        .unwrap();
        assert!(raw.len() <= export.tile_size_limit.unwrap());
        assert_eq!(
            compression::decompress(&gzip, Compression::Gzip).unwrap(),
            raw
        );
        assert!(diagnostics
            .snapshot()
            .iter()
            .any(|d| matches!(d, crate::diagnostics::Diagnostic::ValveDropped { count: 1 })));
    }

    #[test]
    fn joined_unsupported_plans_keep_source_valve_result_and_report() {
        let dir = tempfile::tempdir().unwrap();
        let bands: Vec<_> = ["a", "b"]
            .into_iter()
            .map(|name| {
                let path = dir.path().join(format!("{name}.pmtiles"));
                let tile = crate::vector_tile::Tile {
                    layers: vec![feature_layer(name, vec![line_feature(1, 60)])],
                };
                write_band_tiles(&path, name, &[((0, 0, 0), tile.encode_to_vec())]);
                Band::new(path, name, 0, 0)
            })
            .collect();
        let uncapped = dir.path().join("uncapped.pmtiles");
        merge_bands(&bands, &uncapped).unwrap();
        let expected = decoded_tiles(&uncapped);
        let export = ExportOptions {
            tile_size_limit: Some(1),
            compressed_tile_size_limit: None,
            ..Default::default()
        };
        let sources = [
            vec![JointSource {
                members: Default::default(),
                path: dir.path().join("must-not-open.parquet"),
                options: ExportOptions {
                    variable_depth: true,
                    ..export.clone()
                },
                min_zoom: 0,
                max_zoom: 0,
            }],
            vec![JointSource {
                members: Default::default(),
                path: dir.path().join("also-must-not-open.parquet"),
                options: export.clone(),
                min_zoom: 0,
                max_zoom: 0,
            }],
        ];
        let archives = bands
            .iter()
            .map(|b| {
                BandArchive::open(
                    &b.input,
                    &b.layer,
                    &crate::diagnostics::Diagnostics::silent(),
                )
                .unwrap()
            })
            .collect::<Vec<_>>();
        let retry = JoinedTileRetry::new(
            &bands,
            &archives,
            Some((&export, &sources)),
            MemoryProfile::Bounded,
            &crate::diagnostics::Diagnostics::default(),
        )
        .unwrap();
        assert!(retry.pending.is_empty());
        assert!(retry.fitter.is_none());
        let output = dir.path().join("skip.pmtiles");
        let report = merge_bands_with_sources(
            &bands,
            &output,
            &BandMergeOptions::default(),
            &export,
            &sources,
            &[0],
            None,
        )
        .unwrap();
        assert_eq!(
            decoded_tiles(&output),
            expected,
            "keep the source valve's bytes"
        );
        assert!(report.diagnostics.iter().any(|d| matches!(
            d,
            crate::diagnostics::Diagnostic::TilesOverLimit {
                count: 1,
                merged_tiles: 0,
                ..
            }
        )));
        assert!(!report.diagnostics.iter().any(|d| matches!(
            d,
            crate::diagnostics::Diagnostic::ValveDropped { .. }
                | crate::diagnostics::Diagnostic::Merged { .. }
        )));
    }

    #[test]
    fn pyramid_joined_cell_band_retains_and_fits_each_zoom() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("points.parquet");
        let geoms = (0..100)
            .map(|i| {
                Some(geo::Geometry::Point(geo::Point::new(
                    -160.0 + (i % 20) as f64 * 16.0,
                    -60.0 + (i / 20) as f64 * 25.0,
                )))
            })
            .collect::<Vec<_>>();
        crate::overview::testutil::write_input(&input, &geoms, false, None);
        let bands = [
            Band::new(&input, "cells", 0, 1).with_cells(CellSystem::Grid),
            Band::new(&input, "points", 0, 1),
        ];
        let output = dir.path().join("cells.pmtiles");
        let opts = PyramidOptions {
            export: ExportOptions {
                tile_size_limit: Some(1),
                compressed_tile_size_limit: None,
                size_valve: crate::overview::export::SizeValve::Drop,
                ..Default::default()
            },
            work_dir: Some(dir.path().to_path_buf()),
            ..Default::default()
        };
        crate::overview::export::joined_tile_probe::reset();
        let report = build_pyramid(&bands, &output, &opts).unwrap();
        assert_eq!(
            crate::overview::export::joined_tile_probe::zooms(),
            0b11,
            "both per-zoom cell overviews must reach the fitter"
        );
        assert!(
            crate::overview::export::joined_tile_probe::counts().1 > 0,
            "retained cell plans must reach fitter"
        );
        let tiles = decoded_tiles(&output);
        let mut zooms = std::collections::BTreeSet::new();
        for (&id, raw) in &tiles {
            zooms.insert(crate::pmtiles_writer::tile_id_to_zxy(id).unwrap().0);
            let tile = crate::vector_tile::Tile::decode(raw.as_slice()).unwrap();
            assert_eq!(
                tile.layers.iter().map(|l| l.features.len()).sum::<usize>(),
                1,
                "both layers must share one valve"
            );
        }
        assert_eq!(zooms, std::collections::BTreeSet::from([0, 1]));
        assert_eq!(
            report
                .diagnostics
                .iter()
                .filter_map(|d| match d {
                    crate::diagnostics::Diagnostic::TilesOverLimit { count, .. } => Some(count),
                    _ => None,
                })
                .sum::<usize>(),
            tiles.len()
        );
    }

    /// #942 review: a cell table holds `cell`, `point_count`, its
    /// accumulators and category counts, never a feature column, so an
    /// option naming a feature column must not fail a cell band, as in
    /// `tiles`: `--string-property` keeps the names the table holds, and
    /// `--feature-id` and the property selection are the feature band's
    /// alone, as the docs say.
    #[test]
    fn cell_bands_take_only_the_export_options_their_table_holds() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("points.parquet");
        let geoms = (0..20)
            .map(|i| {
                Some(geo::Geometry::Point(geo::Point::new(
                    -160.0 + f64::from(i) * 16.0,
                    10.0,
                )))
            })
            .collect::<Vec<_>>();
        crate::overview::testutil::write_input(&input, &geoms, false, None);
        let bands = [
            Band::new(&input, "pts", 0, 1).with_cells(CellSystem::Grid),
            Band::new(&input, "pts", 2, 3),
        ];
        let output = dir.path().join("cells.pmtiles");
        let build = |export: ExportOptions| {
            let _ = std::fs::remove_file(&output);
            let opts = PyramidOptions {
                export,
                work_dir: Some(dir.path().to_path_buf()),
                ..Default::default()
            };
            build_pyramid(&bands, &output, &opts).unwrap_or_else(|e| panic!("{e}"));
        };

        build(ExportOptions::default().with_string_properties(vec!["id".into()]));
        let mut ids = 0;
        for raw in decoded_tiles(&output).values() {
            let tile = crate::vector_tile::Tile::decode(raw.as_slice()).unwrap();
            for layer in &tile.layers {
                for feature in &layer.features {
                    for pair in feature.tags.chunks(2) {
                        if layer.keys[pair[0] as usize] == "id" {
                            assert!(layer.values[pair[1] as usize].string_value.is_some());
                            ids += 1;
                        }
                    }
                }
            }
        }
        assert!(ids > 0, "the feature zooms write `id` as text");

        build(ExportOptions {
            feature_id: Some("id".into()),
            ..Default::default()
        });
        build(ExportOptions {
            properties: crate::overview::properties::PropertySelection {
                include: Some(vec!["id".into()]),
                ..Default::default()
            },
            ..Default::default()
        });
    }

    /// #945: a cell band's warnings are about the user's input and options,
    /// never the table it writes: the id order of that table is no fault of
    /// theirs, and a `--feature-order` column it lacks is.
    #[test]
    fn a_cell_band_warns_of_the_input_not_of_its_table() {
        use crate::diagnostics::Diagnostic;
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("points.parquet");
        // Sparse: grid ids run down a column, whose cells lie far apart.
        let geoms: Vec<_> = (0..2003)
            .map(|i| geo::Point::new(f64::from(i) * 0.01, f64::from(i * 787 % 2003) * 0.01))
            .map(|p| Some(geo::Geometry::Point(p)))
            .collect();
        crate::overview::testutil::write_input_columns(&input, &geoms, false, vec![]);
        for (name, absent) in [("nope", 1), ("point_count", 0)] {
            let opts = PyramidOptions {
                export: ExportOptions {
                    feature_order: crate::overview::export::FeatureOrder::Column {
                        name: name.into(),
                        descending: true,
                    },
                    ..Default::default()
                },
                work_dir: Some(dir.path().to_path_buf()),
                ..Default::default()
            };
            let band = Band::parse(&format!("9-10:grid:{}:c", input.display())).unwrap();
            let output = dir.path().join(format!("{name}.pmtiles"));
            let found = build_pyramid(&[band], &output, &opts).unwrap().diagnostics;
            let count = |is: fn(&Diagnostic) -> bool| found.iter().filter(|d| is(d)).count();
            assert_eq!(
                count(|d| matches!(d, Diagnostic::UnsortedInput { .. })),
                0,
                "{found:?}"
            );
            assert_eq!(
                count(|d| matches!(d, Diagnostic::FeatureOrderColumnAbsent { count: 1, .. })),
                absent,
                "{found:?}"
            );
        }
    }

    /// #949: a column the second band lacks is refused before the first band
    /// is tiled. A `--feature-order` one is each band's own to warn about.
    #[test]
    fn a_column_a_later_band_lacks_is_refused_before_any_band_is_tiled() {
        use std::sync::Arc;
        let dir = tempfile::tempdir().unwrap();
        let geoms = [Some(geo::Geometry::Point(geo::Point::new(10.0, 10.0)))];
        let extra = |column: &str| {
            let input = dir.path().join(format!("{column}.parquet"));
            let field = arrow_schema::Field::new(column, arrow_schema::DataType::Int64, false);
            let values = Arc::new(arrow_array::Int64Array::from(vec![7]));
            crate::overview::testutil::write_input_columns(
                &input,
                &geoms,
                false,
                vec![(field, values)],
            );
            input
        };
        let bands = [
            Band::new(extra("pop"), "one", 0, 1),
            Band::new(extra("rank"), "two", 2, 3),
        ];
        let output = dir.path().join("out.pmtiles");
        let build = |export: ExportOptions| {
            let opts = PyramidOptions {
                export,
                work_dir: Some(dir.path().to_path_buf()),
                ..Default::default()
            };
            build_pyramid(&bands, &output, &opts)
        };
        let ordered = ExportOptions {
            feature_order: crate::overview::export::FeatureOrder::Column {
                name: "pop".into(),
                descending: false,
            },
            ..Default::default()
        };
        let report = build(ordered).unwrap();
        let absent: Vec<_> = report
            .diagnostics
            .iter()
            .filter(|d| {
                matches!(
                    d,
                    crate::diagnostics::Diagnostic::FeatureOrderColumnAbsent { .. }
                )
            })
            .collect();
        assert_eq!(absent.len(), 1, "{:?}", report.diagnostics);
        assert!(absent[0].to_string().contains("\"two\""), "{}", absent[0]);

        // Band one's footer reads and its rows do not: tiling it first fails.
        let mut bytes = std::fs::read(&bands[0].input).unwrap();
        bytes[4..200].fill(0xff);
        std::fs::write(&bands[0].input, bytes).unwrap();
        let include = crate::overview::properties::PropertySelection {
            include: Some(vec!["pop".into()]),
            ..Default::default()
        };
        for export in [
            ExportOptions {
                feature_id: Some("pop".into()),
                ..Default::default()
            },
            ExportOptions {
                properties: include,
                ..Default::default()
            },
        ] {
            let err = build(export).unwrap_err();
            assert!(
                matches!(&err, PyramidError::BandExport { layer, .. } if layer == "two"),
                "{err:?}"
            );
        }
    }

    /// #953: a `--string-property` one band holds is written as text there,
    /// and the band without it is tiled as it is, with a warning. A name no
    /// band holds is refused, and a pre-tiled band says what it keeps.
    #[test]
    fn a_string_property_applies_to_the_bands_that_hold_it() {
        use std::sync::Arc;
        let dir = tempfile::tempdir().unwrap();
        let geoms = [Some(geo::Geometry::Point(geo::Point::new(10.0, 10.0)))];
        let input = |column: &str| {
            let input = dir.path().join(format!("{column}.parquet"));
            let field = arrow_schema::Field::new(column, arrow_schema::DataType::Int64, false);
            let values = Arc::new(arrow_array::Int64Array::from(vec![7]));
            crate::overview::testutil::write_input_columns(
                &input,
                &geoms,
                false,
                vec![(field, values)],
            );
            input
        };
        let (pop, rank) = (input("pop"), input("rank"));
        let kinds = dir.path().join("kinds.parquet");
        let field = arrow_schema::Field::new("kind", arrow_schema::DataType::Utf8, false);
        let values = Arc::new(arrow_array::StringArray::from(vec!["a"]));
        crate::overview::testutil::write_input_columns(
            &kinds,
            &geoms,
            false,
            vec![(field, values)],
        );
        let build = |bands: &[Band], name: &str, export: ExportOptions| {
            let output = dir.path().join(name);
            let opts = PyramidOptions {
                export,
                work_dir: Some(dir.path().to_path_buf()),
                ..Default::default()
            };
            build_pyramid(bands, &output, &opts).map(|report| {
                let warned: Vec<_> = (report.diagnostics.into_iter())
                    .filter(|d| matches!(d, Diagnostic::StringPropertyNotApplied { .. }))
                    .map(|d| d.to_string())
                    .collect();
                (output, warned)
            })
        };
        let text = |name: &str| ExportOptions::default().with_string_properties(vec![name.into()]);

        let bands = [Band::new(&rank, "x", 0, 1), Band::new(&pop, "x", 2, 3)];
        let (output, warned) = build(&bands, "mixed.pmtiles", text("pop")).unwrap();
        let archive =
            BandArchive::open(&output, "x", &crate::diagnostics::Diagnostics::silent()).unwrap();
        assert_eq!(archive.fields["pop"], "String");
        assert_eq!(archive.fields["rank"], "Number");
        assert_eq!(warned.len(), 1, "{warned:?}");
        assert!(warned[0].contains("rank.parquet"), "{warned:?}");

        let err = build(&bands, "none.pmtiles", text("ppo")).unwrap_err();
        assert!(
            matches!(
                &err,
                PyramidError::BandExport {
                    error: ExportError::UnknownStringProperty { name, .. },
                    ..
                } if name == "ppo"
            ),
            "{err:?}"
        );

        // Nor does a set without a GeoParquet band drop a name in silence.
        let refused = |bands: &[Band], name: &str| {
            let err = build(bands, "refused.pmtiles", text(name)).unwrap_err();
            assert!(
                err.to_string()
                    .contains(&format!("{name:?} is not a property")),
                "{err}"
            );
        };
        let cells = Band::new(&pop, "c", 0, 1).with_cells(CellSystem::Grid);
        refused(std::slice::from_ref(&cells), "ppo");
        // A category label is known once the cells are counted.
        let counted = |name: &str| {
            let opts = PyramidOptions {
                export: text(name),
                cluster_categories: Some("kind".into()),
                ..Default::default()
            };
            let bands = [
                Band::new(&pop, "p", 2, 3),
                Band::new(&kinds, "c", 0, 1).with_cells(CellSystem::Grid),
            ];
            build_pyramid(&bands, &dir.path().join("labels.pmtiles"), &opts)
        };
        counted("kind:a").unwrap();
        let err = counted("kind:zzz").unwrap_err();
        for part in ["band \"c\"", "\"kind:zzz\" is not", "\"kind:a\""] {
            assert!(err.to_string().contains(part), "{err}");
        }
        // Before a later band is read: this one's rows are not readable.
        let broken = dir.path().join("broken.parquet");
        let mut bytes = std::fs::read(&pop).unwrap();
        bytes[4..200].fill(0xff);
        std::fs::write(&broken, bytes).unwrap();
        let bands = [
            Band::new(&kinds, "c", 0, 1).with_cells(CellSystem::Grid),
            Band::new(&broken, "p", 2, 3),
        ];
        let opts = PyramidOptions {
            export: text("kind:zzz"),
            cluster_categories: Some("kind".into()),
            ..Default::default()
        };
        let err = build_pyramid(&bands, &dir.path().join("early.pmtiles"), &opts).unwrap_err();
        assert!(err.to_string().contains("\"kind:zzz\" is not"), "{err}");

        let tiled = [Band::new(&pop, "x", 0, 1)];
        let (reused, _) = build(&tiled, "number.pmtiles", ExportOptions::default()).unwrap();
        refused(&[Band::new(&reused, "x", 0, 1)], "ppo");
        let bands = [Band::new(&reused, "x", 0, 1), Band::new(&pop, "x", 2, 3)];
        let (_, warned) = build(&bands, "reused.pmtiles", text("pop")).unwrap();
        assert_eq!(warned.len(), 1, "{warned:?}");
        for part in ["number.pmtiles", "Number"] {
            assert!(warned[0].contains(part), "{warned:?}");
        }

        // Tiled again as text and reused, it counts as the band that holds it.
        let (reused, _) = build(&tiled, "text.pmtiles", text("pop")).unwrap();
        let bands = [Band::new(&reused, "x", 0, 1), Band::new(&rank, "x", 2, 3)];
        let (_, warned) = build(&bands, "held.pmtiles", text("pop")).unwrap();
        assert_eq!(warned.len(), 1, "{warned:?}");
        assert!(warned[0].contains("rank.parquet"), "{warned:?}");
    }

    /// #953: which GeoParquet band has a category count or `coalesced_count`
    /// is known once it is converted. The band without it is tiled all the
    /// same, and a label that no band has is refused.
    #[test]
    fn a_string_property_only_the_data_settles_applies_to_the_bands_that_hold_it() {
        use std::sync::Arc;
        let dir = tempfile::tempdir().unwrap();
        let input = |name: &str, kinds: [&str; 2], geoms: [geo::Geometry<f64>; 2]| {
            let path = dir.path().join(format!("{name}.parquet"));
            let field = arrow_schema::Field::new("kind", arrow_schema::DataType::Utf8, false);
            let values = Arc::new(arrow_array::StringArray::from(kinds.to_vec()));
            crate::overview::testutil::write_input_columns(
                &path,
                &geoms.map(Some),
                false,
                vec![(field, values)],
            );
            path
        };
        let build = |bands: &[Band], convert: &ConvertOptions, name: &str| {
            let output = dir.path().join("out.pmtiles");
            let opts = PyramidOptions {
                export: ExportOptions::default().with_string_properties(vec![name.into()]),
                convert: convert.clone(),
                work_dir: Some(dir.path().to_path_buf()),
                ..Default::default()
            };
            build_pyramid(bands, &output, &opts).map(|report| {
                let warned: Vec<_> = (report.diagnostics.iter())
                    .filter(|d| matches!(d, Diagnostic::StringPropertyNotApplied { .. }))
                    .map(ToString::to_string)
                    .collect();
                let silent = crate::diagnostics::Diagnostics::silent();
                let fields = BandArchive::open(&output, "x", &silent).unwrap().fields;
                (fields[name].clone(), warned)
            })
        };
        // The band that lacks the name is warned about, in either order.
        let check = |with: &Path, without: &Path, convert: &ConvertOptions, name: &str| {
            for (first, second) in [(with, without), (without, with)] {
                let bands = [Band::new(first, "x", 0, 1), Band::new(second, "x", 2, 3)];
                let (field, warned) = build(&bands, convert, name).unwrap();
                assert_eq!(field, "String", "{name}");
                assert_eq!(warned.len(), 1, "{warned:?}");
                let without = without.file_name().unwrap().to_str().unwrap();
                assert!(warned[0].contains(without), "{warned:?}");
            }
        };

        let points = || [(10.0, 10.0), (10.0001, 10.0)].map(|p| geo::Point::from(p).into());
        let (a, b) = (
            input("a", ["a", "a"], points()),
            input("b", ["b", "b"], points()),
        );
        let clustered = ConvertOptions {
            cluster: true,
            cluster_categories: Some("kind".into()),
            ..Default::default()
        };
        check(&a, &b, &clustered, "kind:a");
        let bands = [Band::new(&a, "x", 0, 1), Band::new(&b, "x", 2, 3)];
        let err = build(&bands, &clustered, "kind:zzz").unwrap_err();
        assert!(err.to_string().contains("\"kind:zzz\" is not"), "{err}");
        let with = |bands: &[Band], export: ExportOptions| {
            let opts = PyramidOptions {
                export,
                convert: clustered.clone(),
                cluster_categories: (bands.iter().any(|b| b.cells.is_some()))
                    .then(|| "kind".into()),
                ..Default::default()
            };
            let output = dir.path().join("with.pmtiles");
            build_pyramid(bands, &output, &opts).map(|report| {
                let warned: Vec<_> = (report.diagnostics.iter())
                    .filter(|d| matches!(d, Diagnostic::StringPropertyNotApplied { .. }))
                    .map(ToString::to_string)
                    .collect();
                let silent = crate::diagnostics::Diagnostics::silent();
                let fields =
                    |layer: &str| BandArchive::open(&output, layer, &silent).unwrap().fields;
                (
                    bands.iter().map(|b| fields(&b.layer)).collect::<Vec<_>>(),
                    warned,
                )
            })
        };
        let text = |names: &[&str]| {
            ExportOptions::default()
                .with_string_properties(names.iter().map(ToString::to_string).collect())
        };
        // A cell band can be the last to settle it, or not, or lack it.
        let cells = |path: &Path, lo, hi| Band::new(path, "x", lo, hi).with_cells(CellSystem::Grid);
        for bands in [
            [cells(&b, 0, 1), Band::new(&a, "x", 2, 3)],
            [Band::new(&b, "x", 2, 3), cells(&a, 0, 1)],
            [Band::new(&a, "x", 2, 3), cells(&b, 0, 1)],
        ] {
            let (fields, warned) = with(&bands, text(&["kind:a"])).unwrap();
            assert_eq!(fields[0]["kind:a"], "String");
            assert_eq!(warned.len(), 1, "{warned:?}");
            assert!(warned[0].contains("b.parquet"), "{warned:?}");
        }
        // Each layer lacks one name, and the joint size cap reads both again.
        let bands = [Band::new(&a, "a", 0, 1), Band::new(&b, "b", 0, 1)];
        let capped = ExportOptions {
            tile_size_limit: Some(1),
            ..text(&["kind:a", "kind:b"])
        };
        let (fields, warned) = with(&bands, capped).unwrap();
        assert_eq!(fields[0]["kind:a"], "String");
        assert_eq!(fields[1]["kind:b"], "String");
        assert_eq!(warned.len(), 2, "{warned:?}");
        // One band can lack several names.
        let bands = [
            Band::new(input("c", ["c", "c"], points()), "x", 0, 1),
            Band::new(input("ab", ["a", "b"], points()), "x", 2, 3),
        ];
        let (_, warned) = with(&bands, text(&["kind:a", "kind:b"])).unwrap();
        assert_eq!(warned.len(), 2, "{warned:?}");
        // A selection that drops the count is refused before any band is tiled.
        let selected = ExportOptions {
            properties: crate::overview::properties::PropertySelection {
                include: Some(vec!["kind".into()]),
                ..Default::default()
            },
            ..text(&["kind:a"])
        };
        let err = with(&bands, selected).unwrap_err();
        assert!(
            matches!(
                &err,
                PyramidError::BandExport {
                    error: ExportError::PropertyRequiredByKnob { .. },
                    ..
                }
            ),
            "{err:?}"
        );

        let line = |x: f64| geo::LineString::from(vec![(x, 10.0), (x + 5.0, 10.0)]).into();
        let (joined, apart) = (
            input("joined", ["a", "a"], [line(0.0), line(5.0)]),
            input("apart", ["a", "a"], [line(0.0), line(50.0)]),
        );
        let coalesced = ConvertOptions {
            coalesce_lines: true,
            ..Default::default()
        };
        check(&joined, &apart, &coalesced, "coalesced_count");
    }

    /// #949: a pyramid of cells alone may write `point_count` as text beside
    /// a selection that does not name it.
    #[test]
    fn a_cells_only_pyramid_ignores_the_selection() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("points.parquet");
        let geoms = [Some(geo::Geometry::Point(geo::Point::new(10.0, 10.0)))];
        crate::overview::testutil::write_input(&input, &geoms, false, None);
        let opts = PyramidOptions {
            export: ExportOptions {
                properties: crate::overview::properties::PropertySelection {
                    include: Some(vec!["name".into()]),
                    ..Default::default()
                },
                ..ExportOptions::default().with_string_properties(vec!["point_count".into()])
            },
            work_dir: Some(dir.path().to_path_buf()),
            ..Default::default()
        };
        let bands = [Band::new(&input, "pts", 0, 1).with_cells(CellSystem::Grid)];
        build_pyramid(&bands, &dir.path().join("cells.pmtiles"), &opts).unwrap();
    }

    #[test]
    fn pyramid_joined_source_valve_leaves_one_feature_over_an_unreachable_cap() {
        let dir = tempfile::tempdir().unwrap();
        let geoms = (0..4)
            .map(|i| {
                Some(geo::Geometry::Polygon(
                    geo::Rect::new((i as f64 * 20.0, 0.0), (i as f64 * 20.0 + 5.0, 5.0))
                        .to_polygon(),
                ))
            })
            .collect::<Vec<_>>();
        let bands = ["a", "b"]
            .into_iter()
            .map(|name| {
                let input = dir.path().join(format!("{name}.parquet"));
                crate::overview::testutil::write_input(&input, &geoms, false, None);
                Band::new(input, name, 0, 0)
            })
            .collect::<Vec<_>>();
        let output = dir.path().join("out.pmtiles");
        let report = build_pyramid(
            &bands,
            &output,
            &PyramidOptions {
                export: ExportOptions {
                    tile_size_limit: Some(1),
                    ..Default::default()
                },
                work_dir: Some(dir.path().to_path_buf()),
                ..Default::default()
            },
        )
        .unwrap();
        // One valve across both layers (#873's fallbacks included): an
        // unreachable cap leaves a lone feature in the whole joined tile.
        let tile = crate::vector_tile::Tile::decode(decoded_tiles(&output)[&0].as_slice()).unwrap();
        assert_eq!(
            tile.layers.iter().map(|l| l.features.len()).sum::<usize>(),
            1
        );
        let over: usize = report
            .diagnostics
            .iter()
            .filter_map(|d| match d {
                crate::diagnostics::Diagnostic::TilesOverLimit { count, .. } => Some(*count),
                _ => None,
            })
            .sum();
        assert_eq!(over, 1, "the one output tile over the cap is counted once");
        assert!(
            report.diagnostics.iter().any(|d| matches!(
                d,
                crate::diagnostics::Diagnostic::TilesOverLimit {
                    count: 1,
                    merged_tiles: 1,
                    ..
                }
            )),
            "the lone survivor is a merge"
        );
        assert!(report.diagnostics.iter().any(|d| matches!(d,
            crate::diagnostics::Diagnostic::Merged { count } if *count > 0
        )));
    }

    /// #838 + #873: the merge valve's last fallback (coarser extent) keeps
    /// each band's features in that band's layer of the joined tile.
    #[test]
    fn joined_valve_extent_fallback_keeps_each_layer() {
        let dir = tempfile::tempdir().unwrap();
        // Dense detailed rings per band: the merge valve runs out of gaps
        // and the extent fallback re-encodes the tile.
        let ring = |cx: f64, cy: f64| {
            let pts: Vec<(f64, f64)> = (0..200)
                .map(|i| {
                    let a = i as f64 / 200.0 * std::f64::consts::TAU;
                    let r = 2.0 + 0.3 * (a * 17.0).sin();
                    (cx + r * a.cos(), cy + r * 0.8 * a.sin())
                })
                .collect();
            Some(geo::Geometry::Polygon(geo::Polygon::new(
                pts.into(),
                vec![],
            )))
        };
        let grid = |dx: f64| {
            (0..60)
                .map(|i| {
                    ring(
                        (i % 10) as f64 * 9.0 - 45.0 + dx,
                        (i / 10) as f64 * 9.0 - 27.0,
                    )
                })
                .collect::<Vec<_>>()
        };
        let bands = [("a", 0.0), ("b", 4.5)]
            .into_iter()
            .map(|(name, dx)| {
                let input = dir.path().join(format!("{name}.parquet"));
                crate::overview::testutil::write_input(&input, &grid(dx), false, None);
                Band::new(input, name, 0, 0)
            })
            .collect::<Vec<_>>();
        let run = |cap: Option<usize>| {
            let output = dir.path().join(format!("out-{cap:?}.pmtiles"));
            build_pyramid(
                &bands,
                &output,
                &PyramidOptions {
                    export: ExportOptions {
                        tile_size_limit: cap,
                        ..Default::default()
                    },
                    work_dir: Some(dir.path().to_path_buf()),
                    ..Default::default()
                },
            )
            .unwrap();
            decoded_tiles(&output)[&0].clone()
        };
        let free = run(None);
        let capped = run(Some(free.len() / 3));
        assert!(capped.len() <= free.len() / 3, "the valve fits");
        let tile = crate::vector_tile::Tile::decode(capped.as_slice()).unwrap();
        let mut names: Vec<_> = tile
            .layers
            .iter()
            .filter(|l| !l.features.is_empty())
            .map(|l| l.name.as_str())
            .collect();
        names.sort_unstable();
        assert_eq!(names, ["a", "b"], "each band keeps its own layer");
        assert!(
            tile.layers.iter().all(|l| l.extent < Some(4096)),
            "the extent fallback re-encoded the tile"
        );
    }

    /// Two bands whose z0 tiles each fit a 100-byte raw cap alone; the join
    /// does not, and no feature shows on the joint valve's coarsest grid.
    fn coarse_join(feature_id: Option<&str>) -> (tempfile::TempDir, PyramidReport) {
        let dir = tempfile::tempdir().unwrap();
        let bands = ["a", "b"].map(|name| {
            let input = dir.path().join(format!("{name}.parquet"));
            let geoms = (0..2)
                .map(|i| {
                    let x = 0.3 + f64::from(i) * 0.3;
                    Some(geo::Rect::new((x, 0.3), (x + 0.2, 0.5)).to_polygon().into())
                })
                .collect::<Vec<_>>();
            crate::overview::testutil::write_input(&input, &geoms, false, None);
            Band::new(input, name, 0, 0)
        });
        let report = build_pyramid(
            &bands,
            &dir.path().join("out.pmtiles"),
            &PyramidOptions {
                export: ExportOptions {
                    tile_size_limit: Some(100),
                    compressed_tile_size_limit: None,
                    feature_id: feature_id.map(str::to_string),
                    ..Default::default()
                },
                work_dir: Some(dir.path().to_path_buf()),
                ..Default::default()
            },
        )
        .unwrap();
        (dir, report)
    }

    #[test]
    fn joined_screen_measures_joins_near_the_gzip_cap() {
        // A join can deflate worse than the sum of its separately compressed
        // parts, so the screen cannot skip it on the parts' sizes.
        let dir = tempfile::tempdir().unwrap();
        let mut state = 0x2545_f491_4f6c_dd1d_u64;
        let mut text = |base: u8| {
            (0..10_000)
                .map(|_| {
                    state = state
                        .wrapping_mul(6_364_136_223_846_793_005)
                        .wrapping_add(1);
                    char::from(base + (state >> 59) as u8 % 26)
                })
                .collect::<String>()
        };
        // Disjoint alphabets: one deflate block spanning both layers needs a
        // larger code than either part.
        let bands = [("a", b'a'), ("b", b'A')].map(|(name, base)| {
            let input = dir.path().join(format!("{name}.parquet"));
            let geoms = (0..4)
                .map(|i| {
                    let x = -40.0 + f64::from(i) * 20.0;
                    Some(
                        geo::Rect::new((x, 0.0), (x + 10.0, 10.0))
                            .to_polygon()
                            .into(),
                    )
                })
                .collect::<Vec<_>>();
            let values =
                arrow_array::StringArray::from((0..4).map(|_| text(base)).collect::<Vec<_>>());
            crate::overview::testutil::write_input_with_column(
                &input,
                &geoms,
                "s",
                std::sync::Arc::new(values),
                None,
            );
            Band::new(input, name, 0, 0)
        });
        let stored = |bands: &[Band], cap: Option<usize>| {
            let output = dir
                .path()
                .join(format!("out-{}-{cap:?}.pmtiles", bands.len()));
            build_pyramid(
                bands,
                &output,
                &PyramidOptions {
                    export: ExportOptions {
                        tile_size_limit: None,
                        compressed_tile_size_limit: cap,
                        ..Default::default()
                    },
                    work_dir: Some(dir.path().to_path_buf()),
                    ..Default::default()
                },
            )
            .unwrap();
            let bytes = std::fs::read(&output).unwrap();
            let header = Header::from_bytes(&bytes[..127]).unwrap();
            crate::pmtiles_writer::read_all_entries(&bytes, &header).unwrap()[0].length as usize
        };
        let parts = stored(&bands[..1], None) + stored(&bands[1..], None);
        let joined = stored(&bands, None);
        assert!(
            joined > parts,
            "the fixture's join deflates worse: {joined} vs {parts}"
        );
        assert!(
            stored(&bands, Some(parts)) <= parts,
            "the join was refitted"
        );
    }

    #[test]
    fn joined_retry_skips_combining_a_replaced_tile() {
        let (dir, _) = coarse_join(None);
        let combined = COMBINED_INPUTS.lock().unwrap().clone();
        // Two bands, joined once by the screen to measure it; the merge does
        // not combine it again only to throw it away.
        let ours = combined
            .iter()
            .filter(|input| input.starts_with(dir.path()));
        assert_eq!(ours.count(), 2);
    }

    #[test]
    fn joined_retry_spills_source_accounting_in_the_spill_dir() {
        // It points TMPDIR at a missing directory, so it runs in its own
        // process even under plain `cargo test`.
        if !crate::test_env::run_in_child(
            module_path!(),
            "joined_retry_spills_source_accounting_in_the_spill_dir",
            &[],
        ) {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let bands = [("a", 0.0), ("b", 0.5)].map(|(name, dy)| {
            let input = dir.path().join(format!("{name}.parquet"));
            let geoms = (0..2000)
                .map(|i| {
                    let (x, y) = (
                        f64::from(i % 50) * 3.0 - 75.0,
                        f64::from(i / 50) * 3.0 - 60.0,
                    );
                    Some(geo::Point::new(x, y + dy).into())
                })
                .collect::<Vec<_>>();
            crate::overview::testutil::write_input(&input, &geoms, false, None);
            Band::new(input, name, 0, 0)
        });
        let spill = dir.path().join("spill");
        std::fs::create_dir(&spill).unwrap();
        let run = |bands: &[Band], cap: Option<usize>, name: &str| {
            let output = dir.path().join(name);
            let options = PyramidOptions {
                export: ExportOptions {
                    tile_size_limit: cap,
                    compressed_tile_size_limit: None,
                    feature_id: Some("id".into()),
                    spill_dir: Some(spill.clone()),
                    ..Default::default()
                },
                convert: crate::ConvertOptions {
                    spill_dir: Some(spill.clone()),
                    ..Default::default()
                },
                work_dir: Some(dir.path().to_path_buf()),
                ..Default::default()
            };
            build_pyramid(bands, &output, &options).map(|_| decoded_tiles(&output)[&0].len())
        };
        let a = run(&bands[..1], None, "a.pmtiles").unwrap();
        let b = run(&bands[1..], None, "b.pmtiles").unwrap();
        // Each layer fits alone; the join does not, so the retry runs.
        let cap = a.max(b) + a.min(b) / 2;
        std::env::set_var("TMPDIR", dir.path().join("missing"));
        assert!(run(&bands, Some(cap), "out.pmtiles").unwrap() <= cap);
    }

    /// #939: what the bands' own tiles and the joined ones lost, counted once
    /// in each tile written.
    #[test]
    fn a_layered_build_counts_the_features_each_tile_lost_once() {
        let dir = tempfile::tempdir().unwrap();
        let bands = [("a", 0, 2, 0.0), ("b", 1, 3, 0.4)].map(|(name, min, max, shift)| {
            let input = dir.path().join(format!("{name}.parquet"));
            let square = |i: i32| {
                let (x, y) = (f64::from(i % 60) * 2.0 + shift, f64::from(i / 60) * 2.0);
                Some(
                    geo::Rect::new((x, y), (x + 1.5, y + 1.5))
                        .to_polygon()
                        .into(),
                )
            };
            let geoms = (0..1800).map(square).collect::<Vec<_>>();
            crate::overview::testutil::write_input(&input, &geoms, false, None);
            Band::new(input, name, min, max)
        });
        let run = |valve, limit| {
            let output = dir.path().join("out.pmtiles");
            let options = PyramidOptions {
                export: ExportOptions {
                    size_valve: valve,
                    tile_size_limit: limit,
                    compressed_tile_size_limit: None,
                    ..Default::default()
                },
                ..Default::default()
            };
            let report = build_pyramid(&bands, &output, &options).unwrap();
            let features = |raw: &Vec<u8>| -> usize {
                let tile = crate::vector_tile::Tile::decode(raw.as_slice()).unwrap();
                tile.layers.iter().map(|l| l.features.len()).sum()
            };
            let written: usize = decoded_tiles(&output).values().map(features).sum();
            let lost = report.diagnostics.iter().filter_map(|d| match d {
                Diagnostic::FeaturesReduced { count, .. } => Some(*count),
                _ => None,
            });
            (written, lost.sum::<usize>())
        };
        for valve in [crate::SizeValve::Merge, crate::SizeValve::Drop] {
            let (all, none) = run(valve, None);
            let (written, lost) = run(valve, Some(20_000));
            assert_eq!(none, 0);
            assert!(lost > 1_000);
            assert_eq!(written + lost, all, "{valve:?}");
        }
    }

    #[test]
    fn joined_valve_keeps_a_feature_that_shows() {
        let (dir, report) = coarse_join(None);
        let raw = &decoded_tiles(&dir.path().join("out.pmtiles"))[&0];
        assert!(raw.len() <= 100, "{}", raw.len());
        let tile = crate::vector_tile::Tile::decode(raw.as_slice()).unwrap();
        assert!(tile.layers.iter().any(|l| !l.features.is_empty()));
        assert_eq!(report.total_tiles, 1);
    }

    #[test]
    fn joined_valve_warns_that_source_losses_miss_its_drops() {
        let (_, report) = coarse_join(Some("id"));
        assert!(report.diagnostics.iter().any(|d| matches!(
            d,
            crate::diagnostics::Diagnostic::Advisory { message, .. }
                if message.contains("source losses")
        )));
    }

    #[test]
    fn joined_archive_does_not_bypass_the_source_valve() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("source.parquet");
        let geoms = (0..4)
            .map(|i| {
                Some(geo::Geometry::Polygon(
                    geo::Rect::new((i as f64 * 20.0, 0.0), (i as f64 * 20.0 + 5.0, 5.0))
                        .to_polygon(),
                ))
            })
            .collect::<Vec<_>>();
        crate::overview::testutil::write_input(&input, &geoms, false, None);
        let archive = dir.path().join("archive.pmtiles");
        write_band_tiles(&archive, "archive", &[((0, 0, 0), layer_tile("archive"))]);
        let output = dir.path().join("mixed.pmtiles");
        let report = build_pyramid(
            &[
                Band::new(input, "source", 0, 0),
                Band::new(archive, "archive", 0, 0),
            ],
            &output,
            &PyramidOptions {
                export: ExportOptions {
                    tile_size_limit: Some(1),
                    ..Default::default()
                },
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(
            report
                .diagnostics
                .iter()
                .filter_map(|d| match d {
                    crate::diagnostics::Diagnostic::Merged { count } => Some(count),
                    _ => None,
                })
                .sum::<usize>(),
            3,
            "the source runs its ordinary merge valve before the archive join"
        );
        assert!(!report
            .diagnostics
            .iter()
            .any(|d| matches!(d, crate::diagnostics::Diagnostic::ValveDropped { .. })));
    }

    /// #821: the merge spools in the caller's spill directory, not the
    /// system one. A missing one fails the merge before it writes anything.
    #[test]
    fn merge_spools_in_the_spill_dir() {
        let dir = tempfile::tempdir().unwrap();
        let (a, out) = (dir.path().join("a.pmtiles"), dir.path().join("out.pmtiles"));
        write_band_tiles(&a, "a", &[((0, 0, 0), layer_tile("a"))]);
        let bands = [Band::parse(&format!("0-0:{}:a", a.display())).unwrap()];
        let options = |spill: PathBuf| BandMergeOptions {
            spill_dir: Some(spill),
            ..Default::default()
        };
        let missing = dir.path().join("missing");
        assert!(merge_bands_with_options(&bands, &out, &options(missing)).is_err());
        assert!(!out.exists());
        merge_bands_with_options(&bands, &out, &options(dir.path().to_path_buf())).unwrap();
        assert!(out.exists());
    }

    /// #403: the shared-zoom merge hands the writer one dedup keyspace. A
    /// tile copied through was keyed on its compressed bytes but a combined
    /// tile on its uncompressed bytes, so two ids whose stored bodies are
    /// byte-identical — a combined `a‖b` and a band's own `a‖b` tile — never
    /// met in the dedup cache, and the merged archive stored the body twice.
    #[test]
    fn combined_and_copied_tiles_share_one_dedup_keyspace() {
        let dir = tempfile::tempdir().unwrap();
        let (a, b, out) = (
            dir.path().join("a.pmtiles"),
            dir.path().join("b.pmtiles"),
            dir.path().join("out.pmtiles"),
        );
        let both = [layer_tile("a"), layer_tile("b")].concat();
        write_band_tiles(&a, "a", &[((0, 0, 0), layer_tile("a"))]);
        write_band_tiles(
            &b,
            "b",
            &[((0, 0, 0), layer_tile("b")), ((1, 0, 0), both.clone())],
        );
        let bands = [
            Band::parse(&format!("0-1:{}:a", a.display())).unwrap(),
            Band::parse(&format!("0-1:{}:b", b.display())).unwrap(),
        ];
        let report = merge_bands_with_options(
            &bands,
            &out,
            &BandMergeOptions {
                allow_missing_zooms: true,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(report.total_tiles, 2);
        assert_eq!(merged_layer_names(&out, 0, 0, 0), ["a", "b"], "combined");
        assert_eq!(merged_layer_names(&out, 1, 0, 0), ["a", "b"], "copied");

        let ranges: Vec<_> = ArchiveIndex::open(&out)
            .unwrap()
            .tiles()
            .map(|t| t.unwrap().range)
            .collect();
        assert_eq!(
            ranges[0], ranges[1],
            "the combined 0/0/0 and the copied 1/0/0 are the same bytes and must be stored once"
        );
    }

    /// Decode a merged tile's layer names in order.
    fn merged_layer_names(archive: &Path, z: u8, x: u32, y: u32) -> Vec<String> {
        use prost::Message;
        let a =
            BandArchive::open(archive, "", &crate::diagnostics::Diagnostics::default()).unwrap();
        let mut found = None;
        a.for_each_tile(|tz, tx, ty, data| {
            if (tz, tx, ty) == (z, x, y) {
                found = Some(
                    compression::decompress_capped(data, Compression::Gzip, MAX_TILE_BYTES)
                        .unwrap(),
                );
            }
            Ok(())
        })
        .unwrap();
        let plain = found.unwrap_or_else(|| panic!("tile {z}/{x}/{y} missing"));
        crate::vector_tile::Tile::decode(plain.as_slice())
            .unwrap()
            .layers
            .into_iter()
            .map(|l| l.name)
            .collect()
    }

    /// #380 on the pyramid path: a band declared `0-3` whose coarse zooms
    /// generalized to nothing holds tiles only at z3. `vector_layers[].minzoom`
    /// still declares z0 (checked elsewhere), but the merged PMTiles header
    /// must stay the zoom that actually holds a tile (#529, #522) — on both
    /// the single-pass and the shared-zoom path — or `go-pmtiles verify`
    /// rejects the archive.
    #[test]
    fn merge_header_is_actual_tiles_even_when_the_bands_declare_coarser_zooms() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.pmtiles");
        let b = dir.path().join("b.pmtiles");
        // Both archives declare a min zoom below their coarsest actual tile
        // (#380), exactly as a real per-band export would: band `a` covers
        // z0-3, band `b` (below) covers z1-3, so their archives declare
        // z0 and z1 respectively even though both hold tiles only at z3.
        write_band_with_payload(&a, "2024", &[(3, 1, 1)], &layer_tile("2024"), Some(0));
        write_band_with_payload(&b, "2025", &[(3, 2, 2)], &layer_tile("2025"), Some(1));

        // Single band, single-pass path.
        let out = dir.path().join("one.pmtiles");
        merge_bands(
            &[Band::parse(&format!("0-3:{}:2024", a.display())).unwrap()],
            &out,
        )
        .unwrap();
        let h = Header::from_bytes(&std::fs::read(&out).unwrap()).unwrap();
        assert_eq!((h.min_zoom, h.max_zoom), (3, 3), "single-pass header");
        crate::archive_index::assert_header_zooms_match_tiles(&out);
        // The band's declared range still reaches `vector_layers` through
        // its `LayerMeta` (no `set_declared_*` call needed).
        let meta: Value = serde_json::from_str(&read_metadata(&out)).unwrap();
        assert_eq!(meta["vector_layers"][0]["minzoom"], 0, "{meta}");
        assert_eq!(meta["vector_layers"][0]["maxzoom"], 3, "{meta}");

        // Two layers over shared zooms, two-phase path; both only hold a tile
        // at z3, so the merged header is (3, 3) regardless of either band's
        // declared range.
        let out = dir.path().join("two.pmtiles");
        merge_bands(
            &[
                Band::parse(&format!("2-3:{}:2024", a.display())).unwrap(),
                Band::parse(&format!("1-3:{}:2025", b.display())).unwrap(),
            ],
            &out,
        )
        .unwrap();
        let h = Header::from_bytes(&std::fs::read(&out).unwrap()).unwrap();
        assert_eq!((h.min_zoom, h.max_zoom), (3, 3), "two-phase header");
        crate::archive_index::assert_header_zooms_match_tiles(&out);
        let meta: Value = serde_json::from_str(&read_metadata(&out)).unwrap();
        let zooms: Vec<(String, u64, u64)> = meta["vector_layers"]
            .as_array()
            .unwrap()
            .iter()
            .map(|l| {
                (
                    l["id"].as_str().unwrap().to_string(),
                    l["minzoom"].as_u64().unwrap(),
                    l["maxzoom"].as_u64().unwrap(),
                )
            })
            .collect();
        assert_eq!(
            zooms,
            vec![("2024".into(), 2, 3), ("2025".into(), 1, 3)],
            "each band's declared range reaches vector_layers"
        );
    }

    /// #385: at a zoom two bands share, a tile both wrote carries both layers
    /// (the MVT layer messages concatenated, in band order); a tile only one
    /// band wrote passes through untouched; `vector_layers` lists both.
    #[test]
    fn merge_concatenates_layers_of_bands_sharing_a_zoom() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.pmtiles");
        let b = dir.path().join("b.pmtiles");
        write_band_with_payload(
            &a,
            "2024",
            &[(3, 1, 1), (3, 2, 2)],
            &layer_tile("2024"),
            None,
        );
        write_band_with_payload(
            &b,
            "2025",
            &[(3, 1, 1), (3, 3, 3)],
            &layer_tile("2025"),
            None,
        );

        // Both archives hold tiles only at z3, so both bands declare exactly
        // that -- the zoom range is not this test's concern.
        let out = dir.path().join("merged.pmtiles");
        let report = merge_bands(
            &[
                Band::parse(&format!("3-3:{}:2024", a.display())).unwrap(),
                Band::parse(&format!("3-3:{}:2025", b.display())).unwrap(),
            ],
            &out,
        )
        .unwrap();
        assert_eq!(report.total_tiles, 3, "three distinct tile ids");

        assert_eq!(merged_layer_names(&out, 3, 1, 1), vec!["2024", "2025"]);
        assert_eq!(merged_layer_names(&out, 3, 2, 2), vec!["2024"]);
        assert_eq!(merged_layer_names(&out, 3, 3, 3), vec!["2025"]);

        let meta: Value = serde_json::from_str(&read_metadata(&out)).unwrap();
        let ids: Vec<&str> = meta["vector_layers"]
            .as_array()
            .unwrap()
            .iter()
            .map(|l| l["id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, vec!["2024", "2025"]);
        assert_eq!(
            meta["vector_layers"][1]["fields"]["2025_f"],
            json!("Number")
        );
    }

    /// The writer appends tile data in add order, and row-major `(z, x, y)`
    /// order is not Hilbert order at any zoom ≥ 1, so a merge must add tiles by
    /// tile id for the archive to be `clustered` as go-pmtiles `verify` checks
    /// it. This is
    /// its check: walking the directory, each entry's offset is either one
    /// already seen (a dedup back-reference) or the current running end.
    #[test]
    fn merge_writes_shared_zoom_tiles_in_tile_id_order() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.pmtiles");
        let b = dir.path().join("b.pmtiles");
        // Every tile distinct, so nothing dedups and every offset is fresh.
        let z1: Vec<(u8, u32, u32)> = vec![(1, 0, 0), (1, 0, 1), (1, 1, 0), (1, 1, 1)];
        for (path, label) in [(&a, "a"), (&b, "b")] {
            let mut w = StreamingPmtilesWriter::new(Compression::Gzip).unwrap();
            w.set_layer_name(label);
            w.set_bounds(&TileBounds::new(-1.0, -1.0, 1.0, 1.0));
            for &(z, x, y) in &z1 {
                w.add_tile(z, x, y, &layer_tile(&format!("{label}-{x}-{y}")))
                    .unwrap();
            }
            w.finalize(path).unwrap();
        }

        let out = dir.path().join("merged.pmtiles");
        let report = merge_bands(
            &[
                Band::parse(&format!("1-1:{}:a", a.display())).unwrap(),
                Band::parse(&format!("1-1:{}:b", b.display())).unwrap(),
            ],
            &out,
        )
        .unwrap();
        assert_eq!(report.total_tiles, 4);

        let bytes = std::fs::read(&out).unwrap();
        let h = Header::from_bytes(&bytes).unwrap();
        assert!(h.clustered, "the writer stamps every archive clustered");
        let root = compression::decompress_capped(
            &bytes[h.root_dir_offset as usize..(h.root_dir_offset + h.root_dir_length) as usize],
            h.internal_compression,
            MAX_INTERNAL_BYTES,
        )
        .unwrap();
        let entries: Vec<(u64, u64, u32)> = decode_directory(&root)
            .unwrap()
            .iter()
            .filter(|e| e.run_length > 0)
            .map(|e| (e.tile_id, e.offset, e.length))
            .collect();
        assert_eq!(entries.len(), 4, "{entries:?}");
        assert!(
            offsets_are_clustered(
                entries
                    .iter()
                    .map(|&(_, offset, length)| (offset, u64::from(length)))
            ),
            "out-of-order entry in clustered archive: {entries:?}"
        );
    }

    /// For a pre-tiled band the `:LAYER` in `--band` is a label; the MVT layer
    /// name inside each tile is whatever the archive was exported with. Two
    /// archives both carrying layer `fields`, labelled `2024` and `2025`,
    /// passed validation and produced tiles with two layers named `fields` —
    /// an MVT §4.1 violation MapLibre resolves by keeping one of them. The
    /// archive's own layer id must match its label when bands share zooms.
    #[test]
    fn merge_rejects_shared_zoom_band_whose_archive_layer_differs_from_its_label() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.pmtiles");
        let b = dir.path().join("b.pmtiles");
        write_band_with_payload(&a, "fields", &[(3, 1, 1)], &layer_tile("fields"), None);
        write_band_with_payload(&b, "fields", &[(3, 1, 1)], &layer_tile("fields"), None);

        // Both archives hold tiles only at z3; the bands declare exactly
        // that so the zoom-range contract (#495) never fires here -- this
        // test is about the layer-label mismatch, not the zoom range.
        let out = dir.path().join("merged.pmtiles");
        let err = merge_bands(
            &[
                Band::parse(&format!("3-3:{}:2024", a.display())).unwrap(),
                Band::parse(&format!("3-3:{}:2025", b.display())).unwrap(),
            ],
            &out,
        )
        .unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("`2024`") && msg.contains("fields"),
            "must name both the label and the archive's layer: {msg}"
        );
        assert!(!out.exists(), "nothing should be written on a bad plan");
    }

    /// Only MVT tiles can be concatenated: two PNGs glued together are not a
    /// PNG. The tile type is in the header, so it is checked on open.
    #[test]
    fn non_mvt_band_archive_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("raster.pmtiles");
        write_band(
            &src,
            "agg",
            &[(3, 1, 1)],
            TileBounds::new(-1.0, -1.0, 1.0, 1.0),
            &[],
        );
        let mut bytes = std::fs::read(&src).unwrap();
        // Byte 99 of the header is the tile type; 2 is PNG.
        bytes[99] = 2;
        std::fs::write(&src, &bytes).unwrap();

        let out = dir.path().join("merged.pmtiles");
        let err = merge_bands(
            &[Band::parse(&format!("3-3:{}:agg", src.display())).unwrap()],
            &out,
        )
        .unwrap_err();
        assert!(err.to_string().contains("Png"), "{err}");
    }

    #[test]
    fn adjacent_bands_are_accepted() {
        let bands = vec![
            Band::parse("0-5:a.parquet:agg").unwrap(),
            Band::parse("6-8:b.parquet:agg").unwrap(),
            Band::parse("9-14:c.parquet:features").unwrap(),
        ];
        validate_bands(&bands).unwrap();
    }

    #[test]
    fn bad_range_is_rejected() {
        assert!(Band::parse("5-0:a.parquet:x").is_err());
        assert!(Band::parse("nope:a.parquet").is_err());
    }

    /// The grammar, as a table — the thing that was missing.
    ///
    /// Every earlier test asserted on hand-built `Band` structs or on
    /// `classify_band_input` directly, so nothing exercised the real entry
    /// point. That is why `s3://` URLs and globs were broken while their unit
    /// tests passed: a colon is legal in a path, and splitting on the last one
    /// mangled every URL and drive letter.
    #[test]
    fn band_spec_grammar() {
        let ok = |spec: &str| Band::parse(spec).unwrap_or_else(|e| panic!("{spec:?}: {e}"));

        // Paths that contain colons, with and without an explicit layer.
        let b = ok("0-5:s3://bucket/cells.parquet");
        assert_eq!(b.input, PathBuf::from("s3://bucket/cells.parquet"));
        assert_eq!(b.layer, "cells");

        let b = ok("0-5:s3://bucket/cells.parquet:aggregate");
        assert_eq!(b.input, PathBuf::from("s3://bucket/cells.parquet"));
        assert_eq!(b.layer, "aggregate");

        assert_eq!(
            ok("0-5:https://host/x.parquet").input,
            PathBuf::from("https://host/x.parquet")
        );
        assert_eq!(
            ok("0-9:/data/2024:06/x.pmtiles").input,
            PathBuf::from("/data/2024:06/x.pmtiles")
        );

        // Windows: a drive letter is a path, not a layer, both spellings.
        assert_eq!(
            ok("0-5:C:/data/x.pmtiles").input,
            PathBuf::from("C:/data/x.pmtiles")
        );
        let b = ok("0-5:C:data.parquet");
        assert_eq!(b.input, PathBuf::from("C:data.parquet"), "drive-relative");
        assert_eq!(b.layer, "data");

        // The ordinary three-part form still splits.
        let b = ok("6-8:cells_r8.parquet:aggregate");
        assert_eq!(b.input, PathBuf::from("cells_r8.parquet"));
        assert_eq!(b.layer, "aggregate");

        // A glob must not become a layer called "*".
        let b = ok("0-5:/data/cells/*.parquet");
        assert_eq!(b.layer, "cells", "glob falls back to the directory name");
        assert_eq!(ok("0-5:/data/cells/").layer, "cells", "directory input");

        // Whitespace is trimmed on both sides of the split.
        let b = ok("0-5: x.parquet : agg ");
        assert_eq!(b.input, PathBuf::from("x.parquet"));
        assert_eq!(b.layer, "agg");

        // Rejections.
        for bad in [
            "0-5",             // no path
            "x:y.parquet",     // no range
            "5-0:x.parquet",   // reversed
            "0-300:x.parquet", // not a u8
            "-1-5:x.parquet",  // negative
            "0-5:",            // empty path
            "0-5:x.parquet:",  // empty layer
            "0-31:x.parquet",  // above the zoom ceiling
            "0-32:x.parquet",  // the overflow threshold itself
        ] {
            assert!(Band::parse(bad).is_err(), "{bad:?} must be rejected");
        }

        // The ceiling is inclusive at 30.
        assert_eq!(ok("0-30:x.parquet").max_zoom, 30);
    }

    // --- merge tests ---------------------------------------------------

    /// Write a band archive: `tiles` all share one payload, so the band writer
    /// dedups and run-length encodes them the way a real aggregate band does.
    fn write_band(
        path: &Path,
        layer: &str,
        tiles: &[(u8, u32, u32)],
        bounds: TileBounds,
        fields: &[(&str, &str)],
    ) {
        let mut w = StreamingPmtilesWriter::new(Compression::Gzip).unwrap();
        w.set_layer_name(layer);
        w.set_bounds(&bounds);
        if !fields.is_empty() {
            let map: HashMap<String, String> = fields
                .iter()
                .map(|&(k, v)| (k.to_string(), v.to_string()))
                .collect();
            w.set_fields(map);
        }
        for (z, x, y) in tiles {
            // A minimal MVT-ish payload; the merge never decodes it.
            w.add_tile(*z, *x, *y, &[0x1a, 0x02, 0x08, 0x01]).unwrap();
        }
        w.finalize(path).unwrap();
    }

    /// Like [`write_band`], but with the header's min/max zoom bytes
    /// (100/101) patched to declare a wider range than the tiles actually
    /// written -- what an externally produced archive might do (both `None`
    /// leaves the header honest).
    ///
    /// `StreamingPmtilesWriter` never widens its own header
    /// past the tiles it wrote (`go-pmtiles verify` rejects that);
    /// `set_declared_min_zoom`/`set_declared_max_zoom` widen only
    /// `vector_layers` -- see [`write_band_declared_in_metadata`] for that
    /// tylertoo-produced shape. `RangeFit` (#514) still has to classify a
    /// genuinely widened header correctly, so this patches the raw bytes an
    /// external writer could have stamped, the same way
    /// `empty_archive_with_a_real_declaration_stays_disjoint_under_the_flag`
    /// does.
    #[cfg(test)]
    fn write_band_declared_range(
        path: &Path,
        layer: &str,
        tiles: &[(u8, u32, u32)],
        bounds: TileBounds,
        declared_min_zoom: Option<u8>,
        declared_max_zoom: Option<u8>,
    ) {
        let mut w = StreamingPmtilesWriter::new(Compression::Gzip).unwrap();
        w.set_layer_name(layer);
        w.set_bounds(&bounds);
        for (z, x, y) in tiles {
            w.add_tile(*z, *x, *y, &[0x1a, 0x02, 0x08, 0x01]).unwrap();
        }
        w.finalize(path).unwrap();

        if declared_min_zoom.is_some() || declared_max_zoom.is_some() {
            let mut bytes = std::fs::read(path).unwrap();
            if let Some(z) = declared_min_zoom {
                bytes[100] = z;
            }
            if let Some(z) = declared_max_zoom {
                bytes[101] = z;
            }
            std::fs::write(path, bytes).unwrap();
        }
    }

    /// Like [`write_band`], but declaring a min and/or max zoom beyond the
    /// tiles actually written through the real writer API
    /// (`set_declared_min_zoom`/`set_declared_max_zoom`) -- exactly what a
    /// tylertoo per-band export produces under #380 (`tiles --min-zoom 0`
    /// over tiles that start deeper). The declaration lands
    /// only in `vector_layers`; the header stays the tiles written.
    #[cfg(test)]
    fn write_band_declared_in_metadata(
        path: &Path,
        layer: &str,
        tiles: &[(u8, u32, u32)],
        bounds: TileBounds,
        declared_min_zoom: Option<u8>,
        declared_max_zoom: Option<u8>,
    ) {
        let mut w = StreamingPmtilesWriter::new(Compression::Gzip).unwrap();
        w.set_layer_name(layer);
        w.set_bounds(&bounds);
        if let Some(z) = declared_min_zoom {
            w.set_declared_min_zoom(z);
        }
        if let Some(z) = declared_max_zoom {
            w.set_declared_max_zoom(z);
        }
        for (z, x, y) in tiles {
            w.add_tile(*z, *x, *y, &[0x1a, 0x02, 0x08, 0x01]).unwrap();
        }
        w.finalize(path).unwrap();
    }

    fn read_metadata(path: &Path) -> String {
        let bytes = std::fs::read(path).unwrap();
        let h = Header::from_bytes(&bytes).unwrap();
        let raw = &bytes[h.json_metadata_offset as usize
            ..(h.json_metadata_offset + h.json_metadata_length) as usize];
        let plain = compression::decompress_capped(raw, h.internal_compression, MAX_INTERNAL_BYTES)
            .unwrap();
        String::from_utf8(plain).unwrap()
    }

    /// The merge never called `set_bounds`, so the header carried
    /// `TileBounds::empty()` -- infinities saturating to min 214.7 / max -214.7 --
    /// and go-pmtiles rejected the archive: "bounds has area <= 0: clients may
    /// not display tiles correctly".
    #[test]
    fn merged_bounds_are_the_union_of_the_bands() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.pmtiles");
        let b = dir.path().join("b.pmtiles");
        write_band(
            &a,
            "agg",
            &[(2, 1, 1)],
            TileBounds::new(-10.0, -5.0, 0.0, 5.0),
            &[],
        );
        write_band(
            &b,
            "pts",
            &[(6, 30, 30)],
            TileBounds::new(-2.0, 1.0, 12.0, 20.0),
            &[],
        );

        // Each band declares exactly the one zoom its archive holds -- this
        // test is about bounds, not the zoom-range contract (#495).
        let out = dir.path().join("merged.pmtiles");
        merge_bands(
            &[
                Band::parse(&format!("2-2:{}:agg", a.display())).unwrap(),
                Band::parse(&format!("6-6:{}:pts", b.display())).unwrap(),
            ],
            &out,
        )
        .unwrap();

        let bytes = std::fs::read(&out).unwrap();
        let h = Header::from_bytes(&bytes).unwrap();
        // Bounds round-trip through i32 * 1e-7, so compare with a tolerance.
        assert!((h.min_lon + 10.0).abs() < 1e-6, "min_lon {}", h.min_lon);
        assert!((h.min_lat + 5.0).abs() < 1e-6, "min_lat {}", h.min_lat);
        assert!((h.max_lon - 12.0).abs() < 1e-6, "max_lon {}", h.max_lon);
        assert!((h.max_lat - 20.0).abs() < 1e-6, "max_lat {}", h.max_lat);
        assert!(h.max_lon > h.min_lon && h.max_lat > h.min_lat, "area <= 0");
    }

    /// The old merge expanded every run-length entry into an independent
    /// `data.clone()` and fed them to a writer whose dedup path
    /// `add_tile_compressed` bypassed entirely: a 300-byte band archive of
    /// 4,096 identical tiles came back out at 164,136 bytes -- a 547x blowup.
    #[test]
    fn merge_preserves_deduplication() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("dense.pmtiles");
        // z6 is 64x64 = 4,096 tiles with identical payloads: the band writer
        // dedups them to one body and one long run, and so must the merge.
        let tiles: Vec<(u8, u32, u32)> = (0..64u32)
            .flat_map(|x| (0..64u32).map(move |y| (6u8, x, y)))
            .collect();
        write_band(
            &src,
            "agg",
            &tiles,
            TileBounds::new(-1.0, -1.0, 1.0, 1.0),
            &[],
        );

        let out = dir.path().join("merged.pmtiles");
        let report = merge_bands(
            &[Band::parse(&format!("6-6:{}:agg", src.display())).unwrap()],
            &out,
        )
        .unwrap();
        assert_eq!(report.total_tiles, 4096);

        let src_len = std::fs::metadata(&src).unwrap().len();
        let out_len = std::fs::metadata(&out).unwrap().len();
        // The bound is loose so a directory-encoding change cannot make this flap.
        assert!(
            out_len < src_len * 4,
            "merged archive is {out_len} bytes against a {src_len}-byte source \
             ({:.0}x); deduplication was lost",
            out_len as f64 / src_len as f64
        );
    }

    /// Brace counting ignored string literals, so a field named with a `}`
    /// truncated the lifted object -- `{"a}b":"String"}` came out as `{"a}` --
    /// and the merged metadata was not parseable JSON at all.
    #[test]
    fn brace_in_field_name_round_trips_to_valid_json() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("braced.pmtiles");
        write_band(
            &src,
            "agg",
            &[(3, 1, 1)],
            TileBounds::new(-1.0, -1.0, 1.0, 1.0),
            &[("a}b", "String")],
        );

        let out = dir.path().join("merged.pmtiles");
        merge_bands(
            &[Band::parse(&format!("3-3:{}:agg", src.display())).unwrap()],
            &out,
        )
        .unwrap();

        let meta = read_metadata(&out);
        let v: Value = serde_json::from_str(&meta).unwrap_or_else(|e| panic!("{e}: {meta}"));
        assert_eq!(
            v["vector_layers"][0]["fields"]["a}b"],
            json!("String"),
            "{meta}"
        );
    }

    /// The layer id reached the metadata through `format!`, so a `"` or `\` in
    /// a --band layer name produced invalid JSON.
    #[test]
    fn quote_in_layer_name_produces_valid_json() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("q.pmtiles");
        write_band(
            &src,
            "agg",
            &[(3, 1, 1)],
            TileBounds::new(-1.0, -1.0, 1.0, 1.0),
            &[],
        );

        // Built directly rather than through Band::parse: a quote is a legal layer
        // name character, so serialization must escape it.
        let band = Band {
            input: src.clone(),
            layer: r#"a"b\c"#.to_string(),
            min_zoom: 3,
            max_zoom: 3,
            cells: None,
            cell_resolution: None,
        };
        let out = dir.path().join("merged.pmtiles");
        merge_bands(&[band], &out).unwrap();

        let meta = read_metadata(&out);
        let v: Value = serde_json::from_str(&meta).unwrap_or_else(|e| panic!("{e}: {meta}"));
        assert_eq!(v["vector_layers"][0]["id"], json!(r#"a"b\c"#), "{meta}");
    }

    /// Tiles at a zoom the band does not declare must not vanish without a word.
    /// The likeliest cause is a --minzoom/--maxzoom that disagrees with --band,
    /// so the count has to reach the user.
    #[test]
    fn out_of_band_tiles_are_reported() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("wide.pmtiles");
        write_band(
            &src,
            "agg",
            &[(3, 1, 1), (4, 2, 2), (5, 4, 4)],
            TileBounds::new(-1.0, -1.0, 1.0, 1.0),
            &[],
        );

        let out = dir.path().join("merged.pmtiles");
        let report = merge_bands(
            &[Band::parse(&format!("3-3:{}:agg", src.display())).unwrap()],
            &out,
        )
        .unwrap();
        assert_eq!(report.total_tiles, 1);
        assert_eq!(report.skipped, 2);
    }

    // ---- band zoom-range contract (#495, reworked for #514) ---------------

    /// A band whose declared range shares no zoom at all with what its
    /// archive *declares* is always an error -- there is no interpretation,
    /// and no flag, under which it could write anything. The message now
    /// says "declares", not "holds": #514 stopped treating the header as a
    /// fact about actual content.
    #[test]
    fn band_zoom_range_disjoint_from_archive_errors() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("archive.pmtiles");
        write_band(
            &src,
            "agg",
            &[(3, 1, 1), (4, 2, 2), (5, 4, 4)],
            TileBounds::new(-1.0, -1.0, 1.0, 1.0),
            &[],
        );

        let out = dir.path().join("merged.pmtiles");
        let err = merge_bands(
            &[Band::parse(&format!("8-10:{}:agg", src.display())).unwrap()],
            &out,
        )
        .unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("z8-10") && msg.contains("z3-5") && msg.contains("declares"),
            "{msg}"
        );
        assert!(!out.exists(), "nothing should be written on a bad plan");
    }

    /// #514 S2: a band that declares a wider range than its archive's header
    /// (honest here -- the header matches the actual tiles exactly) is
    /// accepted, with no error and no flag. The band's range fully *covers* the
    /// archive's actual tiles, so nothing is silently lost.
    #[test]
    fn band_wider_than_archive_actual_range_is_accepted() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("archive.pmtiles");
        // Honest header: no declared min/max beyond the tiles actually
        // written, so header == actual == z3-5.
        write_band(
            &src,
            "agg",
            &[(3, 1, 1), (4, 2, 2), (5, 4, 4)],
            TileBounds::new(-1.0, -1.0, 1.0, 1.0),
            &[],
        );

        // Declares z2-5; the archive only holds z3-5, but the band still
        // covers every actual tile the archive has.
        let out = dir.path().join("merged.pmtiles");
        let report = merge_bands(
            &[Band::parse(&format!("2-5:{}:agg", src.display())).unwrap()],
            &out,
        )
        .unwrap();
        assert_eq!(report.total_tiles, 3, "every tile the archive actually has");
        assert_eq!(report.skipped, 0, "nothing outside the band's range exists");
        assert!(out.exists());
    }

    /// #514 S1: the false accept, the core defect. A header widened over an
    /// empty span (#380) can make a band that shares no zoom with the
    /// archive's *actual* tiles look like an ordinary subrange of the
    /// *declared* header -- and the old header-keyed check accepted it
    /// silently, contributing zero tiles while the merged metadata still
    /// declared the band's full range. #514 classifies against actual
    /// content first: this is now [`RangeFit::DeclaredButEmpty`], which
    /// still proceeds (the header's own declaration says this span may
    /// legitimately be empty) but always warns.
    #[test]
    fn band_disjoint_from_actual_but_within_declared_header_warns() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("archive.pmtiles");
        // Widened header: declares z0-6, but the only tiles ever written are
        // z5-6 -- exactly #380's "coarse zooms generalized to nothing".
        write_band_declared_range(
            &src,
            "coarse",
            &[(5, 1, 1), (6, 2, 2)],
            TileBounds::new(-1.0, -1.0, 1.0, 1.0),
            Some(0),
            Some(6),
        );

        // Declares z0-4: a legitimate subrange of the *declared* z0-6
        // header, but shares no zoom with the archive's actual z5-6 tiles.
        let out = dir.path().join("merged.pmtiles");
        let report = merge_bands(
            &[Band::parse(&format!("0-4:{}:coarse", src.display())).unwrap()],
            &out,
        )
        .unwrap();
        assert_eq!(report.total_tiles, 0, "this band contributes nothing");
        assert_eq!(
            report.skipped, 2,
            "both of the archive's tiles are outside the band's declared range"
        );
        assert!(out.exists(), "a declared-but-empty span is not an error");
    }

    /// #554 review S2-1: the same #514 case, but for an archive tylertoo
    /// itself produced -- `tiles --min-zoom 0` over tiles at z5-14, used as
    /// `--band 0-4:a.pmtiles:roads`. The writer keeps that declaration out of
    /// the header and puts it only in `vector_layers[].minzoom`, so the
    /// classifier must read both to give #514's `DeclaredButEmpty` warning and
    /// not `Disjoint`. Built with the real writer API, not a byte patch.
    #[test]
    fn band_within_vector_layers_declaration_of_a_tylertoo_archive_warns() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("a.pmtiles");
        write_band_declared_in_metadata(
            &src,
            "roads",
            &[(5, 1, 1), (14, 2, 2)],
            TileBounds::new(-1.0, -1.0, 1.0, 1.0),
            Some(0),
            None,
        );
        let h = Header::from_bytes(&std::fs::read(&src).unwrap()).unwrap();
        assert_eq!(
            (h.min_zoom, h.max_zoom),
            (5, 14),
            "the header is honest: the declaration lives only in vector_layers"
        );
        crate::archive_index::assert_header_zooms_match_tiles(&src);

        let band = Band::parse(&format!("0-4:{}:roads", src.display())).unwrap();
        let archive =
            BandArchive::open(&src, "roads", &crate::diagnostics::Diagnostics::default()).unwrap();
        assert_eq!(archive.declared_zoom_range(true), (0, 14));
        assert_eq!(
            check_band_zoom_range(
                &band,
                &archive,
                false,
                &crate::diagnostics::Diagnostics::default()
            )
            .unwrap(),
            RangeFit::DeclaredButEmpty
        );

        let out = dir.path().join("merged.pmtiles");
        let report = merge_bands(&[band], &out).unwrap();
        assert_eq!(report.total_tiles, 0, "this band contributes nothing");
        assert!(out.exists(), "a declared-but-empty span is not an error");

        // Outside even the vector_layers declaration is still `Disjoint`.
        let far = dir.path().join("far.pmtiles");
        write_band_declared_in_metadata(
            &far,
            "roads",
            &[(5, 1, 1), (8, 2, 2)],
            TileBounds::new(-1.0, -1.0, 1.0, 1.0),
            Some(3),
            None,
        );
        let band = Band::parse(&format!("0-2:{}:roads", far.display())).unwrap();
        let archive =
            BandArchive::open(&far, "roads", &crate::diagnostics::Diagnostics::default()).unwrap();
        let err = check_band_zoom_range(
            &band,
            &archive,
            true,
            &crate::diagnostics::Diagnostics::default(),
        )
        .unwrap_err();
        assert!(err.to_string().contains("declares z3-8"), "{err}");
    }

    /// A band that overlaps the archive's actual tiles but does not cover
    /// all of them -- some real, already-tiled zoom would fall outside the
    /// band's range and be dropped -- is an error by default: this is the
    /// genuine "missing zoom" case #495 exists to catch.
    #[test]
    fn band_partially_overlapping_archive_actual_range_errors() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("archive.pmtiles");
        write_band(
            &src,
            "agg",
            &[(3, 1, 1), (4, 2, 2), (5, 4, 4), (6, 8, 8)],
            TileBounds::new(-1.0, -1.0, 1.0, 1.0),
            &[],
        );

        // Declares z0-4: overlaps the archive's actual z3-6 at z3-4, but
        // z5-6 -- real tiles -- fall outside the band and would be dropped.
        let out = dir.path().join("merged.pmtiles");
        let err = merge_bands(
            &[Band::parse(&format!("0-4:{}:agg", src.display())).unwrap()],
            &out,
        )
        .unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("z0-4") && msg.contains("z3-6") && msg.contains("z5-6"),
            "{msg}"
        );
        assert!(!out.exists(), "nothing should be written on a bad plan");
    }

    /// The same partial overlap as above, but with `allow_missing_zooms`
    /// set: the build proceeds, the dropped zooms are only a warning, and
    /// the archive is written with whatever falls inside the band's range.
    #[test]
    fn band_partial_overlap_allowed_with_flag_warns() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("archive.pmtiles");
        write_band(
            &src,
            "agg",
            &[(3, 1, 1), (4, 2, 2), (5, 4, 4), (6, 8, 8)],
            TileBounds::new(-1.0, -1.0, 1.0, 1.0),
            &[],
        );

        let out = dir.path().join("merged.pmtiles");
        let report = merge_bands_with_options(
            &[Band::parse(&format!("0-4:{}:agg", src.display())).unwrap()],
            &out,
            &BandMergeOptions {
                allow_missing_zooms: true,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(report.total_tiles, 2, "only z3 and z4 fall inside the band");
        assert_eq!(report.skipped, 2, "z5 and z6 were dropped");
        assert!(out.exists());
    }

    /// A band declaring a strict subrange of what its archive actually holds
    /// is fully supported and unremarkable -- the documented way to split
    /// one pre-tiled archive across several bands. No error, and the merge
    /// proceeds normally; tiles outside the declared subrange are still
    /// dropped and counted in `skipped`, just without the old "different
    /// range" framing.
    #[test]
    fn band_subrange_of_archive_is_accepted_quietly() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("archive.pmtiles");
        write_band(
            &src,
            "agg",
            &[(3, 1, 1), (4, 2, 2), (5, 4, 4)],
            TileBounds::new(-1.0, -1.0, 1.0, 1.0),
            &[],
        );

        // z3-4 is a strict subrange of the archive's actual z3-5.
        let out = dir.path().join("merged.pmtiles");
        let report = merge_bands(
            &[Band::parse(&format!("3-4:{}:agg", src.display())).unwrap()],
            &out,
        )
        .unwrap();
        assert_eq!(
            report.total_tiles, 2,
            "z5 tile outside the declared subrange"
        );
        assert_eq!(report.skipped, 1);
    }

    /// #514: a zero-tile archive is [`RangeFit::EmptyArchive`] whether or not
    /// the band's range includes z0: a dedicated "holds no tiles" message,
    /// bypassable with `--allow-missing-zooms`.
    #[test]
    fn empty_archive_is_classified_consistently_and_bypassable() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("empty.pmtiles");
        write_band(&src, "agg", &[], TileBounds::new(-1.0, -1.0, 1.0, 1.0), &[]);

        // A band starting above z0 can opt past it too.
        let out = dir.path().join("merged.pmtiles");
        let err = merge_bands(
            &[Band::parse(&format!("3-7:{}:agg", src.display())).unwrap()],
            &out,
        )
        .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("no tiles"), "{msg}");
        assert!(!out.exists());

        // With the flag, it is bypassable like any other `Overshoot`.
        let report = merge_bands_with_options(
            &[Band::parse(&format!("3-7:{}:agg", src.display())).unwrap()],
            &out,
            &BandMergeOptions {
                allow_missing_zooms: true,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(report.total_tiles, 0);
        assert!(out.exists());
    }

    /// The [`RangeFit`] matrix, straight off the pure classifier -- the
    /// value the merge loop now keys its skipped-tile logging on
    /// ([`log_band_skip`]), so a misclassification here is what would let a
    /// band that contributed nothing be reported as an ordinary subrange.
    #[test]
    fn range_fit_classifies_each_case() {
        let band = |lo: u8, hi: u8| Band {
            input: PathBuf::from("x.pmtiles"),
            layer: "agg".to_string(),
            min_zoom: lo,
            max_zoom: hi,
            cells: None,
            cell_resolution: None,
        };
        let fit = band_archive_range_fit;

        // No tiles, no usable declaration (z0-0 is what the writer emits for
        // a zero-tile archive whatever it was told): bypassable.
        assert_eq!(fit(&band(3, 7), (0, 0), None), RangeFit::EmptyArchive);
        // No tiles, but a real declaration the band falls inside.
        assert_eq!(fit(&band(3, 7), (0, 10), None), RangeFit::EmptyArchive);
        // No tiles and a real declaration the band falls entirely outside:
        // impossible, and no flag may bypass it (#527 review, finding 1).
        assert_eq!(fit(&band(0, 2), (8, 10), None), RangeFit::Disjoint);

        // Shares no zoom with the actual tiles, but does with the header.
        assert_eq!(
            fit(&band(0, 2), (0, 10), Some((5, 6))),
            RangeFit::DeclaredButEmpty
        );
        // Shares no zoom with either.
        assert_eq!(fit(&band(0, 2), (5, 10), Some((5, 6))), RangeFit::Disjoint);
        // Overlaps real tiles despite a header that excludes them: it can
        // write something, so never `Disjoint`.
        assert_eq!(fit(&band(5, 5), (0, 1), Some((5, 5))), RangeFit::Subrange);

        // Containment either way is a subrange; partial overlap overshoots.
        assert_eq!(fit(&band(0, 5), (0, 13), Some((0, 13))), RangeFit::Subrange);
        assert_eq!(fit(&band(0, 13), (3, 6), Some((3, 6))), RangeFit::Subrange);
        assert_eq!(fit(&band(0, 4), (3, 6), Some((3, 6))), RangeFit::Overshoot);
    }

    /// #527 review, finding 1: the empty-archive short-circuit ran *before*
    /// declared-disjointness was considered, so a band sharing no zoom with
    /// even what the archive declares was classified
    /// [`RangeFit::EmptyArchive`] -- and `--allow-missing-zooms` then waved
    /// through a range [`check_band_zoom_range`] documents as impossible
    /// under every flag. Disjointness wins now, so this stays a hard error
    /// with the flag set.
    ///
    /// The header is patched by hand because tylertoo's own writer cannot
    /// produce this: a zero-tile archive finalizes as z0-0 whatever
    /// `set_declared_min_zoom` was told (see
    /// [`empty_archive_is_classified_consistently_and_bypassable`], which
    /// pins the z0-0 case to `EmptyArchive`). An externally produced archive
    /// can declare a range it does not fill, and that declaration is real.
    #[test]
    fn empty_archive_with_a_real_declaration_stays_disjoint_under_the_flag() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("empty.pmtiles");
        write_band(&src, "agg", &[], TileBounds::new(-1.0, -1.0, 1.0, 1.0), &[]);
        // Header bytes 100/101 are min_zoom/max_zoom (PMTiles v3, no
        // checksum over them): declare z8-10 while holding nothing.
        let mut bytes = std::fs::read(&src).unwrap();
        bytes[100] = 8;
        bytes[101] = 10;
        std::fs::write(&src, &bytes).unwrap();

        let band = Band::parse(&format!("0-2:{}:agg", src.display())).unwrap();
        let out = dir.path().join("merged.pmtiles");

        // Without the flag: an error, as before.
        let err = merge_bands(std::slice::from_ref(&band), &out).unwrap_err();
        assert!(err.to_string().contains("z8-10"), "{err}");

        // With the flag: still an error, because the archive's only band could
        // never have contributed a tile.
        let err = merge_bands_with_options(
            std::slice::from_ref(&band),
            &out,
            &BandMergeOptions {
                allow_missing_zooms: true,
                ..Default::default()
            },
        )
        .unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("z0-2") && msg.contains("z8-10") && msg.contains("no zoom"),
            "expected the disjoint error, got: {msg}"
        );
        assert!(
            !out.exists(),
            "nothing should be written on an impossible plan"
        );
    }

    /// A band overlapping the archive's *actual* tiles is never `Disjoint`,
    /// even when a lying header declares a range those tiles fall outside:
    /// it can demonstrably write something, so the "there is no zoom this
    /// band could write" verdict would be false. Guards the ordering inside
    /// [`band_archive_range_fit`] against being "simplified" to check the
    /// declaration first.
    #[test]
    fn a_band_over_real_tiles_is_never_disjoint_despite_a_lying_header() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("liar.pmtiles");
        write_band(
            &src,
            "agg",
            &[(5, 4, 4)],
            TileBounds::new(-1.0, -1.0, 1.0, 1.0),
            &[],
        );
        // Declare z0-1 while actually holding z5.
        let mut bytes = std::fs::read(&src).unwrap();
        bytes[100] = 0;
        bytes[101] = 1;
        std::fs::write(&src, &bytes).unwrap();

        let out = dir.path().join("merged.pmtiles");
        let report = merge_bands(
            &[Band::parse(&format!("5-5:{}:agg", src.display())).unwrap()],
            &out,
        )
        .unwrap();
        assert_eq!(report.total_tiles, 1, "the real z5 tile is written");
    }

    /// #514 issue #3: `--allow-missing-zooms` lets a band declare deeper
    /// zooms than its archive actually has. `vector_layers[].maxzoom` uses
    /// the band's declared value (mirroring #380's minimum), but the merged
    /// PMTiles header's own `max_zoom` stays pinned to the deepest tile
    /// actually copied (#529, #522) -- `go-pmtiles verify` rejects a header
    /// claiming a zoom the directory does not address, so the two are
    /// expected to disagree here, not to agree.
    #[test]
    fn merge_vector_layers_declares_the_bands_max_zoom_but_header_is_actual() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("archive.pmtiles");
        // Actual tiles only reach z6; the band declares z3-10.
        write_band(
            &src,
            "agg",
            &[(3, 1, 1), (4, 2, 2), (5, 4, 4), (6, 8, 8)],
            TileBounds::new(-1.0, -1.0, 1.0, 1.0),
            &[],
        );

        let out = dir.path().join("merged.pmtiles");
        merge_bands_with_options(
            &[Band::parse(&format!("4-10:{}:agg", src.display())).unwrap()],
            &out,
            &BandMergeOptions {
                allow_missing_zooms: true,
                ..Default::default()
            }, // z3 falls outside the band -- a genuine `Overshoot`.
        )
        .unwrap();

        let h = Header::from_bytes(&std::fs::read(&out).unwrap()).unwrap();
        assert_eq!(
            h.max_zoom, 6,
            "header must be the deepest zoom actually copied (z3 was dropped as \
             out-of-band, z4-z6 were copied), never the band's declared z10"
        );

        let meta: Value = serde_json::from_str(&read_metadata(&out)).unwrap();
        assert_eq!(
            meta["vector_layers"][0]["maxzoom"], 10,
            "vector_layers still advertises the band's declared maximum"
        );
        crate::archive_index::assert_header_zooms_match_tiles(&out);
    }

    /// A band archive with no usable bounds must not vanish from the merged
    /// union without a trace: the report names which band(s) were dropped, and
    /// the union still reflects every band that did carry bounds.
    #[test]
    fn band_without_usable_bounds_is_reported() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.pmtiles");
        let b = dir.path().join("b.pmtiles");
        write_band(
            &a,
            "agg",
            &[(2, 1, 1)],
            TileBounds::new(-10.0, -5.0, 0.0, 5.0),
            &[],
        );
        // No set_bounds call: the writer's default TileBounds::empty()
        // serializes to a header that reads back min > max -- unusable.
        let mut w = StreamingPmtilesWriter::new(Compression::Gzip).unwrap();
        w.set_layer_name("pts");
        w.add_tile(6, 30, 30, &[0x1a, 0x02, 0x08, 0x01]).unwrap();
        w.finalize(&b).unwrap();

        let out = dir.path().join("merged.pmtiles");
        let report = merge_bands(
            &[
                Band::parse(&format!("2-2:{}:agg", a.display())).unwrap(),
                Band::parse(&format!("6-6:{}:pts", b.display())).unwrap(),
            ],
            &out,
        )
        .unwrap();

        assert_eq!(
            report.bands_without_bounds.len(),
            1,
            "{:?}",
            report.bands_without_bounds
        );
        assert!(
            report.bands_without_bounds[0].contains("pts"),
            "{:?}",
            report.bands_without_bounds
        );

        // The union still reflects the one band that did carry bounds.
        let bytes = std::fs::read(&out).unwrap();
        let h = Header::from_bytes(&bytes).unwrap();
        assert!((h.min_lon + 10.0).abs() < 1e-6, "min_lon {}", h.min_lon);
        assert!((h.max_lon - 0.0).abs() < 1e-6, "max_lon {}", h.max_lon);
    }

    /// A corrupt `json_metadata_length` must not index the file slice unchecked
    /// and panic. A library function must not panic on untrusted input.
    #[test]
    fn corrupt_metadata_length_errors_instead_of_panicking() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("corrupt.pmtiles");
        write_band(
            &src,
            "agg",
            &[(3, 1, 1)],
            TileBounds::new(-1.0, -1.0, 1.0, 1.0),
            &[],
        );

        let mut bytes = std::fs::read(&src).unwrap();
        // json_metadata_length is the fourth u64 of the header: bytes 32..40.
        bytes[32..40].copy_from_slice(&100_000u64.to_le_bytes());
        std::fs::write(&src, &bytes).unwrap();

        let out = dir.path().join("merged.pmtiles");
        let err = merge_bands(
            &[Band::parse(&format!("3-3:{}:agg", src.display())).unwrap()],
            &out,
        )
        .unwrap_err();
        assert!(err.to_string().contains("past end of"), "{err}");
    }

    // ---- Hostile band archives (#417) --------------------------------------
    //
    // `merge_bands` takes archives straight from a caller — the third-party
    // input path #417 names — so the resource ceilings have to hold on the
    // pyramid reader, not just on `decode`.

    /// Append hand-built root and leaf directories to a valid band archive
    /// and repoint the header at them. Every other section stays where it
    /// was, so only the directory content is hostile.
    fn rewrite_directories(path: &Path, root: &[DirEntry], leaf: &[DirEntry]) {
        use crate::pmtiles_writer::encode_directory;

        let mut bytes = std::fs::read(path).unwrap();
        let mut header = Header::from_bytes(&bytes).unwrap();

        let leaf_enc =
            compression::compress(&encode_directory(leaf), header.internal_compression).unwrap();
        header.leaf_dirs_offset = bytes.len() as u64;
        header.leaf_dirs_length = leaf_enc.len() as u64;
        bytes.extend_from_slice(&leaf_enc);

        let root_enc =
            compression::compress(&encode_directory(root), header.internal_compression).unwrap();
        header.root_dir_offset = bytes.len() as u64;
        header.root_dir_length = root_enc.len() as u64;
        bytes.extend_from_slice(&root_enc);

        bytes[..127].copy_from_slice(&header.to_bytes());
        std::fs::write(path, &bytes).unwrap();
    }

    /// A z3 band archive whose sections are otherwise sound.
    fn hostile_band(dir: &tempfile::TempDir) -> PathBuf {
        let path = dir.path().join("band.pmtiles");
        write_band(
            &path,
            "agg",
            &[(3, 1, 1)],
            TileBounds::new(-1.0, -1.0, 1.0, 1.0),
            &[],
        );
        path
    }

    /// S1-1, the big-leaf half: a root full of pointers at *one* leaf body.
    /// Each pointer costs ~5 bytes on disk and yields a whole leaf's worth of
    /// entries, so a ~50 KB file could accumulate entries until the process
    /// died. The entry budget is spent before the entries are kept.
    #[test]
    fn hostile_leaf_flattening_is_capped_in_the_pyramid_reader() {
        let dir = tempfile::tempdir().unwrap();
        let path = hostile_band(&dir);

        // z3's whole address space is 85 tile ids, so 4 x 60 entries is
        // already past anything this archive could address.
        let leaf: Vec<DirEntry> = (0..60)
            .map(|i| DirEntry {
                tile_id: i + 1,
                offset: 0,
                length: 4,
                run_length: 1,
            })
            .collect();
        let leaf_len = compression::compress(
            &crate::pmtiles_writer::encode_directory(&leaf),
            Compression::Gzip,
        )
        .unwrap()
        .len() as u32;
        let root: Vec<DirEntry> = (0..4)
            .map(|_| DirEntry {
                tile_id: 0,
                offset: 0,
                length: leaf_len,
                run_length: 0,
            })
            .collect();
        rewrite_directories(&path, &root, &leaf);

        let err = match BandArchive::open(&path, "", &crate::diagnostics::Diagnostics::default()) {
            Ok(_) => panic!("a hostile directory must not open cleanly"),
            Err(e) => e.to_string(),
        };
        assert!(
            err.contains("directory entries") && err.contains("limit"),
            "expected an entry-budget error, got: {err}"
        );
    }

    /// S1-1, the many-leaves half: an *empty* leaf costs nothing against the
    /// entry budget but still costs a bounded decompression apiece, so the
    /// number of leaves visited is capped separately.
    #[test]
    fn hostile_leaf_count_is_capped_in_the_pyramid_reader() {
        let dir = tempfile::tempdir().unwrap();
        let path = hostile_band(&dir);

        let leaf: Vec<DirEntry> = Vec::new();
        let leaf_len = compression::compress(
            &crate::pmtiles_writer::encode_directory(&leaf),
            Compression::Gzip,
        )
        .unwrap()
        .len() as u32;
        let root: Vec<DirEntry> = (0..=MAX_LEAF_DIRECTORIES)
            .map(|_| DirEntry {
                tile_id: 0,
                offset: 0,
                length: leaf_len,
                run_length: 0,
            })
            .collect();
        rewrite_directories(&path, &root, &leaf);

        let err = match BandArchive::open(&path, "", &crate::diagnostics::Diagnostics::default()) {
            Ok(_) => panic!("a hostile directory must not open cleanly"),
            Err(e) => e.to_string(),
        };
        assert!(
            err.contains("leaf directories") && err.contains(&MAX_LEAF_DIRECTORIES.to_string()),
            "expected a leaf-count error, got: {err}"
        );
    }

    /// #403: the shared-zoom merge streams the bands' directories through a
    /// k-way merge and opts its writer into #506's ascending-id assertion, so
    /// a band whose directory goes backwards (here, a run that overlaps the
    /// next entry: 21, 22, 23, then 22 again) must be refused as an error —
    /// not reach the writer, where it would trip that `debug_assert!`.
    #[test]
    fn shared_zoom_merge_refuses_a_band_directory_out_of_id_order() {
        let dir = tempfile::tempdir().unwrap();
        let path = hostile_band(&dir);
        let length = ArchiveIndex::open(&path).unwrap().entries()[0].length;
        let z3_first = crate::pmtiles_writer::tile_id(3, 0, 0);
        let entry = |tile_id, run_length| DirEntry {
            tile_id,
            offset: 0,
            length,
            run_length,
        };
        rewrite_directories(&path, &[entry(z3_first, 3), entry(z3_first + 1, 1)], &[]);
        let other = dir.path().join("other.pmtiles");
        write_band(
            &other,
            "other",
            &[(3, 0, 0)],
            TileBounds::new(-1.0, -1.0, 1.0, 1.0),
            &[],
        );

        let bands = [
            Band::parse(&format!("3-3:{}:agg", path.display())).unwrap(),
            Band::parse(&format!("3-3:{}:other", other.display())).unwrap(),
        ];
        let err = merge_bands(&bands, &dir.path().join("out.pmtiles"))
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("ascending id order") && err.contains("band.pmtiles"),
            "expected an out-of-order directory error naming the band, got: {err}"
        );
    }

    /// A repeat right after its twin (a run ending at 22, then an entry at
    /// 22: ids 21, 22, 22) reaches the shared-zoom gather as two copies of
    /// one id from one band. That is a malformed directory, not two bands
    /// claiming a tile, and must be reported like the disjoint path reports
    /// it — not as "claimed twice (bands band.pmtiles and band.pmtiles)".
    #[test]
    fn shared_zoom_merge_reports_an_adjacent_repeat_as_out_of_order() {
        let dir = tempfile::tempdir().unwrap();
        let path = hostile_band(&dir);
        let length = ArchiveIndex::open(&path).unwrap().entries()[0].length;
        let z3_first = crate::pmtiles_writer::tile_id(3, 0, 0);
        let entry = |tile_id, run_length| DirEntry {
            tile_id,
            offset: 0,
            length,
            run_length,
        };
        rewrite_directories(&path, &[entry(z3_first, 2), entry(z3_first + 1, 1)], &[]);
        let other = dir.path().join("other.pmtiles");
        write_band(
            &other,
            "other",
            &[(3, 0, 0)],
            TileBounds::new(-1.0, -1.0, 1.0, 1.0),
            &[],
        );

        let bands = [
            Band::parse(&format!("3-3:{}:agg", path.display())).unwrap(),
            Band::parse(&format!("3-3:{}:other", other.display())).unwrap(),
        ];
        let err = merge_bands(&bands, &dir.path().join("out.pmtiles"))
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("ascending id order") && err.contains("band.pmtiles"),
            "expected an out-of-order directory error naming the band, got: {err}"
        );
        assert!(
            !err.contains("claimed twice"),
            "not a cross-band clash: {err}"
        );
    }

    /// A band's directory fails mid-walk (here an entry past the tile-data
    /// section, which only the merge's walk checks). The shared-zoom merge
    /// interleaves every band's directory, so an error that does not name
    /// its band leaves the user guessing which `--band` archive is corrupt.
    #[test]
    fn shared_zoom_merge_names_the_band_whose_directory_fails() {
        let dir = tempfile::tempdir().unwrap();
        let path = hostile_band(&dir);
        let header = Header::from_bytes(&std::fs::read(&path).unwrap()).unwrap();
        let root = [DirEntry {
            tile_id: crate::pmtiles_writer::tile_id(3, 1, 1),
            offset: header.tile_data_length, // one past the section's end
            length: 4,
            run_length: 1,
        }];
        rewrite_directories(&path, &root, &[]);
        let other = dir.path().join("other.pmtiles");
        write_band(
            &other,
            "other",
            &[(3, 0, 0)],
            TileBounds::new(-1.0, -1.0, 1.0, 1.0),
            &[],
        );

        let bands = [
            Band::parse(&format!("3-3:{}:other", other.display())).unwrap(),
            Band::parse(&format!("3-3:{}:agg", path.display())).unwrap(),
        ];
        let err = merge_bands(&bands, &dir.path().join("out.pmtiles"))
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("past end of") && err.contains("band.pmtiles"),
            "expected a past-end error naming the band, got: {err}"
        );
    }

    /// Replace `path`'s directories with a root pointing at `leaves`, in the
    /// order given. The root's own ids ascend (`root_ids`, one per leaf), as
    /// its delta encoding requires; what the leaves hold is up to the test.
    fn rewrite_with_leaves(path: &Path, root_ids: &[u64], leaves: &[Vec<DirEntry>]) {
        use crate::pmtiles_writer::encode_directory;

        let mut bytes = std::fs::read(path).unwrap();
        let mut header = Header::from_bytes(&bytes).unwrap();
        let mut leaf_section = Vec::new();
        let mut root = Vec::new();
        for (id, leaf) in root_ids.iter().zip(leaves) {
            let enc = compression::compress(&encode_directory(leaf), header.internal_compression)
                .unwrap();
            root.push(DirEntry {
                tile_id: *id,
                offset: leaf_section.len() as u64,
                length: enc.len() as u32,
                run_length: 0,
            });
            leaf_section.extend_from_slice(&enc);
        }
        header.leaf_dirs_offset = bytes.len() as u64;
        header.leaf_dirs_length = leaf_section.len() as u64;
        bytes.extend_from_slice(&leaf_section);
        let root_enc =
            compression::compress(&encode_directory(&root), header.internal_compression).unwrap();
        header.root_dir_offset = bytes.len() as u64;
        header.root_dir_length = root_enc.len() as u64;
        bytes.extend_from_slice(&root_enc);
        bytes[..127].copy_from_slice(&header.to_bytes());
        std::fs::write(path, &bytes).unwrap();
    }

    /// The disjoint-zoom path keeps no per-tile map: tile ids must ascend,
    /// which rules out a repeat as well. A run overlapping the next entry
    /// (21, 22, 23, then 22 again) is refused, naming the band.
    #[test]
    fn disjoint_merge_refuses_a_band_directory_repeating_an_id() {
        let dir = tempfile::tempdir().unwrap();
        let path = hostile_band(&dir);
        let length = ArchiveIndex::open(&path).unwrap().entries()[0].length;
        let z3_first = crate::pmtiles_writer::tile_id(3, 0, 0);
        let entry = |tile_id, run_length| DirEntry {
            tile_id,
            offset: 0,
            length,
            run_length,
        };
        rewrite_directories(&path, &[entry(z3_first, 3), entry(z3_first + 1, 1)], &[]);

        let bands = [Band::parse(&format!("3-3:{}:agg", path.display())).unwrap()];
        let err = merge_bands(&bands, &dir.path().join("out.pmtiles"))
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("ascending id order") && err.contains("band.pmtiles"),
            "expected an out-of-order directory error naming the band, got: {err}"
        );
    }

    /// No repeat at all, but the leaves resolve out of order (26, then 21):
    /// the writer would get descending adds, and #506's clustered check is
    /// on for this path too, so the merge must refuse the band instead.
    #[test]
    fn disjoint_merge_refuses_a_band_whose_leaves_go_backwards() {
        let dir = tempfile::tempdir().unwrap();
        let path = hostile_band(&dir);
        let length = ArchiveIndex::open(&path).unwrap().entries()[0].length;
        let z3_first = crate::pmtiles_writer::tile_id(3, 0, 0);
        let entry = |tile_id| DirEntry {
            tile_id,
            offset: 0,
            length,
            run_length: 1,
        };
        rewrite_with_leaves(
            &path,
            &[z3_first, z3_first + 1],
            &[vec![entry(z3_first + 5)], vec![entry(z3_first)]],
        );

        let bands = [Band::parse(&format!("3-3:{}:agg", path.display())).unwrap()];
        let err = merge_bands(&bands, &dir.path().join("out.pmtiles"))
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("ascending id order") && err.contains("band.pmtiles"),
            "expected an out-of-order directory error naming the band, got: {err}"
        );
    }

    /// An oversized run length through the pyramid reader: every expanded id
    /// becomes a writer directory entry in the merge, so one 0xFFFFFFFF run
    /// is tens of gigabytes. The error names the band it came from.
    #[test]
    fn hostile_run_length_is_capped_in_the_pyramid_reader() {
        let dir = tempfile::tempdir().unwrap();
        let path = hostile_band(&dir);
        let root = [DirEntry {
            tile_id: 0,
            offset: 0,
            length: 4,
            run_length: u32::MAX,
        }];
        rewrite_directories(&path, &root, &[]);

        // Opening is fine — run lengths are left intact until expansion —
        // and the merge is where the budget is spent.
        let out = dir.path().join("merged.pmtiles");
        let err = merge_bands(
            &[Band::parse(&format!("3-3:{}:agg", path.display())).unwrap()],
            &out,
        )
        .unwrap_err()
        .to_string();
        assert!(
            err.contains("run-length expansion") && err.contains("band.pmtiles"),
            "expected a run-length expansion error naming the band, got: {err}"
        );
    }

    /// A tile entry pointing outside the declared tile-data section would be
    /// handed to the MVT decoder as a tile; the file-bounds check alone would
    /// wave it through.
    #[test]
    fn tile_entry_outside_the_tile_data_section_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let path = hostile_band(&dir);
        let header = Header::from_bytes(&std::fs::read(&path).unwrap()).unwrap();
        let root = [DirEntry {
            tile_id: 0,
            offset: header.tile_data_length, // one past the section's end
            length: 4,
            run_length: 1,
        }];
        rewrite_directories(&path, &root, &[]);

        let out = dir.path().join("merged.pmtiles");
        let err = merge_bands(
            &[Band::parse(&format!("3-3:{}:agg", path.display())).unwrap()],
            &out,
        )
        .unwrap_err()
        .to_string();
        assert!(
            err.contains("past end of") && err.contains("band.pmtiles"),
            "{err}"
        );
    }

    /// #404: the single-pass path copied each band's tiles in *argument*
    /// order, so `--band 2-2:fine --band 0-1:coarse` wrote z2's tile data
    /// before z0's while the writer stamps the header `clustered` — which
    /// promises offsets monotonic in tile-id order. go-pmtiles `verify`
    /// reported "out-of-order entry in clustered archive". Same clustered walk
    /// as `merge_writes_shared_zoom_tiles_in_tile_id_order` (#392), on the
    /// disjoint-band path.
    #[test]
    fn merge_writes_disjoint_bands_in_tile_id_order_given_fine_first() {
        let dir = tempfile::tempdir().unwrap();
        let coarse = dir.path().join("coarse.pmtiles");
        let fine = dir.path().join("fine.pmtiles");
        // Every tile distinct, so nothing dedups and every offset is fresh.
        for (path, label, tiles) in [
            (
                &coarse,
                "coarse",
                vec![(0u8, 0u32, 0u32), (1, 0, 0), (1, 1, 1)],
            ),
            (&fine, "fine", vec![(2, 0, 0), (2, 3, 3), (2, 1, 2)]),
        ] {
            let mut w = StreamingPmtilesWriter::new(Compression::Gzip).unwrap();
            w.set_layer_name(label);
            w.set_bounds(&TileBounds::new(-1.0, -1.0, 1.0, 1.0));
            for &(z, x, y) in &tiles {
                w.add_tile(z, x, y, &layer_tile(&format!("{label}-{z}-{x}-{y}")))
                    .unwrap();
            }
            w.finalize(path).unwrap();
        }

        let out = dir.path().join("merged.pmtiles");
        // Fine band first: legal, and the zoom ranges are disjoint.
        let report = merge_bands(
            &[
                Band::parse(&format!("2-2:{}:fine", fine.display())).unwrap(),
                Band::parse(&format!("0-1:{}:coarse", coarse.display())).unwrap(),
            ],
            &out,
        )
        .unwrap();
        assert_eq!(report.total_tiles, 6);

        let bytes = std::fs::read(&out).unwrap();
        let h = Header::from_bytes(&bytes).unwrap();
        assert!(h.clustered, "the writer stamps every archive clustered");
        let root = compression::decompress(
            &bytes[h.root_dir_offset as usize..(h.root_dir_offset + h.root_dir_length) as usize],
            h.internal_compression,
        )
        .unwrap();
        let entries: Vec<(u64, u64, u32)> = decode_directory(&root)
            .unwrap()
            .iter()
            .filter(|e| e.run_length > 0)
            .map(|e| (e.tile_id, e.offset, e.length))
            .collect();
        assert_eq!(entries.len(), 6, "{entries:?}");
        assert!(
            offsets_are_clustered(
                entries
                    .iter()
                    .map(|&(_, offset, length)| (offset, u64::from(length)))
            ),
            "out-of-order entry in clustered archive: {entries:?}"
        );
    }

    /// #372: two bands of one layer each declare their own attributes.
    /// `vector_layers[].fields` is what a client introspects to discover a
    /// layer's attributes, so it must be the union across the layer's bands —
    /// taking the first non-empty one dropped every other band's fields.
    #[test]
    fn merged_layer_fields_are_the_union_across_bands() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.pmtiles");
        let b = dir.path().join("b.pmtiles");
        let bounds = TileBounds::new(-1.0, -1.0, 1.0, 1.0);
        write_band(&a, "cells", &[(0, 0, 0)], bounds, &[("a", "Number")]);
        write_band(&b, "cells", &[(1, 0, 0)], bounds, &[("b", "String")]);

        let out = dir.path().join("merged.pmtiles");
        merge_bands(
            &[
                Band::parse(&format!("0-0:{}:cells", a.display())).unwrap(),
                Band::parse(&format!("1-1:{}:cells", b.display())).unwrap(),
            ],
            &out,
        )
        .unwrap();

        let meta = read_metadata(&out);
        let v: Value = serde_json::from_str(&meta).unwrap();
        let layers = v["vector_layers"].as_array().unwrap();
        assert_eq!(layers.len(), 1, "{meta}");
        assert_eq!(layers[0]["fields"]["a"], json!("Number"), "{meta}");
        assert_eq!(
            layers[0]["fields"]["b"],
            json!("String"),
            "the second band's fields must survive: {meta}"
        );
    }

    /// A genuine schema disagreement between two bands of one layer keeps the
    /// first band's type (and warns); it must not drop the field or invent a
    /// union type.
    #[test]
    fn merged_layer_fields_keep_the_first_type_on_conflict() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.pmtiles");
        let b = dir.path().join("b.pmtiles");
        let bounds = TileBounds::new(-1.0, -1.0, 1.0, 1.0);
        write_band(&a, "cells", &[(0, 0, 0)], bounds, &[("n", "Number")]);
        write_band(&b, "cells", &[(1, 0, 0)], bounds, &[("n", "String")]);

        let out = dir.path().join("merged.pmtiles");
        merge_bands(
            &[
                Band::parse(&format!("0-0:{}:cells", a.display())).unwrap(),
                Band::parse(&format!("1-1:{}:cells", b.display())).unwrap(),
            ],
            &out,
        )
        .unwrap();

        let meta = read_metadata(&out);
        let v: Value = serde_json::from_str(&meta).unwrap();
        assert_eq!(
            v["vector_layers"][0]["fields"]["n"],
            json!("Number"),
            "{meta}"
        );
    }

    /// S2-4: an archive re-read on the disjoint merge path can carry several
    /// `vector_layers` entries (e.g. it is itself a previous pyramid's
    /// output). `parse_layers` must pick the entry whose `id` matches the
    /// band's own label, not blindly lift `vector_layers[0]` — that silently
    /// attached the wrong layer's fields whenever the matching entry was not
    /// first.
    #[test]
    fn parse_layers_selects_the_entry_matching_the_band_label() {
        let dir = tempfile::tempdir().unwrap();
        let archive = dir.path().join("multi.pmtiles");
        let mut w = StreamingPmtilesWriter::new(Compression::Gzip).unwrap();
        w.set_bounds(&TileBounds::new(-1.0, -1.0, 1.0, 1.0));
        w.set_vector_layers_json(
            json!([
                {"id": "alpha", "minzoom": 0, "maxzoom": 5, "fields": {"a": "Number"}},
                {"id": "beta", "minzoom": 0, "maxzoom": 5, "fields": {"b": "String"}},
            ])
            .to_string(),
        );
        w.add_tile(0, 0, 0, &[0x1a, 0x02, 0x08, 0x01]).unwrap();
        w.finalize(&archive).unwrap();

        // "beta" is not vector_layers[0]; naive [0]-lifting would have
        // attached "alpha"'s fields to a band labelled "beta".
        let opened = BandArchive::open(
            &archive,
            "beta",
            &crate::diagnostics::Diagnostics::default(),
        )
        .unwrap();
        assert_eq!(
            opened.fields,
            json!({"b": "String"}),
            "must select the entry whose id matches the band's label, not [0]"
        );

        let opened = BandArchive::open(
            &archive,
            "alpha",
            &crate::diagnostics::Diagnostics::default(),
        )
        .unwrap();
        assert_eq!(opened.fields, json!({"a": "Number"}));

        // No entry named "gamma": falls back to [0] rather than erroring —
        // the band's tiles are still usable even if its fields cannot be
        // identified for certain — and logs the mismatch (not asserted
        // here; log content isn't test-observable without a capturing
        // logger).
        let opened = BandArchive::open(
            &archive,
            "gamma",
            &crate::diagnostics::Diagnostics::default(),
        )
        .unwrap();
        assert_eq!(opened.fields, json!({"a": "Number"}), "falls back to [0]");
    }

    /// #405: since bands in different layers may share zooms (#392), an
    /// off-by-one range between two *unlabelled* bands silently turns one
    /// intended layer into two named after the files. Nothing errors — the
    /// split is legal, and stem-named layers are a real workflow — but the
    /// condition is worth naming out loud.
    #[test]
    fn implicit_layer_overlap_is_reported() {
        let parse = |specs: &[&str]| -> Vec<Band> {
            specs.iter().map(|s| Band::parse(s).unwrap()).collect()
        };

        // The typo: 0-5 and 5-13 share z5, and neither band was labelled.
        let bands = parse(&["0-5:coarse.parquet", "5-13:fine.parquet"]);
        assert_eq!(
            implicit_layer_overlaps(&bands),
            vec![("coarse".to_string(), "fine".to_string())],
            "an unlabelled overlap must be reported"
        );

        // Explicit labels: two layers over one range is the whole point of
        // tippecanoe's -L, so say nothing.
        let bands = parse(&["0-13:a.parquet:2024", "0-13:b.parquet:2025"]);
        assert!(
            implicit_layer_overlaps(&bands).is_empty(),
            "explicitly labelled bands are intentional"
        );

        // One band labelled, one not: the unlabelled one is still the one
        // that may be a typo, so the pair is still reported.
        let bands = parse(&["0-5:coarse.parquet", "5-13:fine.parquet:features"]);
        assert_eq!(
            implicit_layer_overlaps(&bands),
            vec![("coarse".to_string(), "features".to_string())],
            "one implicit label in the pair is enough to report"
        );

        // Adjacent, not overlapping: the ordinary pyramid.
        let bands = parse(&["0-4:coarse.parquet", "5-13:fine.parquet"]);
        assert!(implicit_layer_overlaps(&bands).is_empty(), "no shared zoom");
    }

    /// S2-1: the fully-legitimate documented multi-layer workflow (the `-L`
    /// shape from #385) is two bands over the *same* zoom range, or one
    /// nested inside the other, each named after its own file — deliberate
    /// stacking, not a typo. Only a *partial* overlap (neither range
    /// contains the other) is the shape an off-by-one range produces, so
    /// only that is reported. Both cases here are implicit on both sides
    /// (unlike the explicit-label case in `implicit_layer_overlap_is_reported`),
    /// so the suppression is entirely due to the zoom-range shape, not the
    /// labels.
    #[test]
    fn identical_and_nested_ranges_are_not_reported() {
        let parse = |specs: &[&str]| -> Vec<Band> {
            specs.iter().map(|s| Band::parse(s).unwrap()).collect()
        };

        // Identical ranges: the same zooms, two stem-derived layers.
        let bands = parse(&["0-13:coarse.parquet", "0-13:fine.parquet"]);
        assert!(
            implicit_layer_overlaps(&bands).is_empty(),
            "identical zoom ranges are deliberate stacking, not a typo"
        );

        // Strict containment: one band's range nested inside the other's.
        let bands = parse(&["0-13:coarse.parquet", "5-8:fine.parquet"]);
        assert!(
            implicit_layer_overlaps(&bands).is_empty(),
            "one range containing the other is deliberate stacking, not a typo"
        );

        // The control case: a genuine partial overlap (this is the same
        // 0-5/5-13 pair as above) still reports.
        let bands = parse(&["0-5:coarse.parquet", "5-13:fine.parquet"]);
        assert_eq!(
            implicit_layer_overlaps(&bands),
            vec![("coarse".to_string(), "fine".to_string())],
            "a partial, non-containment overlap is still reported"
        );
    }

    /// What the check reads instead of a flag on `Band`: whether the layer
    /// name is exactly what the input would have derived.
    #[test]
    fn a_stem_named_layer_reads_as_implicit() {
        let band = |spec: &str| Band::parse(spec).unwrap();
        assert!(layer_is_input_derived(&band("0-5:x.parquet")), "stem");
        assert!(
            !layer_is_input_derived(&band("0-5:x.parquet:agg")),
            "explicit label"
        );
        assert!(
            layer_is_input_derived(&band("0-5:/data/cells/*.parquet")),
            "a glob derives the directory name"
        );
    }

    /// #482: a band must be able to name a remote input. The `:` form is
    /// scheme-aware — after `LO-HI:`, a `scheme://` remainder splits a layer
    /// off its LAST colon only when what follows carries no `/`.
    #[test]
    fn band_spec_names_remote_inputs() {
        let ok = |spec: &str| Band::parse(spec).unwrap_or_else(|e| panic!("{spec:?}: {e}"));

        let b = ok("0-13:https://data.source.coop/a/b.parquet");
        assert_eq!(
            b.input,
            PathBuf::from("https://data.source.coop/a/b.parquet"),
            "no layer segment: the whole remainder is the input"
        );
        assert_eq!(b.layer, "b");

        let b = ok("0-13:https://x/y.parquet:fields");
        assert_eq!(b.input, PathBuf::from("https://x/y.parquet"));
        assert_eq!(b.layer, "fields");

        let b = ok("0-13:s3://bucket/key.parquet:2024");
        assert_eq!(b.input, PathBuf::from("s3://bucket/key.parquet"));
        assert_eq!(b.layer, "2024");

        let b = ok("0-13:gs://bucket/key.parquet");
        assert_eq!(b.input, PathBuf::from("gs://bucket/key.parquet"));
        assert_eq!(b.layer, "key");

        // The last colon is inside the URL path, and the segment after it has
        // a `/`, so it is not a layer.
        let b = ok("0-13:https://host/2024:06/cells.parquet");
        assert_eq!(
            b.input,
            PathBuf::from("https://host/2024:06/cells.parquet"),
            "a colon inside the URL path is not a layer separator"
        );
        assert_eq!(b.layer, "cells");

        // A port is part of the authority, not a layer.
        let b = ok("0-13:http://localhost:8080/cells.parquet");
        assert_eq!(
            b.input,
            PathBuf::from("http://localhost:8080/cells.parquet")
        );
        assert_eq!(b.layer, "cells");
    }

    /// #482: the `=` escape form, for inputs the `:` form cannot express.
    ///
    /// `LO-HI=INPUT[=LAYER]`: the range is split at the FIRST `=`, and a LAYER
    /// at the LAST `=` only when the segment after it is a bare layer token
    /// (no `/`, `\` or `:`). That keeps a Hive directory such as
    /// `admin:country_code=BR/part.parquet` whole.
    #[test]
    fn band_spec_equals_form_escapes_colons() {
        let ok = |spec: &str| Band::parse(spec).unwrap_or_else(|e| panic!("{spec:?}: {e}"));

        let b = ok("0-13=local:odd:path.parquet=layer");
        assert_eq!(b.input, PathBuf::from("local:odd:path.parquet"));
        assert_eq!(b.layer, "layer");

        let b = ok("0-13=admin:country_code=BR/part.parquet");
        assert_eq!(
            b.input,
            PathBuf::from("admin:country_code=BR/part.parquet"),
            "a Hive `=` inside the input keeps the input whole"
        );
        assert_eq!(b.layer, "part");

        // No `=` beyond the separator: the whole remainder is the input.
        let b = ok("0-9=/data/odd:dir/cells.parquet");
        assert_eq!(b.input, PathBuf::from("/data/odd:dir/cells.parquet"));
        assert_eq!(b.layer, "cells");

        // Remote inputs work in this form too.
        let b = ok("0-9=s3://bucket/a:b.parquet=agg");
        assert_eq!(b.input, PathBuf::from("s3://bucket/a:b.parquet"));
        assert_eq!(b.layer, "agg");

        // The form is chosen by whichever separator ends the zoom range, so a
        // `=` later in a `:` spec is just part of the input.
        let b = ok("0-9:/data/country_code=BR/part.parquet");
        assert_eq!(b.input, PathBuf::from("/data/country_code=BR/part.parquet"));

        // Whitespace is trimmed on both sides of the split, as in the `:` form.
        let b = ok("0-5= x.parquet = agg ");
        assert_eq!(b.input, PathBuf::from("x.parquet"));
        assert_eq!(b.layer, "agg");

        for bad in [
            "0-5=",           // empty input
            "0-5=x.parquet=", // empty layer
            "5-0=x.parquet",  // reversed range
            "0-31=x.parquet", // above the zoom ceiling
            "x=y.parquet",    // no range
        ] {
            assert!(Band::parse(bad).is_err(), "{bad:?} must be rejected");
        }
    }

    /// An ill-formed spec names both accepted forms, so the reader learns the
    /// escape hatch from the error rather than the manual.
    #[test]
    fn band_spec_error_shows_both_forms() {
        let err = Band::parse("0-5").unwrap_err().to_string();
        assert!(err.contains("LO-HI:[SYSTEM[@RES]:]INPUT[:LAYER]"), "{err}");
        assert!(err.contains("LO-HI=[SYSTEM[@RES]=]INPUT[=LAYER]"), "{err}");
    }

    /// Each refusal's variant, kind and message; the messages are the
    /// pre-typed (`String`) ones byte for byte.
    #[test]
    fn band_spec_errors_are_typed_usage_errors_with_the_old_messages() {
        use crate::error::{Classify, ErrorKind};
        type IsVariant = fn(&BandSpecError) -> bool;
        let cases: [(&str, IsVariant, &str); 9] = [
            (
                "0-5",
                |e| matches!(e, BandSpecError::NoZoomRange { .. }),
                "band \"0-5\": expected LO-HI:[SYSTEM[@RES]:]INPUT[:LAYER] or LO-HI=[SYSTEM[@RES]=]INPUT[=LAYER]",
            ),
            (
                "5:a.parquet",
                |e| matches!(e, BandSpecError::RangeNotLoHi { .. }),
                "band \"5:a.parquet\": zoom range must be LO-HI; every band spec must \
                 start with a LO-HI: (or LO-HI=) zoom range, e.g. \"0-5:5:a.parquet\"",
            ),
            (
                "x-5:a.parquet",
                |e| matches!(e, BandSpecError::BadMinZoom { zoom, .. } if zoom == "x"),
                "band \"x-5:a.parquet\": bad min zoom \"x\"",
            ),
            (
                "0-y:a.parquet",
                |e| matches!(e, BandSpecError::BadMaxZoom { zoom, .. } if zoom == "y"),
                "band \"0-y:a.parquet\": bad max zoom \"y\"",
            ),
            (
                "5-0:a.parquet",
                |e| matches!(e, BandSpecError::MinAboveMax { .. }),
                "band \"5-0:a.parquet\": min zoom above max zoom",
            ),
            (
                "0-40:a.parquet",
                |e| matches!(e, BandSpecError::MaxAboveCeiling { max_zoom: 40, .. }),
                "band \"0-40:a.parquet\": max zoom 40 is above the supported ceiling 30",
            ),
            (
                "0-5:a.parquet:",
                |e| matches!(e, BandSpecError::EmptyLayer { .. }),
                "band \"0-5:a.parquet:\": empty layer name",
            ),
            (
                "0-5:",
                |e| matches!(e, BandSpecError::EmptyInput { .. }),
                "band \"0-5:\": empty input path",
            ),
            (
                "0-5=/",
                |e| matches!(e, BandSpecError::NoLayer { sep: '=', .. }),
                "band \"0-5=/\": cannot derive a layer name from \"/\"; append =LAYER",
            ),
        ];
        for (spec, is_variant, message) in cases {
            let err = Band::parse(spec).expect_err(spec);
            assert!(is_variant(&err), "{spec:?}: {err:?}");
            assert_eq!(err.kind(), ErrorKind::Usage, "{spec:?}");
            assert_eq!(err.to_string(), message, "{spec:?}");
        }
    }

    /// #482: a remote input is a GeoParquet source, decided from the URL
    /// shape alone — no local read, which for a URL could only ever fail.
    #[test]
    fn remote_band_input_is_a_source_without_a_local_read() {
        for url in [
            "https://data.source.coop/a/b.parquet",
            "s3://bucket/key.parquet",
            "gs://bucket/key.parquet",
            "http://localhost:8080/cells.parquet",
        ] {
            assert_eq!(
                classify_band_input(Path::new(url)),
                BandSource::Source,
                "{url}"
            );
        }
    }

    /// A remote PMTiles archive cannot be a band: the merge reads directories
    /// and tile bytes out of a local file. Say so, instead of handing the URL
    /// to the parquet reader.
    #[test]
    fn remote_pmtiles_band_is_rejected_with_a_clear_message() {
        let msg = remote_archive_rejection(Path::new("https://host/tiles.pmtiles"))
            .expect("a remote .pmtiles band must be rejected");
        assert!(msg.contains("remote band must be GeoParquet"), "{msg}");
        assert!(msg.contains("stage"), "{msg}");

        assert!(
            remote_archive_rejection(Path::new("https://host/cells.parquet")).is_none(),
            "a remote GeoParquet band is fine"
        );
        assert!(
            remote_archive_rejection(Path::new("/local/tiles.pmtiles")).is_none(),
            "a local archive is the ordinary two-step form"
        );
    }

    // -------------------------------------------------------------------------
    // Publication metadata (name / description / attribution)
    // -------------------------------------------------------------------------

    use crate::pmtiles_writer::HEADER_BYTES;

    fn write_published_band(
        path: &Path,
        layer: &str,
        tiles: &[(u8, u32, u32)],
        meta: crate::TilesetMetadata,
    ) {
        write_published_payload(path, layer, tiles, &[0x1a, 0x02, 0x08, 0x01], meta);
    }

    fn write_published_payload(
        path: &Path,
        layer: &str,
        tiles: &[(u8, u32, u32)],
        payload: &[u8],
        meta: crate::TilesetMetadata,
    ) {
        let mut w = StreamingPmtilesWriter::new(Compression::Gzip).unwrap();
        w.set_layer_name(layer);
        w.set_bounds(&TileBounds::new(-1.0, -1.0, 1.0, 1.0));
        w.set_metadata(meta);
        for (z, x, y) in tiles {
            w.add_tile(*z, *x, *y, payload).unwrap();
        }
        w.finalize(path).unwrap();
    }

    fn publication(path: &Path) -> crate::TilesetMetadata {
        let meta: Value = serde_json::from_str(&read_metadata(path)).unwrap();
        let get = |k: &str| meta.get(k).map(|v| v.as_str().unwrap().to_string());
        crate::TilesetMetadata {
            name: get("name"),
            description: get("description"),
            attribution: get("attribution"),
        }
    }

    fn band(input: &Path, layer: &str, min_zoom: u8, max_zoom: u8) -> Band {
        Band {
            input: input.to_path_buf(),
            layer: layer.to_string(),
            min_zoom,
            max_zoom,
            cells: None,
            cell_resolution: None,
        }
    }

    fn meta() -> crate::TilesetMetadata {
        crate::TilesetMetadata::new()
    }

    #[test]
    fn oversized_band_metadata_fails_before_touching_output() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("oversized.pmtiles");
        write_published_band(&input, "parks", &[(3, 0, 0)], meta());
        let mut raw = std::fs::read(&input).unwrap();
        let mut header = Header::from_bytes(&raw).unwrap();
        header.json_metadata_length = MAX_INTERNAL_BYTES + 1;
        raw[..HEADER_BYTES].copy_from_slice(&header.to_bytes());
        std::fs::write(&input, raw).unwrap();

        let existing = dir.path().join("existing.pmtiles");
        std::fs::write(&existing, b"previous archive").unwrap();
        let absent = dir.path().join("absent.pmtiles");
        for output in [&existing, &absent] {
            let err = merge_bands(&[band(&input, "parks", 3, 3)], output).unwrap_err();
            let msg = err.to_string();
            assert!(
                matches!(
                    err,
                    PyramidError::Archive(Error::Archive(ArchiveError::MetadataTooLarge { .. }))
                ),
                "{msg}"
            );
            assert!(msg.contains("oversized.pmtiles"), "{msg}");
            assert!(
                msg.contains(&format!("metadata claims {} bytes", MAX_INTERNAL_BYTES + 1)),
                "{msg}"
            );
            assert!(
                msg.contains(&format!("{MAX_INTERNAL_BYTES}-byte ceiling")),
                "{msg}"
            );
        }
        assert_eq!(std::fs::read(&existing).unwrap(), b"previous archive");
        assert!(!absent.exists());
    }

    #[test]
    fn unparseable_band_metadata_keeps_tiles_and_explicit_publication() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("invalid-json.pmtiles");
        let out = dir.path().join("out.pmtiles");
        write_published_band(
            &input,
            "parks",
            &[(3, 0, 0)],
            meta().with_attribution("discarded"),
        );
        let mut raw = std::fs::read(&input).unwrap();
        let mut header = Header::from_bytes(&raw).unwrap();
        let gz = compression::compress(b"{", header.internal_compression).unwrap();
        header.json_metadata_offset = raw.len() as u64;
        header.json_metadata_length = gz.len() as u64;
        raw[..HEADER_BYTES].copy_from_slice(&header.to_bytes());
        raw.extend_from_slice(&gz);
        std::fs::write(&input, raw).unwrap();

        let expected = meta().with_name("Parks").with_attribution("NPS");
        let report = merge_bands_with_options(
            &[band(&input, "parks", 3, 3)],
            &out,
            &BandMergeOptions {
                metadata: expected.clone(),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(publication(&out), expected);
        assert_eq!(report.metadata, expected);
        // Reported, since the band may have been meant to carry a credit.
        assert_eq!(
            report.bands_without_metadata,
            vec![format!("parks ({})", input.display())]
        );
        let source = crate::archive_index::ArchiveIndex::open(&input).unwrap();
        let merged = crate::archive_index::ArchiveIndex::open(&out).unwrap();
        let source_tile = source.tiles().next().unwrap().unwrap();
        let merged_tile = merged.tiles().next().unwrap().unwrap();
        assert_eq!((merged_tile.z, merged_tile.x, merged_tile.y), (3, 0, 0));
        assert_eq!(merged.tiles().count(), 1);
        assert_eq!(
            merged.read_range(merged_tile.range).unwrap(),
            source.read_range(source_tile.range).unwrap()
        );
        assert_eq!(
            merged.metadata_json().unwrap()["vector_layers"][0]["fields"],
            json!({})
        );
    }

    #[test]
    fn disjoint_bands_inherit_publication_metadata_in_any_order() {
        let dir = tempfile::tempdir().unwrap();
        let (coarse, fine) = (dir.path().join("c.pmtiles"), dir.path().join("f.pmtiles"));
        write_published_band(
            &coarse,
            "parks",
            &[(0, 0, 0)],
            meta().with_name("Parks").with_attribution("USGS"),
        );
        write_published_band(
            &fine,
            "parks",
            &[(1, 0, 0)],
            meta().with_name("Parks").with_attribution("NPS"),
        );
        let want = meta().with_name("Parks").with_attribution("NPS | USGS");
        let bands = [band(&coarse, "parks", 0, 0), band(&fine, "parks", 1, 1)];
        let (a, b) = (dir.path().join("a.pmtiles"), dir.path().join("b.pmtiles"));
        merge_bands(&bands, &a).unwrap();
        merge_bands(&[bands[1].clone(), bands[0].clone()], &b).unwrap();
        assert_eq!(publication(&a), want);
        assert_eq!(publication(&b), want);
    }

    #[test]
    fn shared_zoom_bands_keep_publication_metadata_and_every_layer() {
        let dir = tempfile::tempdir().unwrap();
        let (roads, parks) = (dir.path().join("r.pmtiles"), dir.path().join("p.pmtiles"));
        write_published_payload(
            &roads,
            "roads",
            &[(1, 0, 0)],
            &layer_tile("roads"),
            meta().with_name("Roads").with_attribution("OSM"),
        );
        write_published_payload(
            &parks,
            "parks",
            &[(1, 0, 0)],
            &layer_tile("parks"),
            meta().with_attribution("NPS").with_description("Parks"),
        );
        let out = dir.path().join("out.pmtiles");
        merge_bands_with_options(
            &[band(&roads, "roads", 1, 1), band(&parks, "parks", 1, 1)],
            &out,
            &BandMergeOptions {
                metadata: meta().with_name("Base map"),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(
            publication(&out),
            meta()
                .with_name("Base map")
                .with_description("Parks")
                .with_attribution("NPS | OSM")
        );
        assert_eq!(merged_layer_names(&out, 1, 0, 0), vec!["roads", "parks"]);
    }

    /// A name the bands disagree on is left out, not an error: pyramids of
    /// tippecanoe archives, each named after its own file, must keep working.
    #[test]
    fn disagreeing_names_are_left_out_unless_overridden() {
        let dir = tempfile::tempdir().unwrap();
        let (east, west) = (dir.path().join("e.pmtiles"), dir.path().join("w.pmtiles"));
        write_published_band(
            &east,
            "regions",
            &[(0, 0, 0)],
            meta().with_name("East region").with_attribution("East"),
        );
        write_published_band(
            &west,
            "regions",
            &[(1, 0, 0)],
            meta().with_name("West region").with_attribution("West"),
        );
        let bands = [band(&east, "regions", 0, 0), band(&west, "regions", 1, 1)];
        let out = dir.path().join("out.pmtiles");
        let report = merge_bands(&bands, &out).unwrap();
        let want = meta().with_attribution("East | West");
        assert_eq!(publication(&out), want);
        assert_eq!(report.metadata, want);
        assert_eq!(report.metadata_conflicts, vec!["name"]);

        let options = BandMergeOptions {
            metadata: meta().with_name("Combined regions"),
            ..Default::default()
        };
        let report = merge_bands_with_options(&bands, &out, &options).unwrap();
        assert_eq!(
            publication(&out),
            meta()
                .with_name("Combined regions")
                .with_attribution("East | West")
        );
        assert!(report.metadata_conflicts.is_empty());
    }

    #[test]
    fn subrange_band_keeps_its_archive_attribution() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src.pmtiles");
        write_published_band(
            &src,
            "parks",
            &[(0, 0, 0), (1, 0, 0), (2, 0, 0)],
            meta().with_attribution("NPS"),
        );
        let out = dir.path().join("out.pmtiles");
        merge_bands(&[band(&src, "parks", 1, 2)], &out).unwrap();
        assert_eq!(publication(&out).attribution.as_deref(), Some("NPS"));
    }

    /// Order of the `build_pyramid` preflight: a never-written source band
    /// listed first would fail with "convert failed" if it were tiled before
    /// the archive bands' credits were checked.
    #[test]
    fn build_pyramid_checks_publication_metadata_before_tiling() {
        let dir = tempfile::tempdir().unwrap();
        let (east, west) = (dir.path().join("e.pmtiles"), dir.path().join("w.pmtiles"));
        // Each fits an archive alone; joined, they cannot.
        let half = MAX_INTERNAL_BYTES as usize / 2;
        write_published_band(
            &east,
            "e",
            &[(8, 0, 0)],
            meta().with_attribution("e".repeat(half)),
        );
        write_published_band(
            &west,
            "w",
            &[(9, 0, 0)],
            meta().with_attribution("w".repeat(half)),
        );
        let missing = dir.path().join("does-not-exist.parquet");
        let out = dir.path().join("out.pmtiles");
        let bands = [
            band(&missing, "fine", 6, 7),
            band(&east, "e", 8, 8),
            band(&west, "w", 9, 9),
        ];
        let err = build_pyramid(&bands, &out, &PyramidOptions::default())
            .unwrap_err()
            .to_string();
        assert!(err.contains("attribution"), "{err}");
        assert!(err.contains("w.pmtiles"), "names the band: {err}");
        assert!(!err.contains("convert failed"), "{err}");
        assert!(!out.exists());
    }

    #[test]
    fn build_pyramid_passes_on_archive_bands_and_refuses_export_metadata() {
        let dir = tempfile::tempdir().unwrap();
        let coarse = dir.path().join("coarse.parquet");
        write_cell_source(&coarse, 40, 0.6);
        let pre = dir.path().join("pre.pmtiles");
        write_published_band(
            &pre,
            "features",
            &[(3, 0, 0)],
            meta().with_name("Cells").with_attribution("Survey"),
        );
        let bands = [
            band(&coarse, "aggregate", 0, 2),
            band(&pre, "features", 3, 3),
        ];
        let opts = |export: crate::TilesetMetadata, last: crate::TilesetMetadata| PyramidOptions {
            work_dir: Some(dir.path().to_path_buf()),
            export: ExportOptions {
                metadata: export,
                ..PyramidOptions::default().export
            },
            metadata: last,
            ..Default::default()
        };
        // #779: `export.metadata` would be ignored (the output's metadata is
        // `PyramidOptions::metadata`), so setting it is refused up front
        // rather than silently dropped.
        let out = dir.path().join("plain.pmtiles");
        let err = build_pyramid(
            &bands,
            &out,
            &opts(meta().with_name("Grid").with_attribution("Census"), meta()),
        )
        .unwrap_err();
        assert!(
            matches!(
                err,
                PyramidError::Config(ConfigError::OptionIgnored {
                    option: "export.metadata",
                    ..
                })
            ),
            "{err:?}"
        );
        assert!(!out.exists());
        // A GeoParquet band passes nothing on; the archive band's values
        // pass through.
        let report = build_pyramid(&bands, &out, &opts(meta(), meta())).unwrap();
        let want = meta().with_name("Cells").with_attribution("Survey");
        assert_eq!(publication(&out), want);
        assert_eq!(report.metadata, want);
        assert!(report.metadata_conflicts.is_empty());
        // Final overrides apply per field.
        let out = dir.path().join("final.pmtiles");
        build_pyramid(
            &bands,
            &out,
            &opts(
                meta(),
                meta()
                    .with_description("All cells")
                    .with_attribution("Everyone"),
            ),
        )
        .unwrap();
        assert_eq!(
            publication(&out),
            meta()
                .with_name("Cells")
                .with_description("All cells")
                .with_attribution("Everyone")
        );
    }

    #[test]
    fn source_only_pyramid_writes_final_overrides() {
        let dir = tempfile::tempdir().unwrap();
        let coarse = dir.path().join("coarse.parquet");
        write_cell_source(&coarse, 40, 0.6);
        let out = dir.path().join("out.pmtiles");
        let last = meta().with_name("Cells").with_attribution("");
        build_pyramid(
            &[band(&coarse, "aggregate", 0, 2)],
            &out,
            &PyramidOptions {
                work_dir: Some(dir.path().to_path_buf()),
                metadata: last.clone(),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(publication(&out), last);
    }
}
