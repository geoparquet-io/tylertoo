"""Build GeoParquet overview files and export them to PMTiles archives.

Options and defaults match the CLI. Ground sample distance (GSD) is
the meters covered by one pixel at a level. See the
[tuning reference](https://geoparquet-io.github.io/tylertoo/reference/tuning/)
for generalization options.

Diagnostics go to Python's `logging` under the `tylertoo_core` logger:
the warnings and progress lines the CLI prints. Python shows warnings
by default; call `logging.basicConfig(level=logging.INFO)` to see
progress. Each call reads the logging configuration when it starts.

Input must be sorted in Hilbert order (`gpio sort hilbert`); tylertoo
never reorders rows. `overview()` and `convert()` raise a `UserWarning`
when the input is not sorted by location.

Advice a caller owes a response to (unsorted input, a disk that may run
out, a size valve that fell back to `valve_scope="tile"`, an integer
property JavaScript clients would round) is a `UserWarning`, not a log
record: raised as the call returns, whether it succeeds or fails,
whatever the logging configuration.
"""

from __future__ import annotations

from typing import Any, Literal, TypedDict

from tylertoo import _tylertoo

from ._tylertoo import (
    bake,
    convert,
    decode,
    export_pmtiles,
    overview,
    pyramid,
    serve,
    shard_job,
    stats,
    strip,
    validate,
)

__all__ = [
    "BakeReport",
    "BakedArchive",
    "ConfigError",
    "ConvertReport",
    "DecodeReport",
    "Diagnostic",
    "ExportReport",
    "LayerReport",
    "LayeredConvertReport",
    "LevelReport",
    "OutOfRangeExemplar",
    "OverviewReport",
    "PreparedShards",
    "PublicationMetadata",
    "PyramidBandReport",
    "PyramidReport",
    "RemoteFetch",
    "ShardJobReport",
    "ShardMergeReport",
    "ShardedConvertReport",
    "SkippedLevel",
    "SkippedPropertyColumn",
    "SourceLoss",
    "SpilledSourceLosses",
    "ValidationCheck",
    "ValidationReport",
    "VariableDepthReport",
    "ZoomReport",
    "bake",
    "convert",
    "decode",
    "export_pmtiles",
    "overview",
    "pyramid",
    "serve",
    "shard_job",
    "stats",
    "strip",
    "validate",
]


LevelReport = TypedDict(  # noqa: UP013 - keys describe serialized report data
    "LevelReport",
    {
        "level": "int",
        "gsd": "float",
        "zoom": "int | None",
        "feature_count": "int",
        "vertex_count": "int",
        "uncompressed_bytes": "int",
        "compressed_bytes": "int",
    },
)
LevelReport.__doc__ = """Counts and sizes for one overview level.

Attributes:
    level: Position among the levels that draw something, from 0, the
        coarsest.
    feature_count: Features that draw at this level.
    vertex_count: Vertices of their geometries at this level.
    uncompressed_bytes: Size of the level's own columns: its geometry
        and per-level values.
    compressed_bytes: Compressed size of the same columns."""


SkippedLevel = TypedDict(  # noqa: UP013 - keys describe serialized report data
    "SkippedLevel",
    {
        "planned_level": "int",
        "gsd": "float",
        "zoom": "int | None",
    },
)
SkippedLevel.__doc__ = """A planned level omitted because no features are visible."""


OutOfRangeExemplar = TypedDict(  # noqa: UP013 - keys describe serialized report data
    "OutOfRangeExemplar",
    {
        "part": "int | None",
        "row": "int",
        "axis": "Literal['lon', 'lat', 'x', 'y']",
        "value": "float",
    },
)
OutOfRangeExemplar.__doc__ = """
Input location of a feature with out-of-range coordinates.

Attributes:
    part: Input file index, or `None` for a single file.
    axis: `"x"` and `"y"` indicate Web Mercator (`EPSG:3857`) input."""


