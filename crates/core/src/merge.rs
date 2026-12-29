//! Concatenate disjoint PMTiles archives into one, by blob copy.
//!
//! This is the second half of a sharded build (#498). Pass 1 tiles each shard
//! of the input independently and this merges the shard archives into the
//! archive that ships.
//!
//! A shard's tile ids are **disjoint** from every other shard's, but they are
//! *not* a contiguous slice of the archive's id space: #498 cuts shards by
//! pivot subtree, and two subtrees at different depths interleave on the
//! Hilbert curve — shard A's first and last id can straddle every id shard B
//! holds while the two sets share nothing. Anything that assumes contiguity
//! (an id-range overlap test, for one) rejects correct shard sets.
//!
//! Because the shards are disjoint, the merge is a copy: every tile is
//! written out exactly as it came in, still compressed, never decoded and
//! never re-encoded. What it has to get right is the bookkeeping around the
//! tiles — the directory ordering that makes the output genuinely clustered,
//! the header's bounds and zoom range, the `vector_layers` union — and the
//! check that the shards really were disjoint.
//!
//! **Disjointness is validated, not assumed — exactly, per tile id.** The
//! k-way heap merge (`archive_index::MergedTiles`, which the pyramid merge
//! shares) emits ids in ascending order, so two inputs claiming one tile show
//! up as two consecutive emissions of the same id (or, since inputs are
//! merged as runs, a run starting at or before the previous run's last id).
//! That is refused, naming
//! both archives. A mis-specified shard set — the same shard listed twice, a
//! shard from an earlier run, overlapping bounds in the pass-1 split — would
//! otherwise produce an archive whose tiles silently shadow each other, and
//! the failure would surface much later as missing geometry on a map. The
//! check costs one `u64` comparison per run and, unlike a range check, also
//! catches a duplicate id *within* one archive (a spec-illegal double
//! directory entry, which a per-archive range says nothing about) and
//! applies to a single-input merge.
//!
//! ## Memory
//!
//! The inputs are indexed, not read: [`ArchiveIndex`] holds each one's
//! header, directories and metadata, and tile bodies are read by offset as
//! they are copied. The real ceiling is the **writer's**, not the readers':
//! `StreamingPmtilesWriter` accumulates one entry (24 bytes) per written
//! run of identical consecutive tiles (an input's run-length-encoded ocean
//! fill stays one entry; it is never expanded per tile), plus one `HashMap<u64, (u64, u32)>` dedup-cache entry (20 bytes
//! of payload, ~32 with hashbrown's overhead) per distinct tile body — all
//! resident until `finalize`. A merge of 100M distinct tiles is therefore
//! several gigabytes of writer bookkeeping however small the inputs' indexes are. The
//! tile data itself never accumulates: it streams to the spool file in
//! [`MergeOptions::work_dir`].
//!
//! The per-zoom tile counts in [`MergeReport`] are the point of the report:
//! a sharded build's parity oracle is "merging N shards yields the same tiles
//! per zoom as tiling the whole input in one pass", and these are the numbers
//! that gets compared.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Instant;

use serde::Serialize;
use serde_json::Value;

use crate::archive_index::{ArchiveIndex, MergedTiles};
use crate::compression::Compression;
use crate::dedup::TileHasher;
use crate::path_roles::PathRoles;
use crate::pmtiles_metadata::{MetadataCollector, Resolved};
use crate::pmtiles_writer::{tile_id_to_zxy, StreamingPmtilesWriter, TileType, WriteError};
use crate::pyramid::{declared_zoom_range, layer_zoom_range, set_merged_layers, LayerMeta};
use crate::tile::TileBounds;
use crate::{Error, InvalidConfigError, Result, TilesetMetadata};

/// Knobs for [`merge_shards`].
#[derive(Debug, Clone, Default)]
pub struct MergeOptions {
    /// Directory for the writer's spool file, which holds the merged tile
    /// data until the archive is assembled. Defaults to the system temp
    /// directory — worth setting for a shard merge, where the spool is the
    /// size of the output and `/tmp` is often a small tmpfs.
    pub work_dir: Option<PathBuf>,
    /// The merged archive's `name`, `description` and `attribution`, each
    /// overriding what the inputs carry for that field (`Some("")`
    /// included). An unset field is inherited: one value the inputs agree
    /// on is kept, a name or description they disagree on is left out
    /// ([`MergeReport::metadata_conflicts`]), and every input's attribution
    /// credit is kept, joined with `" | "`.
    pub metadata: TilesetMetadata,
    /// Of the build whose jobs wrote the inputs, the first zoom it was asked
    /// for, and the last that a layer of a layered build has a level for. The
    /// layers declare them, as in an unsharded build, and an input without
    /// tiles is expected. `None` declares what the inputs with tiles do.
    pub build_zooms: Option<(u8, BTreeMap<String, u8>)>,
}

/// What a [`merge_shards`] run produced.
#[derive(Debug, Clone, Serialize)]
pub struct MergeReport {
    /// How many input archives were merged.
    pub inputs: usize,
    /// Tiles written, counting a deduplicated tile once per id it is
    /// addressed by (so this is the merged archive's directory entry count,
    /// expanded).
    pub tiles_total: u64,
    /// Tiles per zoom. The parity oracle for a sharded build: merging N
    /// shards must yield the same per-zoom counts as tiling the whole input
    /// in one pass.
    pub per_zoom_tile_counts: BTreeMap<u8, u64>,
    /// The union of [`MergeOptions::build_zooms`] and the tile-holding inputs'
    /// *declared* zoom ranges -- each
    /// input's header range widened by its own `vector_layers`
    /// minzoom/maxzoom -- not of the zooms that happened to hold tiles. An
    /// input with no usable `vector_layers` still contributes its header.
    /// The merged PMTiles header's own zoom range can be narrower: it is
    /// always the tiles actually copied, which `go-pmtiles
    /// verify` requires. The merged `vector_layers` advertises the union of
    /// the inputs' layer entries, which matches this whenever every input
    /// carries layer metadata.
    pub min_zoom: u8,
    pub max_zoom: u8,
    /// Distinct tile bodies actually written — `tiles_total` minus whatever
    /// the writer's dedup collapsed (shard boundaries duplicate nothing, but
    /// empty tiles across shards are identical).
    pub unique_tiles: u64,
    /// Bytes of tile data in the output.
    pub bytes_written: u64,
    /// Every input whose header carried no usable bounds, and which was
    /// therefore excluded from the merged archive's bounds. Non-empty means
    /// the output's extent describes only the inputs that did (#495's
    /// `bands_without_bounds`, for shards).
    pub inputs_without_bounds: Vec<String>,
    /// The publication metadata written to the merged archive: the
    /// [`MergeOptions::metadata`] overrides over what the inputs carry.
    pub metadata: TilesetMetadata,
    /// The publication fields (`"name"`, `"description"`) the inputs
    /// disagreed on, and which the merged archive therefore leaves out.
    pub metadata_conflicts: Vec<String>,
    /// Every input whose metadata is absent or does not decode as JSON. It
    /// passes on no name, description or attribution, so non-empty means
    /// the merged archive may be missing a credit an input was meant to
    /// carry (a truncated upload, say).
    pub inputs_without_metadata: Vec<String>,
    pub duration_secs: f64,
}