RemoteFetch = TypedDict(  # noqa: UP013 - keys describe serialized report data
    "RemoteFetch",
    {
        "requests": "int",
        "bytes_fetched": "int",
        "object_size": "int",
    },
)
RemoteFetch.__doc__ = """Network traffic for a remote input."""


_DiagnosticDetails = TypedDict(  # noqa: UP013 - serialized report fields
    "_DiagnosticDetails",
    {
        "diagnostics": "list[Diagnostic]",
        "exemplars": "list[OutOfRangeExemplar]",
        "context": "dict[str, Any] | None",
        "repair_kind": "str",
        "cap": "int",
        "name": "str",
        "data_type": "str",
        "reason": "dict[str, Any]",
        "machine": "int | None",
        "limit": "int",
        "input": "str",
        "total": "int",
        "levels": "list[int]",
        "zooms": "list[int]",
        "gsd_min": "float",
        "gsd_max": "float",
        "input_features": "int",
        "first_written_gsd": "float",
        "first_written_zoom": "int | None",
        "largest": "list[dict[str, int]]",
        "merged_tiles": "int",
    },
    total=False,
)
_DiagnosticDetails.__doc__ = "Variant-specific fields of a serialized core diagnostic."


_DiagnosticRequired = TypedDict(  # noqa: UP013 - serialized report fields
    "_DiagnosticRequired",
    {"kind": "str", "count": "int"},
)


class Diagnostic(_DiagnosticDetails, _DiagnosticRequired):
    """One typed diagnostic aggregated by the core operation."""


SourceLoss = TypedDict(  # noqa: UP013 - serialized report fields
    "SourceLoss",
    {
        "id": "int",
        "feature_id": "int | None",
        "zoom": "int | None",
        "cause": "str",
    },
)
SourceLoss.__doc__ = "An absent source row, with its optional exported MVT feature ID."


class SpilledSourceLosses(TypedDict):
    """An exact loss report that exceeds the Python memory allowance.

    `count` is the number of losses. `path` names a JSON Lines file with
    one SourceLoss per line, in zoom and source-row order. It uses
    `spill_dir` when supplied and survives the call. The caller owns
    the file and must delete it after reading. The path is a native
    filesystem string, preserving non-UTF-8 bytes with surrogate escapes
    on Linux.
    Failed calls clean up undelivered report files. Small reports retain
    list[SourceLoss].
    """

    count: int
    path: str


class _GeoVersionStatus(TypedDict):
    status: Literal["known", "unknown", "missing", "mixed"]


class GeoVersion(_GeoVersionStatus, total=False):
    """GeoParquet version verdict; `version` is absent when missing."""

    version: str | list[str | None]


OverviewReport = TypedDict(  # noqa: UP013 - keys describe serialized report data
    "OverviewReport",
    {
        "diagnostics": "list[Diagnostic]",
        "source_losses": "list[SourceLoss] | SpilledSourceLosses",
        "input_rows": "int",
        "source_row_ranges": "list[tuple[int, int]]",
        "levels": "list[LevelReport]",
        "skipped_empty_levels": "list[SkippedLevel]",
        "input_features": "int",
        "drawn_features": "int",
        "total_vertices": "int",
        "total_compressed_bytes": "int",
        "row_groups_total": "int",
        "row_groups_read": "int",
        "antimeridian_suspect_features": "int",
        "out_of_range_features": "int",
        "unprojectable_features": "int",
        "crs_assumed_wgs84": "bool",
        "geo_version": "GeoVersion",
        "out_of_range_exemplars": "list[OutOfRangeExemplar]",
        "wrapped_features": "int",
        "duration_secs": "float",
        "remote_fetch": "RemoteFetch | None",
        "effective_max_row_group_size": "int | None",
    },
)
OverviewReport.__doc__ = """Overview output counts, sizes, and input diagnostics.

Attributes:
    drawn_features: Features that draw at each level, summed over the
        levels. The file holds each feature once.
    total_compressed_bytes: Compressed size of all the output's columns.
    skipped_empty_levels: Planned levels with nothing visible.
    row_groups_read: Row groups selected by `bbox` and `filter`.
    antimeridian_suspect_features: Features wider than 180° of
        longitude, usually a broken antimeridian crossing.
    out_of_range_features: Features dropped or clipped because
        their coordinates are outside the valid range. Longitude
        past ±180° but within ±540° wraps and is not counted.
        For EPSG:3857, y is valid up to 89.9° latitude.
    unprojectable_features: Features beyond ±85.05° latitude, which
        Web Mercator cannot tile.
    wrapped_features: Features past ±180° longitude but within
        ±540°, drawn wrapped across the antimeridian. Expected for
        0..360 data; otherwise the declared CRS may be wrong. Not a
        loss.
    crs_assumed_wgs84: True when the input declared no CRS and
        lon/lat WGS84 was assumed. If the coordinates are not
        lon/lat degrees, the output is misplaced.
    geo_version: The input's GeoParquet version across all its files:
        `{"status": "known", "version": "1.1.0"}` (every file declares
        it, a major tylertoo reads: 1.x, 2.x); `"unknown"` (same shape,
        an unreadable major, so metadata may be misread); `"missing"`
        (no `version` key); or `"mixed"` with `version` a list of the
        distinct versions (`None` for a file with none). Anything
        but "known" also logged a warning.
    effective_max_row_group_size: The row-group cap actually used,
        when it had to be raised above `row_group_size` to keep the
        file under Parquet's row-group limit. None otherwise."""


ZoomReport = TypedDict(  # noqa: UP013 - keys describe serialized report data
    "ZoomReport",
    {
        "zoom": "int",
        "level": "int",
        "level_feature_count": "int",
        "tile_count": "int",
        "tile_feature_count": "int",
        "oversized_tiles": "int",
        "over_limit_tiles": "int",
        "encode_dropped_features": "int",
        "encode_quantized_features": "int",
        "merged_features": "int",
        "valve_dropped_features": "int",
        "max_valve_passes": "int",
        "valve_passes": "int",
        "stopped_tiles": "int",
        "reduced_extent_tiles": "int",
        "min_reduced_extent": "int | None",
        "dropped_merged_features": "int",
        "dropped_merged_sources": "int",
    },
)
ZoomReport.__doc__ = """Tile and feature counts for one exported zoom.

Attributes:
    reduced_extent_tiles: Tiles drawn on a coarser grid by the merge valve.
    min_reduced_extent: Coarsest grid used for those tiles; None otherwise.
    dropped_merged_features: Whole merged features shed at the extent floor.
    dropped_merged_sources: Source features carried by those dropped merges,
        also counted in `valve_dropped_features`.
    stopped_tiles: Tiles at this zoom that end their branch, with
        nothing stored below (`variable_depth=True`); 0 otherwise."""


VariableDepthReport = TypedDict(  # noqa: UP013 - keys describe serialized report data
    "VariableDepthReport",
    {
        "canonical_max_zoom": "int",
        "stored_max_zoom": "int | None",
        "probed_tiles": "int",
        "stopped_tiles": "int",
    },
)
VariableDepthReport.__doc__ = """How a `variable_depth=True` export stopped branches.

Attributes:
    canonical_max_zoom: The finest level's zoom, which every stopped
        tile keeps the precision of.
    stored_max_zoom: The deepest zoom holding a tile, the PMTiles
        header's max zoom.
    probed_tiles: Tiles tested against both size caps.
    stopped_tiles: Probed tiles that fit, and end their branch."""


SkippedPropertyColumn = TypedDict(  # noqa: UP013 - keys describe serialized report data
    "SkippedPropertyColumn",
    {
        "name": "str",
        "data_type": "str",
    },
)
SkippedPropertyColumn.__doc__ = (
    """A property column omitted because MVT cannot encode its type."""
)