/// Merge `inputs` — PMTiles archives holding disjoint tile ids — into a
/// single archive at `output`.
///
/// Tiles are copied still-compressed; nothing is decoded. The output is
/// clustered by construction (tiles are written in ascending tile-id order),
/// its bounds are the union of the inputs' usable bounds, its `vector_layers`
/// the #492 union of theirs (whose minzoom/maxzoom is in turn the union of
/// what the inputs *declare*), and its PMTiles header's own zoom range the
/// tiles actually copied (#529, #522) -- `go-pmtiles verify` requires that,
/// even though it can be narrower than the declared range in `vector_layers`.
///
/// Errors if the inputs disagree on tile type or compression, or if any tile
/// id is claimed twice — by two inputs or by one input's own directory. See
/// the module docs for why that check is per tile id rather than per id
/// range.
///
/// # Errors
///
/// Returns an error if `inputs` is empty, if an input cannot be opened or read,
/// if the inputs disagree on tile type or compression, if a tile id is claimed
/// twice, or if writing the output fails.
///
/// # Panics
///
/// Panics only on an internal invariant violation in `MergedTiles` (a heap
/// entry with no pending tile), which is a bug.
pub fn merge_shards(
    inputs: &[PathBuf],
    output: &Path,
    options: &MergeOptions,
) -> Result<MergeReport> {
    let started = Instant::now();
    if inputs.is_empty() {
        return Err(InvalidConfigError::MergeNoInputs.into());
    }
    PathRoles::default()
        .reads("INPUT", inputs)
        .archive("OUTPUT", output)
        .check()?;
    // #452: the archive is created only at finalize, after every tile.
    crate::atomic_output::check_writable(output)?;

    // Header + directories + metadata for every input. Even a hundred
    // multi-gigabyte shards cost megabytes here, which is the whole reason
    // `ArchiveIndex` exists.
    let indexes: Vec<ArchiveIndex> = inputs
        .iter()
        .map(|p| ArchiveIndex::open(p))
        .collect::<Result<_>>()?;

    // Tile type (MVT or MLT) and compression are validated AND adopted,
    // since the merged header has to declare whatever the copied bodies
    // actually are.
    let (tile_type, tile_compression) = check_inputs_agree(&indexes)?;

    // Computed once and reused: the same "did this input contribute anything"
    // question decides the zoom union AND which layer declarations are folded
    // in (see `read_input_metadata`).
    //
    // An input holding NO tiles is excluded, the same way a bounds-less one
    // is excluded from the bounds union. The writer stamps z0..z0 into an
    // empty archive's header — a sentinel, not a declaration — and folding
    // that in drags the merged minimum to z0, so the output claims zooms the
    // build never produced on the word of a shard that contributed nothing.
    let mut has_tiles: Vec<bool> = Vec::with_capacity(indexes.len());
    for idx in &indexes {
        let tiles = idx.tile_id_range().map_err(|e| at(idx, e))?.is_some();
        has_tiles.push(tiles);
        if !tiles && options.build_zooms.is_none() {
            log::warn!(
                "{}: holds no tiles; it is excluded from the merged archive's zoom range and \
                 layer declarations (an empty archive's header reads as the writer's z0..z0 \
                 sentinel)",
                crate::input::redact_path(idx.path())
            );
        }
    }

    // Layers, zoom range and publication metadata come from one pass over the
    // inputs, each metadata document parsed, folded in and dropped before the
    // next is read: peak memory is one input's metadata, not all of them.
    // Resolved before any tile is copied, so credits that cannot fit an
    // archive's metadata on their own fail in milliseconds rather than after
    // the whole copy. (The finished metadata, `vector_layers` included, is
    // checked again when the archive is assembled.)
    let InputMetadata {
        mut layers,
        mut declared,
        publication,
        without_metadata: inputs_without_metadata,
        uncounted,
    } = read_input_metadata(&indexes, &has_tiles, &options.metadata)?;
    // A build that draws nothing declares z0..z0, sharded or not.
    let build_zooms = options.build_zooms.as_ref();
    if let Some((min, last)) = build_zooms.filter(|_| has_tiles.contains(&true)) {
        for layer in &mut layers {
            let max = last.get(&layer.id).copied().unwrap_or(0);
            layer.minzoom = layer.minzoom.min(*min);
            layer.maxzoom = layer.maxzoom.max(max);
            declared = declared.map(|(a, b)| (a.min(*min), b.max(max)));
        }
    }

    let mut writer = match &options.work_dir {
        Some(dir) => StreamingPmtilesWriter::with_temp_dir(tile_compression, dir.clone()),
        None => StreamingPmtilesWriter::new(tile_compression),
    }
    .map_err(|e| WriteError::io("create streaming writer", e))?;
    writer.set_metadata(publication.metadata.clone());
    writer.set_tile_type(tile_type);
    // The k-way heap emits ids in ascending order, so the merge is clustered
    // by construction; #506's hook turns that doc claim into a checked
    // contract (debug assertion per add, release warn at finalize).
    writer.set_expect_clustered(true);

    let mut inputs_without_bounds = Vec::new();
    let mut union: Option<TileBounds> = None;
    for (idx, tiles) in indexes.iter().zip(&has_tiles) {
        match idx.bounds() {
            Some(b) => match union.as_mut() {
                Some(u) => u.expand(&b),
                None => union = Some(b),
            },
            // Named, not just counted: "one input had no bounds" is useless
            // when a merge takes a hundred shards and the output's extent is
            // visibly wrong.
            None => {
                let label = crate::input::redact_path(idx.path());
                if *tiles || options.build_zooms.is_none() {
                    log::warn!(
                        "{label}: header carries no usable bounds; it is excluded from the \
                         merged archive's bounds"
                    );
                }
                inputs_without_bounds.push(label);
            }
        }
    }
    match union {
        Some(b) => writer.set_bounds(&b),
        None => log::warn!(
            "no input archive carried usable bounds; the merged archive's bounds are left unset"
        ),
    }

    // Sorted by id, not left in argument order: `vector_layers_json` keeps
    // first-seen order, so `merge a.pmtiles b.pmtiles` and `merge b a` would
    // otherwise produce byte-different archives whenever the inputs declare
    // more than one distinct layer between them. (With a single shared layer
    // — the normal shard case — order was already immaterial.)
    layers.sort_by(|a, b| a.id.cmp(&b.id));

    // The union of what the inputs *declare*, not of the zooms that happened
    // to hold tiles: a shard covering a sliver of the world legitimately has
    // no tile at the build's deepest zoom, and deriving the merged maximum
    // from the deepest tile actually copied would narrow the range every
    // such shard set declares. Each input that holds tiles contributes its
    // header range widened by its own `vector_layers` -- so an input with no or
    // unusable metadata still counts. Every input empty: z0..z0, the
    // writer's own empty-archive answer.
    let (min_zoom, max_zoom) = declared.unwrap_or((0, 0));
    // The merged `vector_layers` carries the inputs' declared layer ranges
    // through `LayerMeta`; `set_vector_layers_json` takes precedence over the
    // writer's own declared range, and the merged header is always the tiles
    // actually copied (#529, #522).
    if let Some(first) = layers.first().map(|l| l.id.clone()) {
        // Only the metadata's `name`; `vector_layers` below is authoritative
        // for what a client actually reads.
        writer.set_layer_name(&first);
        set_merged_layers(
            &mut writer,
            layers,
            uncounted,
            Some(&Default::default()),
            &crate::diagnostics::Diagnostics::default(),
        );
    }

    let mut per_zoom_tile_counts: BTreeMap<u8, u64> = BTreeMap::new();
    let mut tiles_total = 0u64;

    // k-way merge by tile id ([`MergedTiles`], shared with the pyramid's
    // shared-zoom merge): ids come out globally ascending, which is exactly
    // what makes the output clustered, and inputs whose id ranges interleave
    // (#498's pivot-subtree shards) are handled without special cases. It is
    // also where disjointness is checked — see `last_written`.
    //
    // Merged as runs, not tiles: an input's run-length-encoded fill (a land
    // shard's ocean at z13-z14 is hundreds of millions of tiles) is copied as
    // one body read and one writer entry per directory entry, so the merge
    // is O(directory entries) in time and memory. Expanding it per tile is
    // what tripped `ArchiveIndex::tiles`' 2^26-tile expansion cap on valid
    // planet shards.
    let merged = MergedTiles::new(indexes.iter().map(ArchiveIndex::runs).collect());

    // The last id written and which input wrote it. Runs arrive in ascending
    // first-id order, so an overlap is adjacent: a run starting at or before
    // the previous run's last id shares that start id with it. This is the
    // whole disjointness check.
    let mut last_written: Option<(u64, usize)> = None;

    for (i, run) in merged {
        let t = run.map_err(|e| at(&indexes[i], e))?;
        if let Some((prev_last, prev_src)) = last_written {
            if t.id <= prev_last {
                return Err(duplicate_tile_id(&indexes[prev_src], &indexes[i], t.id));
            }
        }
        last_written = Some((t.id + u64::from(t.len) - 1, i));
        let data = indexes[i].read_range(t.range.clone())?;
        // Hash the COMPRESSED bytes, matching the pyramid merge: nothing is
        // decompressed here, so the uncompressed hash the writer's own path
        // keys on is unavailable. Conservative in the right direction —
        // identical compressed bytes are certainly identical tiles, so this
        // can miss a duplicate (two shards written with different gzip
        // settings) but never invents one. The shards are untrusted input, and
        // xxh3-64 collisions can be built on purpose, so the writer treats a
        // hash hit as a candidate and compares the bytes before it aliases
        // this tile to a stored body (#531).
        let hash = TileHasher::hash(&data);
        writer
            .add_run_precompressed(
                crate::tile::TileCoord {
                    z: t.z,
                    x: t.x,
                    y: t.y,
                },
                t.len,
                hash,
                &data,
                data.len(),
                0,
            )
            .map_err(|e| WriteError::io("add tile", e))?;
        *per_zoom_tile_counts.entry(t.z).or_insert(0) += u64::from(t.len);
        tiles_total += u64::from(t.len);
    }

    let stats = writer.finalize(output).map_err(|e| Error::at(output, e))?;

    log::info!(
        "[merge] {} input(s) → {}: {tiles_total} tile(s), z{min_zoom}-z{max_zoom}",
        inputs.len(),
        crate::input::redact_path(output)
    );

    Ok(MergeReport {
        inputs: inputs.len(),
        tiles_total,
        per_zoom_tile_counts,
        min_zoom,
        max_zoom,
        unique_tiles: stats.unique_tiles,
        bytes_written: stats.bytes_written,
        inputs_without_bounds,
        metadata: publication.metadata,
        metadata_conflicts: publication.conflicts,
        inputs_without_metadata,
        duration_secs: started.elapsed().as_secs_f64(),
    })
}

/// Prefix an error with the archive it came from.
fn at(idx: &ArchiveIndex, e: Error) -> Error {
    Error::at(idx.path(), e)
}

/// Every input must agree on tile type and tile compression, since the merge
/// copies bodies verbatim under one header that declares both for all of
/// them. Mirrors the pyramid's up-front checks; the mismatch names both
/// archives, because "these disagree" is unactionable without knowing which.
fn check_inputs_agree(indexes: &[ArchiveIndex]) -> Result<(TileType, Compression)> {
    // #803: a variable-depth archive's missing tiles mean "draw the stored
    // ancestor"; merged with another archive's tiles there, they would not.
    if let Some(idx) = indexes.iter().find(|idx| idx.is_variable_depth()) {
        return Err(InvalidConfigError::VariableDepthArchive {
            path: idx.path().to_path_buf(),
            operation: "merge",
        }
        .into());
    }
    let first = &indexes[0];
    let (tile_type, compression) = (first.header().tile_type, first.header().tile_compression);
    for idx in &indexes[1..] {
        if idx.header().tile_type != tile_type {
            return Err(InvalidConfigError::MergeTileTypeMismatch {
                first: first.path().to_path_buf(),
                first_type: tile_type,
                other: idx.path().to_path_buf(),
                other_type: idx.header().tile_type,
            }
            .into());
        }
        if idx.header().tile_compression != compression {
            return Err(InvalidConfigError::MergeCompressionMismatch {
                first: first.path().to_path_buf(),
                first_compression: compression,
                other: idx.path().to_path_buf(),
                other_compression: idx.header().tile_compression,
            }
            .into());
        }
    }
    // Concatenating disjoint tile sets is only defined for vector tiles.
    if !matches!(tile_type, TileType::Mvt | TileType::Mlt) {
        return Err(InvalidConfigError::MergeNotMvt {
            path: first.path().to_path_buf(),
            tile_type,
        }
        .into());
    }
    Ok((tile_type, compression))
}

/// The error for a tile id claimed twice, naming both sides.
///
/// "some inputs overlap" is unactionable across a hundred shards, so both
/// archives are named — the same archive twice when one input's own directory
/// addresses an id more than once, which is spec-illegal and which a
/// per-archive range check cannot see at all.
fn duplicate_tile_id(first: &ArchiveIndex, second: &ArchiveIndex, id: u64) -> Error {
    let zxy = tile_id_to_zxy(id)
        .map(|(z, x, y)| format!("z{z}/{x}/{y}"))
        .unwrap_or_else(|_| "?".to_string());
    InvalidConfigError::MergeOverlap {
        first: first.path().to_path_buf(),
        second: second.path().to_path_buf(),
        tile_id: id,
        zxy,
    }
    .into()
}

/// What [`read_input_metadata`] folds out of the inputs' metadata.
struct InputMetadata {
    layers: Vec<LayerMeta>,
    declared: Option<(u8, u8)>,
    publication: Resolved,
    /// Inputs whose metadata is absent or not valid JSON.
    without_metadata: Vec<String>,
    /// Tile-holding inputs that declare no layer: their features are in no
    /// layer's count, so the merge writes no `tilestats`.
    uncounted: usize,
}

/// Every `vector_layers` entry every input declares, in input order (the
/// caller sorts), the union of every tile-holding input's declared zoom
/// range (header widened by its layers, see [`declared_zoom_range`]; `None`
/// when no input holds a tile), and the merged archive's publication
/// metadata: `overrides`, field by field, over what every input carries (see
/// [`MetadataCollector`]).
///
/// Each input's metadata is parsed, folded into all three results and
/// dropped before the next is read, so ignored fields and repeated credits
/// never accumulate.
///
/// Unparseable or absent metadata is not fatal — the tiles are still
/// copyable, they just describe no fields — but it is worth a warning, since
/// a merged archive that declares no layers renders as nothing in most
/// clients. Such an input still contributes its header range to the
/// declared union.
///
/// `has_tiles[i]` says whether input `i` contributed any tile; a tile-less
/// one declares no layers or zooms (#498). An empty shard's header and
/// metadata carry the writer's z0..z0 sentinel, and folding that in drags the
/// merged minzoom to z0 — the layer then claims zooms the build never
/// produced, on the word of a job that produced nothing. Its publication
/// values do count, though: an empty shard was exported with the same values
/// as its siblings, and a merge of nothing but empty shards should still
/// carry them, and declare their layers.
fn read_input_metadata(
    indexes: &[ArchiveIndex],
    has_tiles: &[bool],
    overrides: &TilesetMetadata,
) -> Result<InputMetadata> {
    let mut collector = MetadataCollector::new(overrides);
    let mut layers = Vec::new();
    let mut declared: Option<(u8, u8)> = None;
    let mut without_metadata = Vec::new();
    let mut uncounted = 0;
    let any_tiles = has_tiles.contains(&true);
    for (idx, &tiles) in indexes.iter().zip(has_tiles) {
        let meta = idx.metadata_json();
        let label = crate::input::redact_path(idx.path());
        match &meta {
            Some(root) => collector
                .add_json(&label, root)
                .map_err(|message| InvalidConfigError::MetadataTooLarge { message })?,
            None => {
                // `input_layers` warns about a tile-holding one.
                if !tiles {
                    log::warn!(
                        "{label}: metadata is absent or not valid JSON; no name, description \
                         or attribution is inherited from it"
                    );
                }
                without_metadata.push(label);
            }
        }
        if tiles || !any_tiles {
            let (found, zooms) = input_layers(idx, meta.as_ref());
            uncounted += usize::from(found.is_empty());
            layers.extend(found);
            declared = Some(match declared {
                Some((a, b)) => (a.min(zooms.0), b.max(zooms.1)),
                None => zooms,
            });
        }
    }
    let publication = collector
        .resolve()
        .map_err(|message| InvalidConfigError::MetadataTooLarge { message })?;
    collector.log_resolution();
    Ok(InputMetadata {
        layers,
        declared,
        publication,
        without_metadata,
        uncounted,
    })
}