ExportReport = TypedDict(  # noqa: UP013 - keys describe serialized report data
    "ExportReport",
    {
        "diagnostics": "list[Diagnostic]",
        "source_losses": "list[SourceLoss] | SpilledSourceLosses",
        "min_zoom": "int",
        "max_zoom": "int",
        "zooms": "list[ZoomReport]",
        "total_tiles": "int",
        "total_tile_features": "int",
        "oversized_tiles": "int",
        "over_limit_tiles": "int",
        "merged_features": "int",
        "valve_dropped_features": "int",
        "encode_dropped_features": "int",
        "encode_quantized_features": "int",
        "skipped_property_columns": "list[SkippedPropertyColumn]",
        "duration_secs": "float",
        "variable_depth": "VariableDepthReport | None",
    },
)
ExportReport.__doc__ = """Exported tile counts and encoding diagnostics.

Attributes:
    oversized_tiles: Tiles that exceeded a size limit and triggered
        size reduction. The build prints one line with the
        features joined and left out, and options to keep more.
    over_limit_tiles: Tiles the size valve could not bring under the
        limit; written as is. Unlike
        `oversized_tiles`, counts tiles still over the limit, not all
        tiles that triggered size reduction. The report prints one
        summary line for these tiles; its `tiles_over_limit` diagnostic
        lists the largest ten (`z`, `x`, `y`, compressed `bytes`) under
        `largest`. Under `size_valve="merge"`, in a tile of lines or
        polygons, only a lone feature still over the cap at the extent
        floor is written over it, with a warning. Merged features are
        never split into their sources.
        `merged_tiles` counts tiles whose lone survivor is merged.
    merged_features: Tile features absorbed into surviving groups
        (`size_valve="merge"`). Groups join nearby lines or polygons with
        similar values and keep one member's ID and columns. Always 0
        with `size_valve="drop"`.
    valve_dropped_features: Tile features dropped to fit a size limit,
        including sources carried by dropped merges. The merge valve
        drops features only when joining, a coarser grid, and dissolving
        polygon borders do not suffice.
    encode_dropped_features: Features removed by clipping. A
        nonzero count logs a warning for lost content.
    encode_quantized_features: Features that collapsed at the tile
        extent, usually harmless edge slivers.
    skipped_property_columns: Columns MVT cannot encode, such as
        binary. Struct, list, and map columns become JSON strings.
    variable_depth: The `variable_depth=True` summary; None
        otherwise."""


ConvertReport = TypedDict(  # noqa: UP013 - keys describe serialized report data
    "ConvertReport",
    {
        "convert": "OverviewReport",
        "export": "ExportReport",
    },
)
ConvertReport.__doc__ = """The combined report of a one-shot `convert()` run.

Both halves of the chain, keyed like the CLI's `tiles --report`
JSON: the overview conversion and the PMTiles export."""


LayerReport = TypedDict(  # noqa: UP013 - keys describe serialized report data
    "LayerReport",
    {
        "layer": "str",
        "input_rows": "int",
        "convert": "OverviewReport",
        "export": "ExportReport",
    },
)
LayerReport.__doc__ = """One layer of a `convert(layer_column=...)` run.

Attributes:
    layer: The MVT layer name: the column's trimmed value, or
        `"_unknown"` for null and blank values.
    input_rows: Input rows routed to this layer, after `filter` and
        `bbox`. Row numbers in the layer's reports count these rows, in
        input order.
    convert: The layer's overview conversion.
    export: The layer's PMTiles export."""


LayeredConvertReport = TypedDict(  # noqa: UP013 - keys describe serialized report data
    "LayeredConvertReport",
    {
        "layer_column": "str",
        "layers": "list[LayerReport]",
        "empty_layers": "list[str]",
        "filtered_rows": "int",
        "total_tiles": "int",
        "diagnostics": "list[Diagnostic]",
    },
)
LayeredConvertReport.__doc__ = """The report of a `convert(layer_column=...)` run.

Attributes:
    layer_column: The column the features were routed by.
    layers: One report per layer that has tiles, by layer name.
    empty_layers: Layers whose features all generalized or filtered
        away, left out of the archive.
    filtered_rows: Input rows `filter` or `bbox` dropped before the
        split, in no layer.
    total_tiles: Distinct tiles in the merged archive.
    diagnostics: The merge's own diagnostics, and those of the layers in
        `empty_layers`."""