/// The layers one tile-holding input declares and its declared zoom range.
fn input_layers(idx: &ArchiveIndex, meta: Option<&Value>) -> (Vec<LayerMeta>, (u8, u8)) {
    let header = (idx.header().min_zoom, idx.header().max_zoom);
    let mut layers = Vec::new();
    let mut input_zooms: Vec<(u8, u8)> = Vec::new();
    match meta {
        None => log::warn!(
            "{}: metadata is absent or not valid JSON; its layers are not declared in the \
             merged archive, and no name, description or attribution is inherited from it",
            crate::input::redact_path(idx.path())
        ),
        Some(meta) => match meta.get("vector_layers").and_then(Value::as_array) {
            None => log::warn!(
                "{}: metadata declares no vector_layers; its layers are not declared in the \
                 merged archive",
                crate::input::redact_path(idx.path())
            ),
            Some(arr) => {
                for l in arr {
                    let Some(id) = l.get("id").and_then(Value::as_str) else {
                        continue;
                    };
                    let (minzoom, maxzoom) = layer_zoom_range(
                        l,
                        header,
                        idx.path(),
                        &crate::diagnostics::Diagnostics::default(),
                    );
                    input_zooms.push((minzoom, maxzoom));
                    layers.push(LayerMeta {
                        id: id.to_string(),
                        minzoom,
                        maxzoom,
                        fields: l
                            .get("fields")
                            .filter(|f| f.is_object())
                            .cloned()
                            .unwrap_or_else(|| Value::Object(Default::default())),
                        feature_count: crate::pyramid::tilestats_count(meta, id),
                    });
                }
            }
        },
    }
    (layers, declared_zoom_range(header, true, input_zooms))
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use serde_json::json;

    use super::*;
    use crate::pmtiles_writer::{verify_clustered, Header};

    /// A shard-like archive: one layer, one zoom band, the given tiles.
    fn write_shard(
        path: &Path,
        layer: &str,
        tiles: &[(u8, u32, u32)],
        bounds: TileBounds,
        fields: &[(&str, &str)],
    ) {
        write_shard_with(path, layer, tiles, Some(bounds), fields, Compression::Gzip);
    }

    fn write_shard_with(
        path: &Path,
        layer: &str,
        tiles: &[(u8, u32, u32)],
        bounds: Option<TileBounds>,
        fields: &[(&str, &str)],
        compression: Compression,
    ) {
        let mut w = StreamingPmtilesWriter::new(compression).unwrap();
        w.set_layer_name(layer);
        if let Some(b) = bounds {
            w.set_bounds(&b);
        }
        if !fields.is_empty() {
            w.set_fields(
                fields
                    .iter()
                    .map(|&(k, v)| (k.to_string(), v.to_string()))
                    .collect::<HashMap<String, String>>(),
            );
        }
        for (i, (z, x, y)) in tiles.iter().enumerate() {
            // Distinct per tile so dedup cannot hide a mixed-up copy.
            w.add_tile(*z, *x, *y, &[0x1a, 0x02, 0x08, i as u8])
                .unwrap();
        }
        w.finalize(path).unwrap();
    }

    /// Every (z, x, y) → tile bytes an archive holds, read the slow way.
    fn tiles_of(path: &Path) -> BTreeMap<(u8, u32, u32), Vec<u8>> {
        let idx = ArchiveIndex::open(path).unwrap();
        idx.tiles()
            .map(|t| {
                let t = t.unwrap();
                ((t.z, t.x, t.y), idx.read_range(t.range).unwrap())
            })
            .collect()
    }

    fn header_of(path: &Path) -> Header {
        Header::from_bytes(&std::fs::read(path).unwrap()).unwrap()
    }

    fn metadata_of(path: &Path) -> Value {
        ArchiveIndex::open(path).unwrap().metadata_json().unwrap()
    }

    /// The merge's contract: every input tile is present, byte for byte, and
    /// the output is genuinely clustered — not merely stamped so. Clustered
    /// is what lets a client stream the archive in directory order, and it is
    /// the property a naive "append each archive in argument order" merge
    /// breaks the moment the arguments are not in tile-id order.
    #[test]
    fn merge_shards_output_is_clustered_and_complete() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.pmtiles");
        let b = dir.path().join("b.pmtiles");
        let c = dir.path().join("c.pmtiles");
        // Deliberately not in id order, and z6 before z5 across shards: the
        // merge must reorder, not concatenate.
        write_shard(
            &b,
            "l",
            &[(6, 40, 40), (6, 41, 41)],
            TileBounds::new(0.0, 0.0, 1.0, 1.0),
            &[],
        );
        write_shard(
            &a,
            "l",
            &[(6, 0, 0), (6, 1, 1)],
            TileBounds::new(-2.0, -2.0, -1.0, -1.0),
            &[],
        );
        write_shard(
            &c,
            "l",
            &[(6, 60, 60)],
            TileBounds::new(2.0, 2.0, 3.0, 3.0),
            &[],
        );

        let out = dir.path().join("merged.pmtiles");
        let report = merge_shards(
            &[b.clone(), a.clone(), c.clone()],
            &out,
            &MergeOptions::default(),
        )
        .unwrap();

        assert!(
            verify_clustered(&out).unwrap(),
            "the merged archive must be genuinely clustered"
        );
        assert!(header_of(&out).clustered, "and stamped so");

        let mut expected = BTreeMap::new();
        for shard in [&a, &b, &c] {
            expected.extend(tiles_of(shard));
        }
        assert_eq!(tiles_of(&out), expected);

        assert_eq!(report.tiles_total, 5);
        assert_eq!(report.inputs, 3);
        assert_eq!(report.per_zoom_tile_counts, BTreeMap::from([(6u8, 5u64)]));
        assert!(report.inputs_without_bounds.is_empty());
    }

    /// A sharded build's `tilestats` must survive the merge (#859): each
    /// layer's count is the sum over the shards, as one machine would write.
    /// An input without a count leaves no `tilestats`, not an undercount.
    #[test]
    fn merge_shards_sums_the_inputs_tilestats() {
        let dir = tempfile::tempdir().unwrap();
        let shard = |name: &str, tile: (u8, u32, u32), count: Option<u64>| {
            let path = dir.path().join(name);
            let mut w = StreamingPmtilesWriter::new(Compression::Gzip).unwrap();
            w.set_layer_name("l");
            w.set_bounds(&TileBounds::new(0.0, 0.0, 1.0, 1.0));
            if let Some(n) = count {
                w.set_layer_stats(vec![("l".to_string(), n, 0)]);
            }
            w.add_tile(tile.0, tile.1, tile.2, &[0x1a, 0x02, 0x08, tile.1 as u8])
                .unwrap();
            w.finalize(&path).unwrap();
            path
        };
        let a = shard("a.pmtiles", (6, 0, 0), Some(7));
        let b = shard("b.pmtiles", (6, 1, 1), Some(5));
        let out = dir.path().join("merged.pmtiles");
        merge_shards(&[a.clone(), b], &out, &MergeOptions::default()).unwrap();
        let stats = &metadata_of(&out)["tilestats"];
        assert_eq!(stats["layers"][0]["layer"], "l", "{stats}");
        assert_eq!(stats["layers"][0]["count"], 12, "{stats}");

        let c = shard("c.pmtiles", (6, 2, 2), None);
        let out = dir.path().join("partial.pmtiles");
        merge_shards(&[a, c], &out, &MergeOptions::default()).unwrap();
        assert!(metadata_of(&out).get("tilestats").is_none());
    }

    /// The check that exists so a mis-cut shard set fails rather than
    /// producing an archive with silently shadowed tiles. The message has to
    /// name BOTH archives: "some inputs overlap" is unactionable across a
    /// hundred shards.
    ///
    /// The collision is a genuinely shared tile id, not merely overlapping id
    /// *ranges* — see `merge_shards_accepts_disjoint_inputs_with_interleaved_ranges`
    /// for why the range shape is legal.
    #[test]
    fn merge_shards_rejects_overlapping_tile_ids() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("east.pmtiles");
        let b = dir.path().join("west.pmtiles");
        let bounds = TileBounds::new(-1.0, -1.0, 1.0, 1.0);
        write_shard(&a, "l", &[(6, 0, 0), (6, 10, 10)], bounds, &[]);
        // Holds one of a's tiles.
        write_shard(&b, "l", &[(6, 10, 10), (6, 20, 20)], bounds, &[]);

        let out = dir.path().join("merged.pmtiles");
        let err = merge_shards(&[a.clone(), b.clone()], &out, &MergeOptions::default())
            .unwrap_err()
            .to_string();
        assert!(err.contains("east.pmtiles"), "{err}");
        assert!(err.contains("west.pmtiles"), "{err}");
        assert!(err.contains("overlapping tile ids"), "{err}");
        assert!(!out.exists(), "a rejected merge must write nothing");
    }

    /// The same shard listed twice — the commonest way to mis-specify a shard
    /// set — is exactly an overlap, and must be caught by the same check.
    #[test]
    fn merge_shards_rejects_the_same_input_twice() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.pmtiles");
        write_shard(
            &a,
            "l",
            &[(6, 0, 0)],
            TileBounds::new(-1.0, -1.0, 1.0, 1.0),
            &[],
        );

        let out = dir.path().join("merged.pmtiles");
        let err = merge_shards(&[a.clone(), a.clone()], &out, &MergeOptions::default())
            .unwrap_err()
            .to_string();
        assert!(err.contains("overlapping tile ids"), "{err}");
    }

    /// A header with no usable bounds reads back inverted (min > max) and
    /// would swallow every real input's extent if unioned. It is dropped and
    /// NAMED, so an operator can tell which shard to look at.
    #[test]
    fn merge_shards_warns_and_reports_input_without_bounds() {
        let dir = tempfile::tempdir().unwrap();
        let good = dir.path().join("good.pmtiles");
        let blank = dir.path().join("blank.pmtiles");
        write_shard(
            &good,
            "l",
            &[(6, 0, 0)],
            TileBounds::new(-10.0, -5.0, 0.0, 5.0),
            &[],
        );
        // No set_bounds at all: TileBounds::empty() saturates into the header
        // and reads back inverted.
        write_shard_with(&blank, "l", &[(6, 40, 40)], None, &[], Compression::Gzip);

        let out = dir.path().join("merged.pmtiles");
        let report = merge_shards(
            &[good.clone(), blank.clone()],
            &out,
            &MergeOptions::default(),
        )
        .unwrap();

        assert_eq!(report.inputs_without_bounds.len(), 1, "{report:?}");
        assert!(
            report.inputs_without_bounds[0].contains("blank"),
            "{:?}",
            report.inputs_without_bounds
        );
        // The union still reflects the one input that did carry bounds.
        let h = header_of(&out);
        assert!((h.min_lon + 10.0).abs() < 1e-6, "min_lon {}", h.min_lon);
        assert!((h.max_lon - 0.0).abs() < 1e-6, "max_lon {}", h.max_lon);
    }

    /// The merged `vector_layers` (and the report) zoom range is the union of
    /// what the inputs DECLARE, not of the zooms that happened to hold tiles:
    /// a shard covering a sliver of the world legitimately has no tile at the
    /// build's coarsest or deepest zoom, and narrowing the advertised range to
    /// what was copied would hide zooms the build genuinely produces. The
    /// merged PMTiles header is different (#529, #522): it is always the
    /// union of the tiles actually copied, because `go-pmtiles verify`
    /// rejects a header wider than that.
    #[test]
    fn merge_shards_vector_layers_zoom_range_is_union_but_header_is_actual() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.pmtiles");
        let b = dir.path().join("b.pmtiles");
        let bounds = TileBounds::new(-1.0, -1.0, 1.0, 1.0);
        // `a` declares z2-z4 in its `vector_layers` but only holds a z4 tile:
        // #380's case, where a band's coarse zooms generalized away to
        // nothing. Its own header is honest too: z4-z4, not the declared
        // z2-z4 (#529, #522).
        let mut w = StreamingPmtilesWriter::new(Compression::Gzip).unwrap();
        w.set_layer_name("l");
        w.set_bounds(&bounds);
        w.set_declared_min_zoom(2);
        w.add_tile(4, 0, 0, &[0x1a, 0x02, 0x08, 0x01]).unwrap();
        w.finalize(&a).unwrap();
        assert_eq!((header_of(&a).min_zoom, header_of(&a).max_zoom), (4, 4));

        // `b` holds z5 and z7 — a shard covering a sliver of the world, whose
        // deepest zooms are empty out there. Its header's max_zoom byte (101)
        // is hand-patched to simulate an externally produced archive whose
        // header carries a real declaration beyond its actual tiles. That
        // declaration counts toward the report's declared union (header
        // widened by `vector_layers`), but never reaches the merged header,
        // and -- since b's metadata never declared z9 -- not the merged
        // `vector_layers` either.
        write_shard(&b, "l", &[(5, 20, 20), (7, 100, 100)], bounds, &[]);
        let mut raw = std::fs::read(&b).unwrap();
        raw[101] = 9;
        std::fs::write(&b, &raw).unwrap();
        assert_eq!((header_of(&b).min_zoom, header_of(&b).max_zoom), (5, 9));

        let out = dir.path().join("merged.pmtiles");
        let report = merge_shards(&[a.clone(), b.clone()], &out, &MergeOptions::default()).unwrap();

        // The merged header is the union of the tiles actually copied — z4
        // from a, z5 and z7 from b — never widened by either declaration, and
        // blind to b's hand-patched header byte.
        let h = header_of(&out);
        assert_eq!((h.min_zoom, h.max_zoom), (4, 7), "{h:?}");
        crate::archive_index::assert_header_zooms_match_tiles(&out);

        // The report unions each input's declared range: z2 from a's
        // `vector_layers` (its header is honest z4-z4), z9 from b's widened
        // header. `vector_layers` unions only the inputs' layer entries: z2
        // from a, z7 from b's real layer (b's header patch never touched its
        // metadata).
        assert_eq!((report.min_zoom, report.max_zoom), (2, 9));
        let layer = metadata_of(&out)["vector_layers"][0].clone();
        assert_eq!(layer["minzoom"], json!(2), "{layer}");
        assert_eq!(layer["maxzoom"], json!(7), "{layer}");
        // The per-zoom counts, by contrast, report only the zooms that hold
        // tiles — they are the parity oracle, not a declaration.
        assert_eq!(
            report.per_zoom_tile_counts,
            BTreeMap::from([(4u8, 1u64), (5, 1), (7, 1)])
        );
    }

    /// A shard whose `vector_layers` is unusable -- here `null`, as a foreign
    /// or hand-built archive might carry -- over the given tiles.
    fn write_shard_without_layers(path: &Path, tiles: &[(u8, u32, u32)], layers_json: &str) {
        let mut w = StreamingPmtilesWriter::new(Compression::Gzip).unwrap();
        w.set_layer_name("l");
        w.set_bounds(&TileBounds::new(-1.0, -1.0, 1.0, 1.0));
        w.set_vector_layers_json(layers_json.to_string());
        for (i, (z, x, y)) in tiles.iter().enumerate() {
            w.add_tile(*z, *x, *y, &[0x1a, 0x02, 0x08, i as u8])
                .unwrap();
        }
        w.finalize(path).unwrap();
    }

    /// #554 review S2-2: each tile-holding input's header always counts in the
    /// report's declared union, so inputs with tiles but no usable layer
    /// metadata are not dropped from it.
    #[test]
    fn merge_shards_report_covers_inputs_without_vector_layers() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.pmtiles");
        let b = dir.path().join("b.pmtiles");
        write_shard_without_layers(&a, &[(3, 0, 0), (5, 1, 1)], "null");
        write_shard_without_layers(&b, &[(6, 40, 40), (8, 200, 200)], "null");
        assert!(metadata_of(&a)["vector_layers"].is_null());

        let out = dir.path().join("merged.pmtiles");
        let report = merge_shards(&[a.clone(), b.clone()], &out, &MergeOptions::default()).unwrap();
        assert_eq!(
            (report.min_zoom, report.max_zoom),
            (3, 8),
            "no vector_layers anywhere: the report is the actual tile range"
        );
        crate::archive_index::assert_header_zooms_match_tiles(&out);

        // Mixed: `c` declares z1 in vector_layers over a z4 tile; `b` has no
        // layers but tiles to z8. Both ends must survive.
        let c = dir.path().join("c.pmtiles");
        let mut w = StreamingPmtilesWriter::new(Compression::Gzip).unwrap();
        w.set_layer_name("l");
        w.set_bounds(&TileBounds::new(-1.0, -1.0, 1.0, 1.0));
        w.set_declared_min_zoom(1);
        w.add_tile(4, 0, 0, &[0x1a, 0x02, 0x08, 0x09]).unwrap();
        w.finalize(&c).unwrap();
        let out = dir.path().join("mixed.pmtiles");
        let report = merge_shards(&[c, b], &out, &MergeOptions::default()).unwrap();
        assert_eq!((report.min_zoom, report.max_zoom), (1, 8));
        crate::archive_index::assert_header_zooms_match_tiles(&out);
    }

    /// A foreign layer declaring `minzoom > maxzoom` (or a zoom no archive
    /// can address) must not invert or blow up the merged range: the entry
    /// falls back to its archive's header range.
    #[test]
    fn merge_shards_inverted_or_invalid_layer_zooms_fall_back_to_header() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.pmtiles");
        let b = dir.path().join("b.pmtiles");
        write_shard_without_layers(
            &a,
            &[(5, 1, 1)],
            r#"[{"id":"l","minzoom":9,"maxzoom":2,"fields":{}}]"#,
        );
        write_shard_without_layers(
            &b,
            &[(6, 40, 40)],
            r#"[{"id":"l","minzoom":0,"maxzoom":300,"fields":{}}]"#,
        );

        let out = dir.path().join("merged.pmtiles");
        let report = merge_shards(&[a, b], &out, &MergeOptions::default()).unwrap();
        // a: inverted -> header z5-5. b: maxzoom 300 is not a zoom -> header
        // z6, minzoom 0 is a real declaration -> z0-6.
        assert_eq!((report.min_zoom, report.max_zoom), (0, 6), "{report:?}");
        let layer = metadata_of(&out)["vector_layers"][0].clone();
        assert_eq!(layer["minzoom"], json!(0), "{layer}");
        assert_eq!(layer["maxzoom"], json!(6), "{layer}");
        crate::archive_index::assert_header_zooms_match_tiles(&out);

        // Inverted alone: the report is exactly the header, never inverted.
        let c = dir.path().join("c.pmtiles");
        write_shard_without_layers(
            &c,
            &[(5, 1, 1), (7, 3, 3)],
            r#"[{"id":"l","minzoom":9,"maxzoom":2,"fields":{}}]"#,
        );
        let out = dir.path().join("inverted.pmtiles");
        let report = merge_shards(&[c], &out, &MergeOptions::default()).unwrap();
        assert_eq!((report.min_zoom, report.max_zoom), (5, 7));
        let layer = metadata_of(&out)["vector_layers"][0].clone();
        assert_eq!(
            (layer["minzoom"].clone(), layer["maxzoom"].clone()),
            (json!(5), json!(7))
        );
    }

    /// Shards of one build share a layer, and #389 made even identical
    /// schemas legitimately diverge between them (a counter withheld where it
    /// never rose above 1). Declaring the layer twice, or with one shard's
    /// field set, would hide attributes from every client that introspects
    /// `vector_layers`.
    #[test]
    fn merge_shards_vector_layers_union_fields() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.pmtiles");
        let b = dir.path().join("b.pmtiles");
        let bounds = TileBounds::new(-1.0, -1.0, 1.0, 1.0);
        write_shard(&a, "roads", &[(6, 0, 0)], bounds, &[("name", "String")]);
        write_shard(
            &b,
            "roads",
            &[(6, 40, 40)],
            bounds,
            &[("lanes", "Number"), ("name", "String")],
        );

        let out = dir.path().join("merged.pmtiles");
        merge_shards(&[a, b], &out, &MergeOptions::default()).unwrap();

        let layers = metadata_of(&out)["vector_layers"].clone();
        let arr = layers.as_array().unwrap();
        assert_eq!(arr.len(), 1, "one layer, not one per shard: {layers}");
        assert_eq!(arr[0]["id"], json!("roads"));
        assert_eq!(arr[0]["fields"]["name"], json!("String"));
        assert_eq!(arr[0]["fields"]["lanes"], json!("Number"));
    }

    /// S2-1 (rev6 review): an input holding no tiles reads back as the
    /// writer's z0..z0 sentinel, not as "no opinion". Folding that into the
    /// zoom union dragged the merged archive's declared minimum to z0 — a
    /// header claiming zooms the build never produced, from a shard that
    /// contributed nothing. Tile-less inputs are excluded from the union (and
    /// named in a warning), the same way bounds-less ones are excluded from
    /// the bounds union.
    #[test]
    fn merge_shards_ignores_tile_less_inputs_in_the_zoom_union() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real.pmtiles");
        let empty = dir.path().join("empty.pmtiles");
        let bounds = TileBounds::new(-1.0, -1.0, 1.0, 1.0);
        write_shard(&real, "l", &[(6, 0, 0), (6, 1, 1)], bounds, &[]);
        write_shard_with(&empty, "l", &[], Some(bounds), &[], Compression::Gzip);
        assert_eq!(
            (header_of(&empty).min_zoom, header_of(&empty).max_zoom),
            (0, 0),
            "the empty shard's header is the z0..z0 sentinel this test is about"
        );

        let out = dir.path().join("merged.pmtiles");
        let report = merge_shards(
            &[real.clone(), empty.clone()],
            &out,
            &MergeOptions::default(),
        )
        .unwrap();

        assert_eq!(
            (report.min_zoom, report.max_zoom),
            (6, 6),
            "an empty shard must not widen the declared range: {report:?}"
        );
        let h = header_of(&out);
        assert_eq!((h.min_zoom, h.max_zoom), (6, 6), "{h:?}");
    }

    /// The layer half of the same rule the zoom union already had: an empty
    /// shard's `vector_layers` entry carries the writer's z0..z0 sentinel, so
    /// folding it in made the merged LAYER claim z0 while the merged HEADER
    /// correctly said z6 — a mismatch a client reads as "this layer exists at
    /// z0" and then finds nothing there.
    #[test]
    fn merge_shards_ignores_tile_less_inputs_in_the_layer_declarations() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real.pmtiles");
        let empty = dir.path().join("empty.pmtiles");
        let bounds = TileBounds::new(-1.0, -1.0, 1.0, 1.0);
        write_shard(
            &real,
            "l",
            &[(6, 0, 0), (6, 1, 1)],
            bounds,
            &[("a", "String")],
        );
        write_shard_with(&empty, "l", &[], Some(bounds), &[], Compression::Gzip);

        let out = dir.path().join("merged.pmtiles");
        merge_shards(
            &[real.clone(), empty.clone()],
            &out,
            &MergeOptions::default(),
        )
        .unwrap();

        let meta = ArchiveIndex::open(&out).unwrap().metadata_json().unwrap();
        let arr = meta["vector_layers"].as_array().unwrap();
        assert_eq!(arr.len(), 1, "one layer, not one per input: {meta}");
        let layer = &arr[0];
        assert_eq!(
            layer["minzoom"],
            json!(6),
            "an empty shard must not drag minzoom to z0: {layer}"
        );
        assert_eq!(layer["maxzoom"], json!(6), "{layer}");
    }

    /// S2-2 (rev6 review): #498's shards are cut by pivot subtree, not by a
    /// contiguous slice of the id space, so two shards can hold entirely
    /// disjoint ids whose *ranges* interleave. The old range-overlap check
    /// refused exactly that — a correct shard set — with a message blaming
    /// "a shard listed twice". Disjointness is now checked per tile id in the
    /// merge loop, which accepts this and still refuses a genuine collision.
    #[test]
    fn merge_shards_accepts_disjoint_inputs_with_interleaved_ranges() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("subtree-a.pmtiles");
        let b = dir.path().join("subtree-b.pmtiles");
        let bounds = TileBounds::new(-1.0, -1.0, 1.0, 1.0);
        // Interleaved by tile id: each shard's range strictly contains ids the
        // other holds, while the id SETS are disjoint.
        write_shard(&a, "l", &[(6, 0, 0), (6, 20, 20)], bounds, &[]);
        write_shard(&b, "l", &[(6, 10, 10), (6, 30, 30)], bounds, &[]);
        let (alo, ahi) = ArchiveIndex::open(&a)
            .unwrap()
            .tile_id_range()
            .unwrap()
            .unwrap();
        let (blo, bhi) = ArchiveIndex::open(&b)
            .unwrap()
            .tile_id_range()
            .unwrap()
            .unwrap();
        assert!(
            alo < bhi && blo < ahi,
            "the fixture must interleave: a={alo}..={ahi} b={blo}..={bhi}"
        );

        let out = dir.path().join("merged.pmtiles");
        let report = merge_shards(&[a.clone(), b.clone()], &out, &MergeOptions::default())
            .expect("disjoint ids with interleaved ranges must merge");

        assert_eq!(report.tiles_total, 4);
        let mut expected = BTreeMap::new();
        for shard in [&a, &b] {
            expected.extend(tiles_of(shard));
        }
        assert_eq!(tiles_of(&out), expected);
        assert!(verify_clustered(&out).unwrap(), "and still clustered");
    }

    /// S3-5 (rev6 review): a duplicate id *inside* one archive — a spec-illegal
    /// double directory entry, or a delta-0 pair — is invisible to a
    /// per-archive range check, and a single-input merge skipped the check
    /// entirely. The per-tile check in the merge loop catches it, and names
    /// the archive (twice, here, because both sides of the collision are the
    /// same file).
    #[test]
    fn merge_shards_rejects_a_duplicate_id_within_one_archive() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("doubled.pmtiles");
        let bounds = TileBounds::new(-1.0, -1.0, 1.0, 1.0);
        write_shard(&src, "l", &[(6, 0, 0), (6, 1, 1)], bounds, &[]);

        // Rewrite the root directory with the first entry's id repeated: two
        // entries, same tile id, different bodies. `encode_directory` writes
        // ids as deltas, so this is a delta of 0 on the wire — legal varints,
        // illegal archive.
        let bytes = std::fs::read(&src).unwrap();
        let idx = ArchiveIndex::open(&src).unwrap();
        let mut entries = idx.entries().to_vec();
        assert_eq!(entries.len(), 2, "{entries:?}");
        entries[1].tile_id = entries[0].tile_id;
        drop(idx);

        let mut header = Header::from_bytes(&bytes).unwrap();
        let enc = crate::compression::compress(
            &crate::pmtiles_writer::encode_directory(&entries),
            header.internal_compression,
        )
        .unwrap();
        let mut out_bytes = bytes.clone();
        header.root_dir_offset = out_bytes.len() as u64;
        header.root_dir_length = enc.len() as u64;
        out_bytes.extend_from_slice(&enc);
        out_bytes[..crate::pmtiles_writer::HEADER_BYTES].copy_from_slice(&header.to_bytes());
        let doubled = dir.path().join("doubled-dir.pmtiles");
        std::fs::write(&doubled, &out_bytes).unwrap();

        let out = dir.path().join("merged.pmtiles");
        let err = merge_shards(
            std::slice::from_ref(&doubled),
            &out,
            &MergeOptions::default(),
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("overlapping tile ids"), "{err}");
        assert!(
            err.matches("doubled-dir.pmtiles").count() >= 2,
            "both sides of the collision must be named: {err}"
        );
        assert!(!out.exists(), "a rejected merge must write nothing");
    }

    /// Bodies are copied verbatim under one header that declares one
    /// compression for all of them, so a mixed set would mislabel every tile
    /// of whichever shard lost. Refused up front, naming both.
    #[test]
    fn merge_shards_rejects_mixed_compression() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("gzip.pmtiles");
        let b = dir.path().join("zstd.pmtiles");
        let bounds = Some(TileBounds::new(-1.0, -1.0, 1.0, 1.0));
        write_shard_with(&a, "l", &[(6, 0, 0)], bounds, &[], Compression::Gzip);
        write_shard_with(&b, "l", &[(6, 40, 40)], bounds, &[], Compression::Zstd);

        let out = dir.path().join("merged.pmtiles");
        let err = merge_shards(&[a, b], &out, &MergeOptions::default())
            .unwrap_err()
            .to_string();
        assert!(err.contains("tile compression"), "{err}");
        assert!(err.contains("gzip.pmtiles"), "{err}");
        assert!(err.contains("zstd.pmtiles"), "{err}");
    }

    /// A merge with nothing to merge is a caller bug, not an empty archive.
    #[test]
    fn merge_shards_rejects_no_inputs() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("merged.pmtiles");
        let err = merge_shards(&[], &out, &MergeOptions::default())
            .unwrap_err()
            .to_string();
        assert!(err.contains("at least one input"), "{err}");
    }

    // -------------------------------------------------------------------------
    // Publication metadata (name / description / attribution)
    // -------------------------------------------------------------------------

    /// A one-tile shard at z6 column `x` carrying `meta`.
    fn write_published_shard(path: &Path, x: u32, meta: TilesetMetadata) {
        let mut w = StreamingPmtilesWriter::new(Compression::Gzip).unwrap();
        w.set_layer_name("l");
        w.set_bounds(&TileBounds::new(0.0, 0.0, 1.0, 1.0));
        w.set_metadata(meta);
        w.add_tile(6, x, 0, &[0x1a, 0x02, 0x08, x as u8]).unwrap();
        w.finalize(path).unwrap();
    }

    fn publication_of(path: &Path) -> (Option<Value>, Option<Value>, Option<Value>) {
        let meta = metadata_of(path);
        (
            meta.get("name").cloned(),
            meta.get("description").cloned(),
            meta.get("attribution").cloned(),
        )
    }

    fn merge_with(
        inputs: &[PathBuf],
        out: &Path,
        metadata: TilesetMetadata,
    ) -> Result<MergeReport> {
        merge_shards(
            inputs,
            out,
            &MergeOptions {
                metadata,
                ..Default::default()
            },
        )
    }

    #[test]
    fn merge_inherits_shared_publication_metadata_once() {
        let dir = tempfile::tempdir().unwrap();
        let meta = TilesetMetadata::new()
            .with_name("Park Tiles 4")
            .with_description("")
            .with_attribution(r#"<a href="https://www.nps.gov/">NPS</a>"#);
        let (a, b) = (dir.path().join("a.pmtiles"), dir.path().join("b.pmtiles"));
        write_published_shard(&a, 0, meta.clone());
        write_published_shard(&b, 1, meta);
        let out = dir.path().join("out.pmtiles");
        merge_with(&[a.clone(), b.clone()], &out, TilesetMetadata::new()).unwrap();
        assert_eq!(
            publication_of(&out),
            (
                Some(json!("Park Tiles 4")),
                Some(json!("")),
                Some(json!(r#"<a href="https://www.nps.gov/">NPS</a>"#))
            )
        );
        // Same tiles as a merge of the same shards without any metadata.
        let (pa, pb) = (dir.path().join("pa.pmtiles"), dir.path().join("pb.pmtiles"));
        write_published_shard(&pa, 0, TilesetMetadata::new());
        write_published_shard(&pb, 1, TilesetMetadata::new());
        let plain = dir.path().join("plain.pmtiles");
        merge_with(&[pa, pb], &plain, TilesetMetadata::new()).unwrap();
        assert_eq!(tiles_of(&out), tiles_of(&plain));
        assert_eq!(publication_of(&plain), (None, None, None));
    }

    #[test]
    fn merge_combines_credits_in_any_input_order() {
        let dir = tempfile::tempdir().unwrap();
        let paths: Vec<PathBuf> = (0..3)
            .map(|i| dir.path().join(format!("{i}.pmtiles")))
            .collect();
        write_published_shard(
            &paths[0],
            0,
            TilesetMetadata::new().with_attribution("USGS"),
        );
        // No credit: does not erase the others.
        write_published_shard(&paths[1], 1, TilesetMetadata::new());
        write_published_shard(&paths[2], 2, TilesetMetadata::new().with_attribution("NPS"));
        let (fwd, rev) = (
            dir.path().join("fwd.pmtiles"),
            dir.path().join("rev.pmtiles"),
        );
        merge_with(&paths, &fwd, TilesetMetadata::new()).unwrap();
        let reversed: Vec<PathBuf> = paths.iter().rev().cloned().collect();
        merge_with(&reversed, &rev, TilesetMetadata::new()).unwrap();
        assert_eq!(publication_of(&fwd).2, Some(json!("NPS | USGS")));
        assert_eq!(std::fs::read(&fwd).unwrap(), std::fs::read(&rev).unwrap());
    }

    #[test]
    fn empty_shards_keep_their_publication_metadata() {
        let dir = tempfile::tempdir().unwrap();
        let (data, empty) = (dir.path().join("d.pmtiles"), dir.path().join("e.pmtiles"));
        write_published_shard(&data, 0, TilesetMetadata::new().with_name("Parks"));
        crate::overview::export::write_empty_archive(
            &empty,
            "l",
            6,
            6,
            &TilesetMetadata::new()
                .with_name("Parks")
                .with_attribution("NPS"),
            crate::TileFormat::Mvt,
        )
        .unwrap();
        let out = dir.path().join("out.pmtiles");
        let report =
            merge_with(&[data.clone(), empty.clone()], &out, TilesetMetadata::new()).unwrap();
        let (name, _, attribution) = publication_of(&out);
        assert_eq!(name, Some(json!("Parks")));
        assert_eq!(attribution, Some(json!("NPS")));
        // Its structural treatment is unchanged: no bounds, no zoom vote.
        assert_eq!(
            report.inputs_without_bounds,
            vec![empty.display().to_string()]
        );

        // Only empty inputs: still accepted, still carrying the values.
        let all_empty = dir.path().join("all-empty.pmtiles");
        merge_with(&[empty], &all_empty, TilesetMetadata::new()).unwrap();
        assert_eq!(publication_of(&all_empty).2, Some(json!("NPS")));
    }

    #[test]
    fn merge_overrides_win_field_by_field() {
        let dir = tempfile::tempdir().unwrap();
        let (a, b) = (dir.path().join("a.pmtiles"), dir.path().join("b.pmtiles"));
        let side = |n: &str| {
            TilesetMetadata::new()
                .with_name(n)
                .with_description(n)
                .with_attribution(n)
        };
        write_published_shard(&a, 0, side("East"));
        write_published_shard(&b, 1, side("West"));
        let out = dir.path().join("out.pmtiles");
        merge_with(
            &[a, b],
            &out,
            TilesetMetadata::new()
                .with_name("Both")
                .with_description("Combined regions")
                .with_attribution(""),
        )
        .unwrap();
        assert_eq!(
            publication_of(&out),
            (
                Some(json!("Both")),
                Some(json!("Combined regions")),
                Some(json!(""))
            )
        );
    }

    #[test]
    fn merge_with_work_dir_preserves_publication_metadata_and_tiles() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("input.pmtiles");
        let out = dir.path().join("out.pmtiles");
        let work_dir = dir.path().join("spool");
        std::fs::create_dir(&work_dir).unwrap();
        write_published_shard(&input, 0, TilesetMetadata::new().with_attribution("NPS"));

        merge_shards(
            std::slice::from_ref(&input),
            &out,
            &MergeOptions {
                work_dir: Some(work_dir.clone()),
                metadata: TilesetMetadata::new().with_name("Parks"),
                ..Default::default()
            },
        )
        .unwrap();

        assert_eq!(tiles_of(&out), tiles_of(&input));
        assert_eq!(
            publication_of(&out),
            (Some(json!("Parks")), None, Some(json!("NPS")))
        );
        assert_eq!(std::fs::read_dir(&work_dir).unwrap().count(), 0);
    }

    #[test]
    fn merge_metadata_skips_invalid_layer_ids_and_keeps_valid_layers() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("input.pmtiles");
        let out = dir.path().join("out.pmtiles");
        write_shard_without_layers(
            &input,
            &[(6, 0, 0)],
            r#"[null,{}, {"id":7}, {"id":"parks","minzoom":3,"maxzoom":8,"fields":{"area":"Number"}}]"#,
        );
        let report =
            merge_with(std::slice::from_ref(&input), &out, TilesetMetadata::new()).unwrap();
        assert_eq!(tiles_of(&out), tiles_of(&input));
        assert_eq!((report.min_zoom, report.max_zoom), (3, 8));
        assert_eq!(
            metadata_of(&out)["vector_layers"],
            json!([{"id":"parks","minzoom":3,"maxzoom":8,"fields":{"area":"Number"}}])
        );
    }

    /// Differing names are left out, not an error: a merge of third-party
    /// archives (tippecanoe names each after its own file) must keep
    /// working. The report says which fields were dropped.
    #[test]
    fn disagreeing_names_are_left_out_and_reported() {
        let dir = tempfile::tempdir().unwrap();
        let (a, b) = (dir.path().join("a.pmtiles"), dir.path().join("b.pmtiles"));
        write_published_shard(
            &a,
            0,
            TilesetMetadata::new()
                .with_name("a.pmtiles")
                .with_description("a.pmtiles")
                .with_attribution("NPS"),
        );
        write_published_shard(
            &b,
            1,
            TilesetMetadata::new()
                .with_name("b.pmtiles")
                .with_description("b.pmtiles"),
        );
        let out = dir.path().join("out.pmtiles");
        let report = merge_with(&[a.clone(), b.clone()], &out, TilesetMetadata::new()).unwrap();
        assert_eq!(publication_of(&out), (None, None, Some(json!("NPS"))));
        assert_eq!(
            report.metadata,
            TilesetMetadata::new().with_attribution("NPS")
        );
        assert_eq!(report.metadata_conflicts, vec!["name", "description"]);
        assert!(report.inputs_without_metadata.is_empty());

        let report = merge_with(
            &[a.clone(), b],
            &out,
            TilesetMetadata::new().with_name("Parks"),
        )
        .unwrap();
        assert_eq!(report.metadata_conflicts, vec!["description"]);
        assert_eq!(publication_of(&out).0, Some(json!("Parks")));

        // A non-string attribution in a foreign archive is ignored, unless
        // overridden.
        let odd = dir.path().join("odd.pmtiles");
        write_shard(
            &odd,
            "l",
            &[(6, 2, 0)],
            TileBounds::new(0.0, 0.0, 1.0, 1.0),
            &[],
        );
        let raw = std::fs::read(&odd).unwrap();
        let header = Header::from_bytes(&raw).unwrap();
        let mut meta = metadata_of(&odd);
        meta["attribution"] = json!({"html": "<b>x</b>"});
        let rewritten = rewrite_metadata(&raw, &header, &meta);
        std::fs::write(&odd, rewritten).unwrap();
        merge_with(&[a.clone(), odd.clone()], &out, TilesetMetadata::new()).unwrap();
        assert_eq!(publication_of(&out).2, Some(json!("NPS")));
        merge_with(
            &[a, odd],
            &out,
            TilesetMetadata::new().with_attribution("credit"),
        )
        .unwrap();
        assert_eq!(publication_of(&out).2, Some(json!("credit")));
    }

    /// `raw` with its metadata section replaced by gzip-compressed `meta`,
    /// appended at the end of the file so no other offset moves.
    fn rewrite_metadata(raw: &[u8], header: &Header, meta: &Value) -> Vec<u8> {
        let gz =
            crate::compression::compress(meta.to_string().as_bytes(), Compression::Gzip).unwrap();
        let mut h = header.clone();
        h.json_metadata_offset = raw.len() as u64;
        h.json_metadata_length = gz.len() as u64;
        let mut out = h.to_bytes().to_vec();
        out.extend_from_slice(&raw[out.len()..]);
        out.extend_from_slice(&gz);
        out
    }

    /// The directory entries of the archive at `path`, runs intact.
    fn entries_of(path: &Path) -> Vec<(u64, u32)> {
        let bytes = std::fs::read(path).unwrap();
        let header = Header::from_bytes(&bytes).unwrap();
        crate::pmtiles_writer::read_all_entries(&bytes, &header)
            .unwrap()
            .iter()
            .map(|e| (e.tile_id, e.run_length))
            .collect()
    }

    fn coord(id: u64) -> crate::tile::TileCoord {
        let (z, x, y) = crate::pmtiles_writer::tile_id_to_zxy(id).unwrap();
        crate::tile::TileCoord { z, x, y }
    }

    /// A planet land shard carries ocean (or continental land) at z13-z14 as
    /// run-length-encoded fill: one directory entry, hundreds of millions of
    /// tile ids. Such an archive, written by tylertoo itself, failed `merge`
    /// with "past this archive's run-length expansion limit of 67108864
    /// tiles", because merge expanded every run per tile and spent the
    /// per-tile expansion cap. Merging runs as runs copies it whole, as one
    /// entry, without walking its tiles.
    #[test]
    fn merge_copies_runs_past_the_per_tile_expansion_cap() {
        use crate::pmtiles_writer::{tile_id, MAX_EXPANDED_TILE_ENTRIES};

        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.pmtiles");
        let b = dir.path().join("b.pmtiles");
        let z14 = tile_id(14, 0, 0);
        let run = u32::try_from(2 * MAX_EXPANDED_TILE_ENTRIES + 5).unwrap();

        let mut w = StreamingPmtilesWriter::new(Compression::Gzip).unwrap();
        w.set_layer_name("land");
        w.set_bounds(&TileBounds::new(-180.0, -85.0, 180.0, 85.0));
        w.add_tile(0, 0, 0, &[0x1a, 0x02, 0x08, 0x09]).unwrap();
        let ocean = [0x1a, 0x02, 0x08, 0x01];
        w.add_run_precompressed(coord(z14), run, 7, &ocean, ocean.len(), 0)
            .unwrap();
        w.finalize(&a).unwrap();
        let after = z14 + u64::from(run) + 10;
        write_shard(
            &b,
            "land",
            &[crate::pmtiles_writer::tile_id_to_zxy(after).unwrap()],
            TileBounds::new(0.0, 0.0, 1.0, 1.0),
            &[],
        );

        // The input really is past the per-tile cap.
        let err = ArchiveIndex::open(&a)
            .unwrap()
            .tiles()
            .find_map(std::result::Result::err)
            .expect("a per-tile walk must refuse the run")
            .to_string();
        assert!(err.contains("run-length expansion"), "{err}");

        let out = dir.path().join("merged.pmtiles");
        let report = merge_shards(&[a.clone(), b.clone()], &out, &MergeOptions::default())
            .expect("a valid archive tylertoo wrote must merge");

        assert_eq!(report.tiles_total, 1 + u64::from(run) + 1);
        assert_eq!(report.per_zoom_tile_counts.get(&0), Some(&1));
        assert_eq!(
            report.per_zoom_tile_counts.get(&14),
            Some(&(u64::from(run) + 1))
        );
        assert_eq!(entries_of(&out), vec![(0, 1), (z14, run), (after, 1)]);
        let h = header_of(&out);
        assert_eq!(h.addressed_tiles_count, report.tiles_total);
        assert_eq!(h.tile_contents_count, 3);
        assert!(verify_clustered(&out).unwrap());
        let idx = ArchiveIndex::open(&out).unwrap();
        let (z, x, y) = crate::pmtiles_writer::tile_id_to_zxy(z14 + u64::from(run) - 1).unwrap();
        let range = idx.find(z, x, y).unwrap().expect("the run's last tile");
        assert_eq!(idx.read_range(range).unwrap(), ocean);
    }

    /// A writer run collapses identical consecutive tiles across a zoom
    /// boundary into one directory entry. Merging cuts it per zoom (so the
    /// report's per-zoom counts are right) and the writer joins it back: the
    /// output directory is the input's.
    #[test]
    fn merge_keeps_a_run_that_crosses_a_zoom_boundary() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.pmtiles");
        let mut w = StreamingPmtilesWriter::new(Compression::Gzip).unwrap();
        w.set_layer_name("l");
        w.set_bounds(&TileBounds::new(-1.0, -1.0, 1.0, 1.0));
        w.add_tile(0, 0, 0, &[0x1a, 0x02, 0x08, 0x00]).unwrap();
        // Ids 1..=20: every z1 and z2 tile, one body.
        for id in 1..=20 {
            let c = coord(id);
            w.add_tile(c.z, c.x, c.y, &[0x1a, 0x02, 0x08, 0x01])
                .unwrap();
        }
        w.finalize(&a).unwrap();
        assert_eq!(entries_of(&a), vec![(0, 1), (1, 20)]);

        let out = dir.path().join("merged.pmtiles");
        let report =
            merge_shards(std::slice::from_ref(&a), &out, &MergeOptions::default()).unwrap();
        assert_eq!(
            report.per_zoom_tile_counts,
            BTreeMap::from([(0, 1), (1, 4), (2, 16)])
        );
        assert_eq!(entries_of(&out), entries_of(&a));
        assert_eq!(tiles_of(&out), tiles_of(&a));
    }

    /// Two inputs overlapping inside a run are refused at the first shared
    /// id, as they were tile by tile.
    #[test]
    fn merge_refuses_a_tile_inside_another_inputs_run() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.pmtiles");
        let b = dir.path().join("b.pmtiles");
        let mut w = StreamingPmtilesWriter::new(Compression::Gzip).unwrap();
        w.set_layer_name("l");
        let body = [0x1a, 0x02, 0x08, 0x01];
        w.add_run_precompressed(coord(5), 16, 1, &body, body.len(), 0)
            .unwrap();
        w.finalize(&a).unwrap();
        write_shard(
            &b,
            "l",
            &[(2, 3, 3)],
            TileBounds::new(0.0, 0.0, 1.0, 1.0),
            &[],
        );
        let id = crate::pmtiles_writer::tile_id(2, 3, 3);

        let err = merge_shards(
            &[a, b],
            &dir.path().join("merged.pmtiles"),
            &MergeOptions::default(),
        )
        .expect_err("overlapping inputs must be refused")
        .to_string();
        assert!(err.contains(&id.to_string()), "{err}");
    }
}