ShardJobReport = TypedDict(  # noqa: UP013 - keys describe serialized report data
    "ShardJobReport",
    {
        "job": "str",
        "tiles": "int",
        "duration_secs": "float",
        "diagnostics": "list[Diagnostic]",
    },
)
ShardJobReport.__doc__ = """One job of a `convert(shards=...)` run.

Attributes:
    job: `"coarse"`, or `"shard-"` followed by the shard's index.
    tiles: Tiles in the job's archive.
    duration_secs: Wall-clock seconds in the run that built this job.
    diagnostics: The job's warnings and counters.

A job finished by an earlier run reports what it did then."""


ShardMergeReport = TypedDict(  # noqa: UP013 - keys describe serialized report data
    "ShardMergeReport",
    {
        "inputs": "int",
        "tiles_total": "int",
        "per_zoom_tile_counts": "dict[int, int]",
        "min_zoom": "int",
        "max_zoom": "int",
        "unique_tiles": "int",
        "bytes_written": "int",
        "inputs_without_bounds": "list[str]",
        "metadata": "PublicationMetadata",
        "metadata_conflicts": "list[str]",
        "inputs_without_metadata": "list[str]",
        "duration_secs": "float",
    },
)
ShardMergeReport.__doc__ = """The merge of a `convert(shards=...)` run.

Attributes:
    inputs: Number of archives merged.
    tiles_total: Tiles in the output, counting each tile location.
    per_zoom_tile_counts: Tile counts keyed by zoom.
    min_zoom: Coarsest zoom declared by inputs that hold tiles.
    max_zoom: Finest zoom declared by inputs that hold tiles.
    unique_tiles: Distinct tile bodies written.
    bytes_written: Bytes of tile data in the output.
    inputs_without_bounds: Inputs with no usable bounds, excluded
        from the output's bounds.
    metadata: Publication metadata written to the output.
    metadata_conflicts: Name or description fields that inputs
        disagree on, left out of the output.
    inputs_without_metadata: Inputs with absent or invalid JSON
        metadata, which pass on no credit.
    duration_secs: Wall-clock seconds for the merge."""


PreparedShards = TypedDict(  # noqa: UP013 - keys describe serialized report data
    "PreparedShards",
    {
        "dir": "str",
        "jobs": "list[str]",
    },
)
PreparedShards.__doc__ = """What `convert(shard_prepare=True)` prepared.

Attributes:
    dir: Path of the build directory.
    jobs: Jobs to pass to `shard_job()`: the coarse job, the data
        shards, then the merge."""


ShardedConvertReport = TypedDict(  # noqa: UP013 - keys describe serialized report data
    "ShardedConvertReport",
    {
        "jobs": "list[ShardJobReport]",
        "merge": "ShardMergeReport",
        "diagnostics": "list[Diagnostic]",
        "duration_secs": "float",
    },
)
ShardedConvertReport.__doc__ = """The report of a `convert(shards=...)` run.

Attributes:
    jobs: Coarse job first, then data shards in index order.
        Jobs finished by an earlier run report what they did then.
    merge: Merge report, with the output's tile counts.
    diagnostics: Combined job warnings and counters.
    duration_secs: Wall-clock seconds for this call."""


PyramidBandReport = TypedDict(  # noqa: UP013 - keys describe serialized report data
    "PyramidBandReport",
    {
        "layer": "str",
        "min_zoom": "int",
        "max_zoom": "int",
        "tiles": "int",
    },
)
PyramidBandReport.__doc__ = """Tiles one band contributed to a pyramid."""


PublicationMetadata = TypedDict(  # noqa: UP013 - keys describe serialized report data
    "PublicationMetadata",
    {
        "name": "str | None",
        "description": "str | None",
        "attribution": "str | None",
    },
)
PublicationMetadata.__doc__ = """An archive's `name`, `description` and `attribution`.

Attributes:
    name: The tileset name, or `None` when the archive has none.
    description: The description, or `None`.
    attribution: The attribution text or HTML, or `None`."""


PyramidReport = TypedDict(  # noqa: UP013 - keys describe serialized report data
    "PyramidReport",
    {
        "diagnostics": "list[Diagnostic]",
        "total_tiles": "int",
        "bands": "list[PyramidBandReport]",
        "skipped_tiles": "int",
        "bands_without_bounds": "list[str]",
        "metadata": "PublicationMetadata",
        "metadata_conflicts": "list[str]",
        "bands_without_metadata": "list[str]",
    },
)
PyramidReport.__doc__ = """What `pyramid()` merged.

Attributes:
    bands: One entry per band, by zoom range, coarsest first.
    skipped_tiles: Tiles in a pre-tiled band at zooms outside its
        declared range, and so left out. Expected when one archive
        is split across several bands.
    bands_without_bounds: Bands whose archive declared no bounds,
        and so did not widen the merged archive's bounds.
    metadata: The `name`, `description` and `attribution` written:
        the keywords, over what the PMTiles bands carry.
    metadata_conflicts: Fields (`"name"`, `"description"`) the
        PMTiles bands disagreed on, and so left out.
    bands_without_metadata: PMTiles bands whose metadata is not
        valid JSON, and so passed on no credit."""


DecodeReport = TypedDict(  # noqa: UP013 - keys describe serialized report data
    "DecodeReport",
    {
        "tiles_read": "int",
        "features_written": "int",
        "features_skipped": "int",
        "layers": "list[str]",
        "zoom_range": "tuple[int, int] | None",
        "elapsed_secs": "float",
    },
)
DecodeReport.__doc__ = """What `decode()` read and wrote.

Attributes:
    tiles_read: Tiles read, after the zoom filter.
    features_written: Feature rows written.
    features_skipped: Features whose geometry decoded to nothing,
        such as a polygon collapsed at the tile extent.
    layers: MVT layers read, after the layer filter, sorted.
    zoom_range: Coarsest and finest zoom written, or `None` when no
        feature matched the filters.
    elapsed_secs: Wall-clock seconds."""


BakedArchive = TypedDict(  # noqa: UP013 - keys describe serialized report data
    "BakedArchive",
    {
        "offset": "int",
        "length": "int",
    },
)
BakedArchive.__doc__ = """Where a baked archive sits in its GeoParquet file.

Attributes:
    offset: The archive's first byte, from the start of the file.
    length: The archive's size in bytes."""


BakeReport = TypedDict(  # noqa: UP013 - keys describe serialized report data
    "BakeReport",
    {
        "archive": "BakedArchive",
        "output_bytes": "int",
    },
)
BakeReport.__doc__ = """What `bake()` or `strip()` wrote.

Attributes:
    archive: The archive baked in, or removed.
    output_bytes: The output file's size in bytes."""


ValidationCheck = TypedDict(  # noqa: UP013 - keys describe serialized report data
    "ValidationCheck",
    {
        "name": "str",
        "passed": "bool",
        "message": "str",
    },
)
ValidationCheck.__doc__ = """The result of one conformance check."""


ValidationReport = TypedDict(  # noqa: UP013 - keys describe serialized report data
    "ValidationReport",
    {
        "valid": "bool",
        "checks": "list[ValidationCheck]",
    },
)
ValidationReport.__doc__ = """Validation results for an overview file.

Attributes:
    valid: `True` when every check passed."""


ConfigError = _tylertoo.ConfigError
"""An option value or combination refused before any input is read.

A subclass of `ValueError`. The rules are the core library's, the same
ones the CLI enforces: conflicting options, out-of-range values, an
existing directory or missing spill directory, an option a function
cannot honour.
"""


_defaults = _tylertoo._defaults


# doctest does not discover native callables.
# Use their original examples.
__test__ = {
    function.__name__: function.__doc__ or ""
    for function in (
        bake,
        convert,
        decode,
        export_pmtiles,
        overview,
        pyramid,
        stats,
        strip,
        validate,
    )
}
