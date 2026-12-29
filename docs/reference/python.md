<!-- GENERATED FILE — do not edit by hand.
     Regenerate: cd crates/python && uv run --no-sync \
       --with docstring-parser==0.18.0 \
       python scripts/gen_reference.py > ../../docs/reference/python.md
     CI fails if this file drifts from python/tylertoo/__init__.py. -->

# Python reference

Build GeoParquet overview files and export them to PMTiles archives.

Options and defaults match the CLI. Ground sample distance (GSD) is the meters covered by one pixel at a level. See the [tuning reference](https://geoparquet-io.github.io/tylertoo/reference/tuning/) for generalization options.

Diagnostics go to Python's `logging` under the `tylertoo_core` logger: the warnings and progress lines the CLI prints. Python shows warnings by default; call `logging.basicConfig(level=logging.INFO)` to see progress. Each call reads the logging configuration when it starts.

Input must be sorted in Hilbert order (`gpio sort hilbert`); tylertoo never reorders rows. `overview()` and `convert()` raise a `UserWarning` when the input is not sorted by location.

Advice a caller owes a response to (unsorted input, a disk that may run out, a size valve that fell back to `valve_scope="tile"`, an integer property JavaScript clients would round) is a `UserWarning`, not a log record: raised as the call returns, whether it succeeds or fails, whatever the logging configuration.

## `overview`

```python
overview(
    input: str | Sequence[str],
    output: str,
    *,
    min_zoom: int = 0,
    max_zoom: int | str = 6,
    gsds: Sequence[float] | None = None,
    gsd_base: float = 1024.0,
    sort_key: str | None = None,
    magnitude_ladder: str | None = None,
    ladder_step: int = 1,
    entry_zoom: str | None = None,
    sort_direction: Literal['desc', 'asc'] = "desc",
    class_rank_column: str | None = None,
    class_ranks: dict[str, float] | None = None,
    class_rank_unknown: float | None = None,
    no_auto_rank: bool = False,
    preset: Literal['tippecanoe'] | None = None,
    verbatim: bool = False,
    simplify_factor: float | None = None,
    collapse: bool = False,
    collapse_square: bool = False,
    no_collapse: bool = False,
    no_simplification_of_shared_nodes: bool = False,
    representation: str | None = None,
    cascade: bool = True,
    point_thinning: float | None = None,
    line_thinning: float | None = None,
    polygon_thinning: float | None = None,
    line_visibility: float | None = None,
    polygon_visibility: float | None = None,
    drop_rate: float = 1.75,
    drop_tile_target: int = 4000,
    drop_gamma: float = 1.0,
    density_drop: bool | None = None,
    drop_lines: bool = False,
    drop_polygons: bool = False,
    cluster: bool = False,
    accumulate_attributes: dict[str, Literal['sum', 'max', 'min', 'mean']] | None = None,
    cluster_categories: str | None = None,
    coalesce_lines: bool | None = None,
    coalesce_snap: float = 0.0,
    coalesce_junction_angle: float = 60.0,
    coalesce_max_level_rows: int | None = None,
    include_properties: Sequence[str] | None = None,
    exclude_properties: Sequence[str] | None = None,
    exclude_all_properties: bool = False,
    row_group_size: int = 10_000,
    row_group_size_policy: Literal['constant', 'zoom-scaled'] = "constant",
    full_column_stats: bool = False,
    read_batch_size: int = 8192,
    bbox: tuple[float, float, float, float] | None = None,
    mask: str | os.PathLike[str] | _Geometry | None = None,
    filter: str | None = None,
    profile: Literal['auto', 'speed', 'bounded'] = "auto",
    workers: int | None = None,
    memory_limit: int | None = None,
    in_flight_batches: int = 0,
    read_workers: int = 0,
    spill_dir: str | os.PathLike[str] | None = None,
    remote_staging: Literal['auto', 'full', 'rolling'] = "auto",
    save_plan: str | os.PathLike[str] | None = None,
    plan: str | os.PathLike[str] | None = None,
) -> OverviewReport
```

Build a GeoParquet overview file: each feature once, with its geometry at every zoom.

The file keeps the values of the source columns. A source column named `level`, `input_row`, `extent`, or `levels`, or like a count that the run adds (`point_count`, `coalesced_count`), gets underscores appended to its name. The finest zoom draws the source geometry, moved by at most half a grid cell on each axis (less than 5 mm).

### Parameters

#### Input and levels

* `input`: GeoParquet: `EPSG:4326` and all-`EPSG:3857` inputs are read directly; `EPSG:3857` parts mixed with other CRSs are reprojected to `EPSG:4326`; other CRSs with an EPSG code and usable proj4 definition are reprojected to `EPSG:4326` as they are read, otherwise refused (use `gpio convert reproject` first). Reprojection uses no grid shifts: datum changes can differ from PROJ/pyproj by metres (around 100 m for EPSG:27700), while same-datum projections match to under a centimetre. Pass a file, directory, glob, `s3://`, `gs://`, or `https://` URL or prefix, or a list of files. First write in-memory data (DuckDB, Polars, PyArrow, or GeoPandas) to a GeoParquet file using `gpio` or DuckDB `COPY (... ORDER BY ST_Hilbert(...)) TO 'x.parquet'`.
* `output`: Overview file to write.
* `min_zoom`: Coarsest zoom.
* `max_zoom`: Finest zoom, or `"auto"` to choose it from a sample of the input. `"auto"` goes to z10 or deeper, up to z16, so that coordinates and shapes are drawn accurately. Deeper zooms can multiply the archive size; `"auto:14"` caps the choice at z14.
* `gsds`: Per-level GSDs in meters, coarse to fine, instead of zooms.
* `gsd_base`: Pixels per tile edge when mapping zooms to GSDs. A larger base keeps more detail.

#### Feature priority

* `sort_key`: Numeric column used to choose each cell's winner.
* `magnitude_ladder`: Column whose values set each feature's first zoom, largest first. Not with `gsds`.
* `ladder_step`: Zooms between `magnitude_ladder` values. Requires `magnitude_ladder`.
* `entry_zoom`: First zoom for listed values of a column, as `"COLUMN:VALUE=ZOOM,VALUE=ZOOM"`, such as `"density:5000=4,1000=6"`. Unlisted values use the normal visibility gate. Not with `magnitude_ladder` or `gsds`.
* `sort_direction`: Whether larger or smaller `sort_key` values win.
* `class_rank_column`: String column ranked by `class_ranks`.
* `class_ranks`: Finite priority per class; higher values win.
* `class_rank_unknown`: Priority of unlisted classes, or `None` to rank them last. Requires `class_rank_column` and `class_ranks`.
* `no_auto_rank`: Skip automatic ranking of Overture roads and places.
* `preset`: `"tippecanoe"` sets drop rate 2.5, gamma 1 (also the default), drop tile target 0, and tippecanoe's simplification; an option you pass still applies. Not with `verbatim`. See [the tippecanoe preset](https://geoparquet-io.github.io/tylertoo/guides/tippecanoe/#the-tippecanoe-preset).

#### Geometry and thinning

* `verbatim`: Turn off thinning, visibility gates, simplification, the density budget, and line coalescing, for pre-aggregated or pre-levelled input. Sets the defaults of the options below to off; an option you pass still applies.
* `simplify_factor`: Simplification tolerance, in GSDs. With `None`, polygons use 0.5; lines and other types use 1 (zero with `verbatim`). An explicit factor applies to every type.
* `collapse`: Represent small polygons as points instead of the default placeholder squares.
* `collapse_square`: Represent small polygons as placeholder squares. Squares are the default except with an entry-zoom ladder, which uses points unless you set this option.
* `no_collapse`: Drop small polygons instead of using placeholders. Output is smaller, but polygon coverages have holes at coarse zooms.
* `no_simplification_of_shared_nodes`: Set `True` to keep junction pins and simplify shared polygon borders identically with `simplify_factor` above 0. Defaults to `False`.
* `representation`: Geometry kind per zoom band, such as `"0-7:point,8-14:geom"`.
* `cascade`: Speed up simplification by deriving each level from the next finer one.
* `point_thinning`: Point grid cell size in GSDs, or `None` for 2.0 (16 with `cluster`, zero with `verbatim`).
* `line_thinning`: Line grid cell size in GSDs, or `None` for 0.0 (zero with `verbatim`).
* `polygon_thinning`: Polygon grid cell size in GSDs, or `None` for 0.0 (off).
* `line_visibility`: Smallest line bounding-box diagonal kept, in GSDs, or `None` for 12.0 (zero with `verbatim`).
* `polygon_visibility`: Smallest polygon bounding-box diagonal kept, in GSDs, or `None` for 2.0 (zero with `verbatim`).
* `drop_rate`: Ratio between feature budgets of adjacent levels.
* `drop_tile_target`: About how many points the busiest tile of a zoom keeps before the budget thins it further; other tiles keep the same share of theirs. `0` lets `drop_rate` decide alone, as do `drop_lines` and `drop_polygons`.
* `drop_gamma`: How strongly the budget spares sparse areas.
* `density_drop`: Apply the per-level feature budget, or `None` for `True` (off with `verbatim`). It thins points only unless `drop_lines` or `drop_polygons` is set.
* `drop_lines`: Apply the feature budget to lines too.
* `drop_polygons`: Apply the feature budget to polygons too, which leaves holes in a polygon coverage. Polygons too small to see (outside `square` representation bands), or removed by `polygon_thinning`, still become placeholder squares; `no_collapse=True` removes them outside `square` bands.

#### Clustering

* `cluster`: Merge each cell's points and add a `point_count` for each zoom.
* `accumulate_attributes`: Aggregation method for each column in a cluster. An integer `sum` is 64-bit, regardless of source width.
* `cluster_categories`: String column to count per cluster in `COL:value` columns, or `None` for off. Requires `cluster`. Keep up to 100 values by frequency, breaking ties by ascending value; count the rest, nulls, and literal `other` in `COL:other` when needed. Null count cells mean zero. A point outside any cluster counts 1 for its own value; each row's counts sum to `point_count`.

#### Line coalescing

* `coalesce_lines`: Join touching same-class lines at coarse levels, or `None` for `True` (off with `verbatim`).
* `coalesce_snap`: Largest gap between joined line ends, in GSDs.
* `coalesce_junction_angle`: Largest turn through a junction, in degrees. Set `0` to stop at every junction.
* `coalesce_max_level_rows`: Skip joining above this line count per level, or the corresponding geometry limit at 512 bytes per line. `None` allows up to 10,000,000 lines or 5.12 GB of modelled geometry. Above 2,000,000 lines or 1.024 GB, joining must fit 60% of detected memory or `memory_limit`; otherwise it is skipped with a warning. `profile="bounded"` stops at 2,000,000; `profile="speed"` skips the memory check. A value sets the only limits, regardless of memory. With `None`, free memory can affect results. Pass 1 decides once; a saved plan carries the decision for shards and replays.

#### Properties

* `include_properties`: Keep only these property columns and skip reading the rest. Columns other options read, such as `sort_key`, must stay in the list. `[]` keeps none.
* `exclude_properties`: Drop these property columns. `include_properties` overrides it.
* `exclude_all_properties`: Drop every property column, writing geometry only. `include_properties` overrides it.

#### Output, filtering, and memory

* `row_group_size`: Maximum rows per output row group. Each row group holds features that first appear at one level.
* `row_group_size_policy`: `"constant"`, or `"zoom-scaled"` to double the row-group cap per zoom coarser than the finest.
* `full_column_stats`: Keep Parquet statistics for every column.
* `read_batch_size`: Rows per [read batch](https://geoparquet-io.github.io/tylertoo/reference/tuning/#memory).
* `bbox`: Keep features that intersect this lon/lat box, also one ±360° wrap away, as for 0..360 data.
* `mask`: Keep features whose geometry intersects polygons or multipolygons in a GeoJSON (`.geojson` or `.json`, lon/lat per RFC 7946) or GeoParquet file, or a shapely geometry (any object with `.wkb`). Touching counts. A feature also matches when its copy one world width away (±360°) intersects the mask, as with `bbox`. The mask's bbox skips row groups like `bbox`. Combines with `bbox` and `filter` by AND. A GeoParquet mask uses its declared CRS and the same reprojection rules as input. The mask's edges are straight in lon/lat, or in Web Mercator for an EPSG:3857 mask; one in another CRS is reprojected to lon/lat vertex by vertex. WKB/shapely masks have no CRS: use EPSG:3857 for EPSG:3857 input, otherwise lon/lat EPSG:4326, including for reprojected input.
* `filter`: SQL-style predicate, such as `"confidence > 0.8"`.
* `profile`: [Memory profile](https://geoparquet-io.github.io/tylertoo/reference/tuning/#memory): `"speed"` holds everything in RAM, `"bounded"` uses disk and holds the least, and `"auto"` sizes to the machine's memory. Wheels use mimalloc. Under `"bounded"`, it purges freed pages immediately to reduce peak memory at a speed cost. The setting applies for the duration of each `"bounded"` call and is then restored; overlapping calls on other threads share it while any `"bounded"` call runs. A non-musl source build uses the system allocator with `maturin build --no-default-features` (musl always uses mimalloc).
* `workers`: [Worker threads](https://geoparquet-io.github.io/tylertoo/reference/tuning/#memory) for the whole run. `None` (default) uses `RAYON_NUM_THREADS` when set, else every core under `"auto"` and `"speed"` and at most 40 under `"bounded"`. `0` is an error. The pool is process-wide, so the first call in a process sets it and later calls keep it. The run caps your count at four times the cores, or 256 if greater, and warns when lowering it.
* `memory_limit`: [Memory limit](https://geoparquet-io.github.io/tylertoo/reference/tuning/#memory) in bytes, used in place of the detected available memory (cgroup limit or `MemAvailable`). It overrides `TYLERTOO_AUTO_MEM_LIMIT_BYTES`. `0` is an error. The limit is process-wide: it stays in force for later calls in the process until another call sets one.
* `in_flight_batches`: [Concurrent batches](https://geoparquet-io.github.io/tylertoo/reference/tuning/#memory), or `0` to size from the CPU count.
* `read_workers`: [Reader threads](https://geoparquet-io.github.io/tylertoo/reference/tuning/#memory), or `0` to size from the CPU count.
* `spill_dir`: [Staging directory](https://geoparquet-io.github.io/tylertoo/reference/tuning/#memory) for remote input.
* `remote_staging`: How remote input is [staged](https://geoparquet-io.github.io/tylertoo/reference/tuning/#memory): `"full"`, `"rolling"` or `"auto"` (the default).
* `save_plan`: Save the convert plan (pass 1 and the level assignment) here and continue converting.
* `plan`: Reuse a saved convert plan, skipping pass 1. Its fingerprint must match this run's version, options and inputs.

### Returns

[`OverviewReport`](#overviewreport): Counts and sizes for each level written, with input diagnostics.

### Raises

* `ConfigError`: Invalid or conflicting options, refused before any input is read.
* `ValueError`: A missing or mistyped column, a property selection the input cannot satisfy, an unsupported projection, or almost nothing to tile.
* `MemoryError`: Too little memory for this input.
* `RuntimeError`: Reading or writing failed.

### Example

```python
>>> report = overview(
...     "buildings.parquet", "overview.parquet", max_zoom=10
... )
>>> report["input_features"]
1000
```

## `export_pmtiles`

```python
export_pmtiles(
    input: str,
    output: str,
    *,
    layer_name: str = "overview",
    tile_buffer: int = 5,
    preset: Literal['tippecanoe'] | None = None,
    extent: int = 4096,
    tile_size_limit: int | Literal['auto'] | None = "auto",
    simple_clip_fastpath: bool = True,
    partition_wave: int = 0,
    feature_order: Literal['input'] | str = "input",
    min_zoom: int | None = None,
    include_properties: Sequence[str] | None = None,
    exclude_properties: Sequence[str] | None = None,
    exclude_all_properties: bool = False,
    feature_id: str | None = None,
    string_properties: Sequence[str] | None = None,
    property_min_zooms: Sequence[str] | None = None,
    spill_dir: str | os.PathLike[str] | None = None,
    profile: Literal['auto', 'speed', 'bounded'] = "auto",
    workers: int | None = None,
    memory_limit: int | None = None,
    name: str | None = None,
    description: str | None = None,
    attribution: str | None = None,
    size_valve: Literal['merge', 'drop'] = "merge",
    valve_scope: Literal['smooth', 'tile', 'zoom'] = "smooth",
    valve_max_step: float = 2.0,
    max_compressed_tile_size: int | Literal['auto'] | None = "auto",
    max_zoom_simplify_factor: float | None = None,
    no_simplification_of_shared_nodes: bool = False,
    variable_depth: bool = False,
    tile_range: str | None = None,
    zoom_ceiling: int | None = None,
    tile_format: Literal['mvt', 'mlt'] = "mvt",
    mlt_profile: Literal['web', 'native', 'min-size', 'diffable', 'fast-encoding'] = "web",
) -> ExportReport
```

Export an overview file to a PMTiles archive, one zoom per level.

### Parameters

* `input`: Overview file from `overview()`.
* `output`: PMTiles archive to write.
* `layer_name`: MVT layer name.
* `tile_buffer`: Tile edge buffer in pixels, default 5, from zero to 256.
* `preset`: `"tippecanoe"` starts from tippecanoe's tile buffer, max-zoom simplification, size limits, size valve and one valve threshold per zoom (`valve_scope="zoom"`) instead of tylertoo's; an option you pass still applies. See [the tippecanoe preset](https://geoparquet-io.github.io/tylertoo/guides/tippecanoe/#the-tippecanoe-preset).
* `extent`: Tile resolution in MVT units.
* `tile_size_limit`: Maximum raw (uncompressed) tile size in bytes, a backstop behind `max_compressed_tile_size`; `"auto"` is 2.00 MiB, and `0` or `None` is no limit.
* `simple_clip_fastpath`: Use faster clipping for simple polygons. `False` gives byte-stable output.
* `partition_wave`: [Partitions in memory](https://geoparquet-io.github.io/tylertoo/reference/tuning/#memory) at once, or `0` to size from CPUs and RAM.
* `feature_order`: Use `"input"` to keep input order in each tile, or a property name with an optional `:asc` or `:desc` to sort by that property. If your overview lacks the property, `export_pmtiles()` keeps input order and warns.
* `min_zoom`: Coarsest zoom to declare when the coarsest levels are empty.
* `include_properties`: Keep only these properties in the tiles. The overview file keeps every column, and the `feature_order` column must stay. `[]` keeps none.
* `exclude_properties`: Drop these properties from the tiles. `include_properties` overrides it.
* `exclude_all_properties`: Drop every property, writing geometry-only tiles. `include_properties` overrides it.
* `feature_id`: Integer column to use as the MVT feature ID. By default, features have no ID. For IDs past 2^53, use `string_properties` with MapLibre `promoteId` instead.
* `string_properties`: Properties to write as text in every tile, such as 64-bit ids (quadbin, S2 cells) that JavaScript clients would round past 2^53 as numbers. Each name must be a property the export writes.
* `property_min_zooms`: Properties to leave out of the tiles below a zoom, as `"NAME:ZOOM[:SIZEpx]"`. With a size, features at least that large keep the property: `["name:14:32px"]` names large buildings, and every building from zoom 14. The size is the bounding-box diagonal at each zoom, in pixels of a tile 256 wide; MapLibre draws a tile at twice that. The finest zoom always carries every property.
* `spill_dir`: [Spill directory](https://geoparquet-io.github.io/tylertoo/reference/tuning/#memory) used when memory runs short.
* `profile`: [Memory profile](https://geoparquet-io.github.io/tylertoo/reference/tuning/#memory): `"speed"` holds everything in RAM, `"bounded"` uses disk and holds the least, and `"auto"` sizes to the machine's memory. Wheels use mimalloc. Under `"bounded"`, it purges freed pages immediately to reduce peak memory at a speed cost. The setting applies for the duration of each `"bounded"` call and is then restored; overlapping calls on other threads share it while any `"bounded"` call runs. A non-musl source build uses the system allocator with `maturin build --no-default-features` (musl always uses mimalloc). Output is identical across profiles.
* `workers`: [Worker threads](https://geoparquet-io.github.io/tylertoo/reference/tuning/#memory) for the whole run. `None` (default) uses `RAYON_NUM_THREADS` when set, else every core under `"auto"` and `"speed"` and at most 40 under `"bounded"`. `0` is an error. The pool is process-wide, so the first call in a process sets it and later calls keep it. The run caps your count at four times the cores, or 256 if greater, and warns when lowering it.
* `memory_limit`: [Memory limit](https://geoparquet-io.github.io/tylertoo/reference/tuning/#memory) in bytes, used in place of the detected available memory (cgroup limit or `MemAvailable`). It overrides `TYLERTOO_AUTO_MEM_LIMIT_BYTES`. `0` is an error. The limit is process-wide: it stays in force for later calls in the process until another call sets one.
* `name`: Human-readable tileset name, stored in the metadata.
* `description`: Description of the tileset, stored in the metadata.
* `attribution`: Attribution text or HTML stored in the archive metadata; MapLibre shows it in its attribution control. Each value is stored as given, and `""` is kept as `""`.
* `size_valve`: How to reduce a tile over its cap. Both choices remeasure the tile after each step. A tile that can't be made to fit is written over the cap, with a warning. `"merge"` (default) keeps nearly all coverage by joining nearby lines and polygons with similar column values. Each group keeps the ID and columns of one member, usually its most visible, so a shape can show a neighbor's values. More columns, especially unrelated ones, make each value less exact. Large and overlapping shapes stay separate as far as space allows. If needed, the tile dissolves polygon borders, uses a coarser grid, then drops features. Touching polygons join only when their border is dissolved. `"drop"` keeps each survivor's own shape, ID, and columns; missing features make map counts and areas too low. Polygons thin evenly, smaller ones first in proportion to their size. Lines favor long connected roads across the tile, and some within each part of it. Points thin evenly and never join; point tiles always use dropping. With `valve_scope="tile"`, tiles under the cap are unchanged.
* `valve_scope`: How far the size valve's thinning reaches past the tile that needs it. `"smooth"` predicts each tile's threshold from the export scan and fades it over the tiles around, so neighbouring tiles differ by at most `valve_max_step` (in point tiles, in the share of points they keep) and the density steps down over several tiles instead of jumping at a tile edge; tiles near a dense one are thinned too. `"tile"` thins each tile only as much as it needs on its own: the most detail, with visible steps at tile edges. `"zoom"` starts every tile from the largest threshold predicted at its zoom, like tippecanoe's one threshold per zoom: no edges, the least detail; `preset="tippecanoe"` sets it; not with `tile_range`.
* `valve_max_step`: Under `valve_scope="smooth"`, the largest density step allowed between neighbouring tiles: a tile keeps at most this many times more points (or merges at most this many times less hard) than its neighbour. The fade reaches a bounded number of tiles out. Must be above 1, and only applies under `valve_scope="smooth"`. Smaller values spread the thinning further; the default is 2.0; larger values come closer to `valve_scope="tile"`.
* `max_compressed_tile_size`: Maximum gzip-compressed tile size in bytes, like tippecanoe's `-M`; `"auto"` is 500 KiB, and `0` or `None` is no limit.
* `max_zoom_simplify_factor`: Simplify each feature of the finest (canonical) level once, before clipping, with tolerance factor × GSD at that level's zoom, like `simplify_factor` for coarser levels. Only vertices are removed: features, individual MultiLineString or MultiPolygon parts, and polygon rings (including holes) that would collapse or be dropped under the tolerance keep their original geometry. Defaults to `None`: lines use factor 0.25 and polygons are not simplified. An explicit factor applies to both; `0` disables it. Explicit `None` selects the command's default, like `"auto"` for size caps: no max-zoom simplification under verbatim or for pyramid bands, and 0.25 for both kinds under the tippecanoe preset. Changes the output; leaves coarser levels unchanged, except that variable-depth stop tiles carry the simplified finest-level features. Leaves the overview file unchanged. Comparable to tippecanoe's `-S`, which uses tile units at every zoom: `-S 10` is about factor 2.5.
* `no_simplification_of_shared_nodes`: Set `True` to rebuild and keep shared-border pins at the finest zoom. Acts only when you set `max_zoom_simplify_factor` above 0 or use `preset="tippecanoe"`, which sets it to 0.25. Defaults to `False`.
* `variable_depth`: End each branch of the tile pyramid at the coarsest zoom whose tile holds all of that area's finest-level features within both size caps, like tippecanoe's `--generate-variable-depth-tile-pyramid`. The server must serve the nearest ancestor for a missing tile. See [tile size](https://geoparquet-io.github.io/tylertoo/reference/tuning/#tile-size).
* `tile_range`: Export only the tiles in this tile-id range, `"LO..HI"`: one shard of a sharded build.
* `zoom_ceiling`: Export only the tiles at or below this zoom: the coarse job of a sharded build.
* `tile_format`: Tile encoding, `"mvt"` (default) or `"mlt"`. MLT needs MapLibre GL JS 5.12 or later, or MapLibre Native. Each finished MVT tile is converted with mlt-core before gzip and both size caps, so the caps measure MLT bytes. MLT stores each attribute of a layer as one typed column, following mlt-core's MVT conversion: integers mixed with floats become f64 (doubles), and other mixes become strings. Attribute order within a feature becomes column order. MLT archives use PMTiles tile type 6 and metadata format `"mlt"`. Merge refuses to combine MVT and MLT archives.
* `mlt_profile`: MLT profile. Non-default profiles need `tile_format="mlt"`. `"web"` (default) supports web renderers. It omits FastPFOR, FSST, and shared dictionaries, and stores integer columns wider than 32 bits as doubles when every value is exact (absolute value at most 9007199254740992): MapLibre GL JS before 6.21 reads 64-bit integers as BigInt, which style expressions do not compare with numbers. Version 6.21 and later use numbers, rounding past 2^53. The others are mlt-core's profiles: `"native"` for MapLibre Native with every codec and stored polygon triangles; `"min-size"` for smallest tiles; `"diffable"` for small binary diffs between releases; `"fast-encoding"` for quickest encoding.

### Returns

[`ExportReport`](#exportreport): Tile counts for each zoom written, with encoding diagnostics.

### Raises

* `ConfigError`: An option out of range or refused, such as `tile_buffer` past 256, `extent=0`, a missing `spill_dir`, or metadata too large for the 16 MiB archive metadata.
* `ValueError`: A property selection the overview file cannot satisfy.
* `RuntimeError`: Not an overview file, or reading or writing failed.

### Example

```python
>>> report = export_pmtiles("overview.parquet", "out.pmtiles")
>>> report["max_zoom"]
10
>>> credited = export_pmtiles(
...     "overview.parquet",
...     "credited.pmtiles",
...     attribution="© Example contributors",
... )
>>> credited["zooms"] == report["zooms"]
True
```

## `pyramid`

```python
pyramid(
    bands: Sequence[str],
    output: str,
    *,
    generalize: bool = False,
    tile_size_limit: int | Literal['auto'] | None = "auto",
    feature_order: Literal['input'] | str = "input",
    work_dir: str | os.PathLike[str] | None = None,
    accumulate_attributes: dict[str, Literal['sum', 'max', 'min', 'mean', 'pct_cell']] | None = None,
    cluster_categories: str | None = None,
    cell_column: str | None = None,
    weight_column: str | None = None,
    allow_missing_zooms: bool = False,
    name: str | None = None,
    description: str | None = None,
    attribution: str | None = None,
    max_compressed_tile_size: int | Literal['auto'] | None = "auto",
    size_valve: Literal['merge', 'drop'] = "merge",
    valve_scope: Literal['smooth', 'tile', 'zoom'] = "smooth",
    valve_max_step: float = 2.0,
    max_zoom_simplify_factor: float | None = None,
    simple_clip_fastpath: bool = True,
    tile_buffer: int = 5,
    extent: int = 4096,
    partition_wave: int = 0,
    feature_id: str | None = None,
    string_properties: Sequence[str] | None = None,
    property_min_zooms: Sequence[str] | None = None,
    include_properties: Sequence[str] | None = None,
    exclude_properties: Sequence[str] | None = None,
    exclude_all_properties: bool = False,
    profile: Literal['auto', 'speed', 'bounded'] = "auto",
    workers: int | None = None,
    memory_limit: int | None = None,
    tile_format: Literal['mvt', 'mlt'] = "mvt",
    mlt_profile: Literal['web', 'native', 'min-size', 'diffable', 'fast-encoding'] = "web",
) -> PyramidReport
```

Build one PMTiles archive from per-zoom-band inputs.

Each band names a zoom range, an input, and an MVT layer. Bands of different layers may share zooms, giving several layers per tile; bands of one layer must not overlap. The output is overwritten if it exists; the call fails if the output is also an input.

### Parameters

* `bands`: Band specs as `"LO-HI:[SYSTEM:]INPUT[:LAYER]"`, such as `"0-7:countries.parquet:admin"`. `INPUT` is a GeoParquet source or a PMTiles archive for zooms `LO` to `HI`; `LAYER` defaults to the input's file stem. See the [pyramid command](https://geoparquet-io.github.io/tylertoo/reference/cli/#tylertoo-pyramid) for the `LO-HI=[SYSTEM=]INPUT[=LAYER]` form. Omit `SYSTEM` to tile the input; `grid`, `h3`, `s2`, or `a5` aggregates GeoParquet features into cells per zoom, counting each feature at its centroid. An input named `grid`, `h3`, `s2`, or `a5` needs a path prefix, such as `./h3`. Use `SYSTEM@RES` (for example, `"0-5:h3@4:cells.parquet"`) to draw resolution `RES` at every zoom, including for raw features; with `cell_column`, `RES` cannot be finer than the input cells. Cells cover about a 4x4-pixel block of a 256-pixel tile at the equator. Grid uses zoom + 6 (capped at 30); the other systems choose resolutions by equatorial cell area. Each feature counts in the cell holding its centroid at every zoom. Each row has a `cell` id token and `point_count`. Cell tables are tiled verbatim, even with `generalize=True`. Cell bands require GeoParquet, not PMTiles, and reject the convert filter and bbox options.
* `output`: PMTiles archive to write.
* `generalize`: Generalize each GeoParquet band, as `overview()` does. By default each band is tiled verbatim, keeping every feature, for input already made for its zooms.
* `tile_size_limit`: Maximum raw tile size in bytes for bands tiled here; `"auto"`, `0` and `None` are no limit, so every feature is kept.
* `feature_order`: Paint order within a tile for GeoParquet bands; see `export_pmtiles()`. A band without that column keeps input order, with a warning.
* `work_dir`: Directory for temporary per-band files, deleted after the build, or `None` for the system temporary directory.
* `accumulate_attributes`: Aggregation method for each numeric column, `sum`, `min`, `max`, or `mean`. Applies to every cell band and requires one. Each column's result is a Float64 column of the same name. With `cell_column` and `h3` or `a5`, use `{"pct_area": "pct_cell"}` to aggregate child-cell area percentages as `sum(value * child area) / parent area`.
* `cluster_categories`: Column to count by category in every cell band; requires a cell band. Writes `COL:label` count columns for the top categories plus `other`, ranked as in `tiles()`. Zero counts are null.
* `cell_column`: Read all cell-band inputs as cell tables, rolling rows up by IDs in this column without reading geometry. IDs must share the band's system and one resolution. Accepts string tokens, 64-bit integers, or grid `res/x/y` strings. Null IDs are skipped with a warning. Finer zooms draw input cells. Tiles retain this column's name instead of `cell`, with IDs written as string tokens.
* `weight_column`: Integer column of row weights for all cell bands. Null counts as 0; negative values raise an error. Counts sum weights and retain this column's name instead of `point_count`. Weights affect `mean` and category counts, not `sum`, `min`, or `max`; `cell_column` is optional.
* `allow_missing_zooms`: Accept a pre-tiled band with fewer zooms than declared. Missing zooms render empty.
* `name`: The output's tileset name. Unset, the PMTiles bands' name is kept when they agree and left out when they don't.
* `description`: Description for the output, inherited the same way.
* `attribution`: Attribution text or HTML for the output, `""` included. Unset, every PMTiles band's credit is kept, joined with `" | "`; GeoParquet bands carry none.
* `max_compressed_tile_size`: Maximum gzip-compressed tile size in bytes for bands tiled here; `"auto"`, `0` and `None` are no limit.
* `size_valve`: See `export_pmtiles()`.
* `valve_scope`: See `export_pmtiles()`.
* `valve_max_step`: See `export_pmtiles()`.
* `max_zoom_simplify_factor`: See `export_pmtiles()`. Bands default to `0`: nothing is simplified at the max zoom. `None` selects this default; an explicit factor applies to lines and polygons.
* `simple_clip_fastpath`: See `export_pmtiles()`.
* `tile_buffer`: See `export_pmtiles()`.
* `extent`: See `export_pmtiles()`.
* `partition_wave`: See `export_pmtiles()`.
* `feature_id`: See `export_pmtiles()`. Every GeoParquet band must have the column.
* `string_properties`: See `export_pmtiles()`. At least one band must have each column. GeoParquet bands without it omit the option with a warning; pre-tiled PMTiles bands keep existing types and warn if the property is not text. A cell band writes as text the columns its cells hold, such as `point_count`.
* `property_min_zooms`: See `export_pmtiles()`. The finest zoom is the pyramid's. If the last band with a property ends before both it and the zoom you give, only features large enough carry the property, and `pyramid()` warns. Pre-tiled bands keep all their properties.
* `include_properties`: Keep only these properties in the tiles of GeoParquet bands. `[]` keeps none.
* `exclude_properties`: Drop these properties from the tiles of GeoParquet bands. `include_properties` overrides it.
* `exclude_all_properties`: Drop every property from the tiles of GeoParquet bands. `include_properties` overrides it.
* `profile`: Memory profile, as for `convert()`, applied to every GeoParquet band's convert and export. Changes only speed and memory use, except for large line inputs with default coalescing limits.
* `workers`: See `export_pmtiles()`.
* `memory_limit`: See `export_pmtiles()`.
* `tile_format`: See `export_pmtiles()`. Every band must have this format.
* `mlt_profile`: See `export_pmtiles()`.

### Returns

[`PyramidReport`](#pyramidreport): Tile counts per band, with merge diagnostics and the metadata written.

### Raises

* `ConfigError`: An option out of range or refused.
* `ValueError`: A malformed band spec, overlapping bands of one layer, or a missing band input.
* `MemoryError`: A band's conversion or export ran out of its memory budget.
* `RuntimeError`: A band failed to convert, export, or merge for any other reason. A band's error takes the class of its cause, so a band with bad input raises ValueError, as convert() would.

### Example

```python
>>> report = pyramid(
...     [
...         "8-9:buildings.parquet:coarse",
...         "10-12:buildings.parquet:fine",
...     ],
...     "pyramid.pmtiles",
... )
>>> [band["layer"] for band in report["bands"]]
['coarse', 'fine']
```

## `decode`

```python
decode(
    input: str,
    output: str,
    *,
    min_zoom: int | None = None,
    max_zoom: int | None = None,
    layer: str | None = None,
) -> DecodeReport
```

Decode a PMTiles archive of vector tiles back to GeoParquet.

Writes one row per feature per tile: the tiled representation, so features are simplified, clipped at tile edges, and repeated at every zoom and in every tile they cross. The columns are `zoom`, `layer`, `mvt_id`, the properties in name order, then `geometry` as lon/lat (`EPSG:4326`) WKB. The output is overwritten if it exists; the call fails if the output is also an input.

### Parameters

* `input`: PMTiles archive of vector tiles.
* `output`: GeoParquet file to write.
* `min_zoom`: Coarsest zoom to decode, or `None` for the archive's coarsest.
* `max_zoom`: Finest zoom to decode, or `None` for the archive's finest. Set both to one zoom to decode only that zoom.
* `layer`: Decode only this MVT layer, or `None` for every layer.

### Returns

[`DecodeReport`](#decodereport): Counts of tiles read and features written, with the layers and zooms found.

### Raises

* `ValueError`: `min_zoom` above `max_zoom`, an archive of raster tiles, or a property named like a provenance column.
* `RuntimeError`: Not a PMTiles archive, a damaged tile, or reading or writing failed.

### Example

```python
>>> report = decode(
...     "buildings.pmtiles", "decoded.parquet", min_zoom=10
... )
>>> report["layers"], report["zoom_range"]
(['overview'], (10, 10))
```

## `bake`

```python
bake(
    geoparquet: str,
    archive: str,
    output: str,
) -> BakeReport
```

Bake a PMTiles archive into a copy of a GeoParquet file.

The archive goes between the data and the footer, and the footer gains a `geo:pmtiles` entry that points at it. Nothing before the archive moves, so Parquet readers (DuckDB, GDAL, `pyarrow`) see the original GeoParquet, while `stats()`, `decode()`, and `serve()` read the tiles. Strip an existing valid archive before baking another. A stale `geo:pmtiles` entry is replaced. The archive is checked before writing. An unreadable or truncated archive raises an error and nothing is written. The output is overwritten if it exists. It may be `geoparquet` itself, but not `archive`.

### Parameters

* `geoparquet`: GeoParquet file to copy.
* `archive`: PMTiles archive or baked GeoParquet file. If baked, only its embedded archive is copied.
* `output`: GeoParquet file to write.

### Returns

[`BakeReport`](#bakereport): Where the archive sits in the output (`offset`, `length`), and the output's size.

### Raises

* `ValueError`: Not a GeoParquet file, a file that already holds a baked archive, or an output that is the archive.
* `RuntimeError`: Not a readable PMTiles archive, or reading or writing failed.

### Example

```python
>>> report = bake("buildings.parquet", "buildings.pmtiles", "baked.parquet")
>>> report["archive"]["offset"] > 0
True
```

## `strip`

```python
strip(
    baked: str,
    output: str,
) -> BakeReport
```

Remove the archive baked into a GeoParquet file.

Writes the bytes before the archive, then the footer without its `geo:pmtiles` entry. For a file `bake()` wrote, this restores the original file byte for byte when its key-value list header uses the shortest Thrift encoding, as Parquet writers do. The output is overwritten if it exists. It may be `baked` itself.

### Parameters

* `baked`: GeoParquet file that holds a baked archive.
* `output`: GeoParquet file to write.

### Returns

[`BakeReport`](#bakereport): Where the archive sat (`offset`, `length`), and the output's size.

### Raises

* `ValueError`: The file holds no baked archive, or its `geo:pmtiles` entry does not point at one.
* `RuntimeError`: Reading or writing failed.

### Example

```python
>>> _ = bake("buildings.parquet", "buildings.pmtiles", "baked.parquet")
>>> report = strip("baked.parquet", "plain.parquet")
>>> open("plain.parquet", "rb").read() == open("buildings.parquet", "rb").read()
True
```

## `validate`

```python
validate(
    file: str,
) -> ValidationReport
```

Check an overview file against the overview format specification.

### Parameters

* `file`: Overview file to check.

### Returns

[`ValidationReport`](#validationreport): Each check's result. Failed checks are reported without raising.

### Raises

* `RuntimeError`: The file is not readable Parquet.

### Example

```python
>>> validate("overview.parquet")["valid"]
True
```

## `stats`

```python
stats(
    archive: str,
    *,
    largest: int = 10,
    layers: bool = False,
) -> dict[str, Any]
```

Summarize tile sizes in a PMTiles archive.

Return the same dict as `tylertoo stats --json`. Tile sizes come from the archive directory alone and measure stored compressed bytes per addressed tile. Run members and deduplicated tiles each count individually.

### Parameters

* `archive`: PMTiles archive to summarize.
* `largest`: Number of largest tiles to return, or 0 for none. Defaults to 10.
* `layers`: Decode each distinct stored tile body once and include per-layer statistics. Defaults to `False`.

### Returns

`dict[str, Any]`: A dict with `per_zoom` entries containing `z`, `tile_count`, `total_bytes`, `mean_bytes`, `p50_bytes`, `p99_bytes`, and `max_bytes` for each zoom's tile count and stored-size statistics.

`largest` entries contain `z`, `x`, `y`, and `bytes`. They list tiles by stored size, largest first.

With `layers=True`, `per_layer` entries contain `z`, `layer`, `feature_count`, `bytes`, and `geometry_types` for each zoom and layer. `bytes` measures the layer's uncompressed encoded size. `geometry_types` counts features per `Point`, `LineString`, `Polygon`, or `Unknown`. These totals count each addressed tile. The dict omits `per_layer` otherwise.

### Raises

* `ConfigError`: An unknown keyword or a bad value.
* `RuntimeError`: Not a PMTiles archive, a damaged tile, a raster archive with `layers=True`, or reading failed.

### Example

```python
>>> report = stats("buildings.pmtiles", layers=True)
>>> report["per_layer"][0]["layer"]
'overview'
```

## `serve`

```python
serve(
    archive: str | os.PathLike[str] | Sequence[str | os.PathLike[str]],
    *,
    host: str = "127.0.0.1",
    port: int = 8080,
    cors: str | Sequence[str] = [],
) -> None
```

Serve PMTiles archives over HTTP with a map viewer.

Print the server URL and block until Ctrl-C, which raises `KeyboardInterrupt`. On a background thread it serves instead until the interpreter exits. The viewer at `/` handles MVT and MLT archives. It loads MapLibre GL JS from unpkg.com and needs internet access.

`/index.json` lists archive names. Each `{name}` is the archive's file stem. `/{name}.json` returns TileJSON. `/{name}/{z}/{x}/{y}` returns tiles, with HTTP 204 for absent tiles. `/{name}/metadata.json` returns archive metadata. `/{name}/stats.json` returns tile-size statistics. `/{name}.pmtiles` serves the archive with HTTP Range support. It honours `If-Match` and `If-Range` against its `ETag`. If a Range read detects the file being rewritten in place during the read, it returns HTTP 412 for requests with `If-Match` or `If-Range`, or HTTP 503 otherwise. A whole-file download caught by a rewrite is cut off before its `Content-Length`. Renaming another file over the path does not affect a download in progress.

At most 64 responses can be in flight at once. Further requests get HTTP 503 with `Retry-After: 1`.

`serve` returns HTTP 204 for missing tiles without scaling up a stored ancestor, so variable-depth archives (`variable_depth=True`) show holes below stopped tiles; `serve` warns when it opens one.

An archive rewritten on disk is reopened on the next request for it; if it does not reopen, requests for it return HTTP 503 until it does.

### Parameters

* `archive`: One PMTiles path or a list of paths, with distinct file stems.
* `host`: Address to bind. Defaults to `"127.0.0.1"` (local access only). Use `"0.0.0.0"` or another address to expose it to the network.
* `port`: Port to listen on. Defaults to 8080. Use 0 to pick a free port.
* `cors`: Allow pages from these origins to read responses. Use `cors="https://pmtiles.io"` for one exact origin, a list of origin strings for multiple origins, or `cors="*"` for any origin. With no `cors`, no Access-Control headers are sent, so pages on other origins cannot read the archives. The built-in viewer is same-origin and needs none.

### Returns

`None`: `None` when the server stops.

### Raises

* `ConfigError`: An unknown keyword, a bad option value, an empty archive list, a path without a UTF-8 file stem, repeated file stems, or an archive named `index`.
* `RuntimeError`: An archive could not be opened, the address could not be bound, or the listening socket failed.
* `KeyboardInterrupt`: Ctrl-C stops the server.

### Example

```python
>>> serve("buildings.pmtiles", port=0)  # Blocks until Ctrl-C.
```

## `convert`

```python
convert(
    input: str,
    output: str,
    min_zoom: int = 0,
    max_zoom: int | str = "auto",
    layer_name: str | None = None,
    tile_size_limit: int | Literal['auto'] | None = "auto",
    simple_clip_fastpath: bool = True,
    feature_order: Literal['input'] | str = "input",
    spill_dir: str | os.PathLike[str] | None = None,
    *,
    layer_column: str | None = None,
    bands: Sequence[str] | None = None,
    include_properties: Sequence[str] | None = None,
    exclude_properties: Sequence[str] | None = None,
    exclude_all_properties: bool = False,
    size_valve: Literal['merge', 'drop'] = "merge",
    valve_scope: Literal['smooth', 'tile', 'zoom'] = "smooth",
    valve_max_step: float = 2.0,
    max_compressed_tile_size: int | Literal['auto'] | None = "auto",
    max_zoom_simplify_factor: float | None = None,
    variable_depth: bool = False,
    gsds: Sequence[float] | None = None,
    bbox: tuple[float, float, float, float] | None = None,
    mask: str | os.PathLike[str] | _Geometry | None = None,
    name: str | None = None,
    description: str | None = None,
    attribution: str | None = None,
    tile_buffer: int = 5,
    extent: int = 4096,
    partition_wave: int = 0,
    feature_id: str | None = None,
    string_properties: Sequence[str] | None = None,
    property_min_zooms: Sequence[str] | None = None,
    keep_overview: str | os.PathLike[str] | None = None,
    bake: str | os.PathLike[str] | None = None,
    temp_compression: Literal['lz4', 'zstd'] = "lz4",
    tile_range: str | None = None,
    gsd_base: float = 1024.0,
    sort_key: str | None = None,
    magnitude_ladder: str | None = None,
    ladder_step: int = 1,
    entry_zoom: str | None = None,
    sort_direction: Literal['desc', 'asc'] = "desc",
    class_rank_column: str | None = None,
    class_ranks: dict[str, float] | None = None,
    class_rank_unknown: float | None = None,
    no_auto_rank: bool = False,
    preset: Literal['tippecanoe'] | None = None,
    verbatim: bool = False,
    simplify_factor: float | None = None,
    collapse: bool = False,
    collapse_square: bool = False,
    no_collapse: bool = False,
    no_simplification_of_shared_nodes: bool = False,
    representation: str | None = None,
    cascade: bool = True,
    point_thinning: float | None = None,
    line_thinning: float | None = None,
    polygon_thinning: float | None = None,
    line_visibility: float | None = None,
    polygon_visibility: float | None = None,
    drop_rate: float = 1.75,
    drop_tile_target: int = 4000,
    drop_gamma: float = 1.0,
    density_drop: bool | None = None,
    drop_lines: bool = False,
    drop_polygons: bool = False,
    cluster: bool = False,
    accumulate_attributes: dict[str, Literal['sum', 'max', 'min', 'mean']] | None = None,
    cluster_categories: str | None = None,
    coalesce_lines: bool | None = None,
    coalesce_snap: float = 0.0,
    coalesce_junction_angle: float = 60.0,
    coalesce_max_level_rows: int | None = None,
    row_group_size: int = 10_000,
    row_group_size_policy: Literal['constant', 'zoom-scaled'] = "constant",
    full_column_stats: bool = False,
    read_batch_size: int = 8192,
    filter: str | None = None,
    profile: Literal['auto', 'speed', 'bounded'] = "auto",
    workers: int | None = None,
    memory_limit: int | None = None,
    in_flight_batches: int = 0,
    read_workers: int = 0,
    shards: int | None = None,
    pivot: int = 6,
    shard_dir: str | os.PathLike[str] | None = None,
    shard_prepare: bool = False,
    save_plan: str | os.PathLike[str] | None = None,
    plan: str | os.PathLike[str] | None = None,
    tile_format: Literal['mvt', 'mlt'] = "mvt",
    mlt_profile: Literal['web', 'native', 'min-size', 'diffable', 'fast-encoding'] = "web",
    remote_staging: Literal['auto', 'full', 'rolling'] = "auto",
) -> ConvertReport | LayeredConvertReport | ShardedConvertReport | PreparedShards
```

Convert GeoParquet to PMTiles in one call, like `tylertoo tiles`.

Runs the same core facade as `tylertoo tiles`, with the same options and defaults, so the chain — the removed-after-export intermediate overview, its free-space preflight, the option rules, and the declared zoom range — matches the CLI. `overview()` followed by `export_pmtiles()` is the same chain in two steps. Use `shards` for a build you can resume after failure. `--shard` and `--plan-only` have no keyword: use `python -m tylertoo`.

### Parameters

* `input`: See `overview()`. First write in-memory data (DuckDB, Polars, PyArrow, or GeoPandas) to a GeoParquet file using `gpio` or DuckDB `COPY (... ORDER BY ST_Hilbert(...)) TO 'x.parquet'`.
* `output`: PMTiles archive to write.
* `min_zoom`: See `overview()`.
* `max_zoom`: Finest zoom. Defaults to `"auto"`; see `overview()` for how it chooses a zoom. With `entry_zoom`, `representation`, `magnitude_ladder`, `tile_range`, or `preset="tippecanoe"`, defaults to 14. Ignored with `gsds`. With no signal (one location or only empty geometry), warns and uses 14.
* `layer_name`: MVT layer name, or `None` for the input's file stem.
* `tile_size_limit`: See `export_pmtiles()`. `"auto"` is no limit with `verbatim`.
* `simple_clip_fastpath`: See `export_pmtiles()`.
* `feature_order`: See `export_pmtiles()`. If your tiles would lack the property, `convert()` raises `ValueError` before conversion, except it checks `COL:value` counts from `cluster_categories` after conversion because their labels come from the data.
* `spill_dir`: Scratch directory for the intermediate overview and the export's spill (the CLI's `--spill-dir`). Without this, the intermediate goes to `$TMPDIR`, then the output's directory. Set it when `$TMPDIR` is small or a tmpfs. Before reading, a `UserWarning` reports space shortages for staged input and staged layers only. After pass 1, space shortages for the intermediate overview and pass-2 spill are logged as warnings by `tylertoo_core` during the run (with a recheck when pass 2 measures the selected properties), appear in the report as `disk_shortage` diagnostics, and are raised as a `UserWarning` once the run succeeds.
* `layer_column`: Put each feature in the layer named by its value in this column (the CLI's `--layer-column`), and null or blank values in `"_unknown"`. The column is not written as a property. Thinning uses each layer's own overview. The size caps apply to the joined tile, with one size valve across source layers. Tiles still over a cap are kept with a warning and counted once in the report. Excludes `layer_name`, `keep_overview` and `variable_depth`. At most 64 layers.
* `bands`: The CLI's `--band`, a list of "LO-HI:KIND" strings. Ranges are inclusive; use "Z:KIND" for one zoom. Kinds `geom`, `point` and `square` draw features; `grid`, `h3`, `s2` and `a5` draw occupied grid cells. Cells and features share one tiles layer. Cells carry `cell` (the cell id), `point_count` (features counted by centroid) and per-cell totals. `accumulate_attributes` and `cluster_categories` total into cells without `cluster`. Requires at least one feature band, with contiguous ranges. No overlaps. Uncovered zooms are empty, with a warning. Excludes `min_zoom`, `max_zoom`, `gsds` and `representation`.
* `include_properties`: See `overview()`.
* `exclude_properties`: See `overview()`.
* `exclude_all_properties`: See `overview()`.
* `size_valve`: See `export_pmtiles()`.
* `valve_scope`: See `export_pmtiles()`.
* `valve_max_step`: See `export_pmtiles()`.
* `max_compressed_tile_size`: See `export_pmtiles()`. `"auto"` is no limit with `verbatim`.
* `max_zoom_simplify_factor`: See `export_pmtiles()`.
* `variable_depth`: See `export_pmtiles()`.
* `gsds`: See `overview()`.
* `bbox`: See `overview()`.
* `mask`: See `overview()`.
* `name`: See `export_pmtiles()`.
* `description`: See `export_pmtiles()`.
* `attribution`: See `export_pmtiles()`.
* `tile_buffer`: See `export_pmtiles()`.
* `extent`: See `export_pmtiles()`.
* `partition_wave`: See `export_pmtiles()`.
* `feature_id`: See `export_pmtiles()`.
* `string_properties`: See `export_pmtiles()`.
* `property_min_zooms`: See `export_pmtiles()`.
* `keep_overview`: Keep the overview file at this path instead of removing it: each feature once, with its source geometry and its geometry at every zoom. Its directory must exist.
* `bake`: Also write a copy of the input with the archive baked in at this path (see `bake()`). Needs a single local input file.
* `temp_compression`: Compression of the temporary intermediate overview, `"lz4"` (default) or `"zstd"`. Choose the codec for your temporary storage. No effect with `keep_overview`, whose file is always ZSTD.
* `tile_range`: See `export_pmtiles()`.
* `gsd_base`: See `overview()`.
* `sort_key`: See `overview()`.
* `magnitude_ladder`: See `overview()`.
* `ladder_step`: See `overview()`.
* `entry_zoom`: See `overview()`.
* `sort_direction`: See `overview()`.
* `class_rank_column`: See `overview()`.
* `class_ranks`: See `overview()`.
* `class_rank_unknown`: See `overview()`.
* `no_auto_rank`: See `overview()`.
* `preset`: See `overview()`. `"tippecanoe"` also sets the `export_pmtiles()` defaults that `preset` sets there.
* `verbatim`: See `overview()`. Also turns both tile size limits off unless you pass them.
* `simplify_factor`: See `overview()`.
* `collapse`: See `overview()`.
* `collapse_square`: See `overview()`.
* `no_collapse`: See `overview()`.
* `no_simplification_of_shared_nodes`: See `overview()`. `convert()` also keeps the pins at the finest zoom when `max_zoom_simplify_factor` simplifies polygons.
* `representation`: See `overview()`.
* `cascade`: See `overview()`.
* `point_thinning`: See `overview()`.
* `line_thinning`: See `overview()`.
* `polygon_thinning`: See `overview()`.
* `line_visibility`: See `overview()`.
* `polygon_visibility`: See `overview()`.
* `drop_rate`: See `overview()`.
* `drop_tile_target`: See `overview()`.
* `drop_gamma`: See `overview()`.
* `density_drop`: See `overview()`.
* `drop_lines`: See `overview()`.
* `drop_polygons`: See `overview()`.
* `cluster`: See `overview()`.
* `accumulate_attributes`: See `overview()`.
* `cluster_categories`: See `overview()`.
* `coalesce_lines`: See `overview()`.
* `coalesce_snap`: See `overview()`.
* `coalesce_junction_angle`: See `overview()`.
* `coalesce_max_level_rows`: `None` allows up to 10,000,000 candidate lines or less when memory is short; 2,000,000 with `profile="bounded"`. `profile="speed"` skips the memory check. A value sets the only limits, regardless of memory. See `overview()` for geometry limits and saved-plan behavior.
* `row_group_size`: See `overview()`.
* `row_group_size_policy`: See `overview()`.
* `full_column_stats`: See `overview()`.
* `read_batch_size`: See `overview()`.
* `filter`: See `overview()`.
* `profile`: See `overview()`.
* `workers`: See `overview()`.
* `memory_limit`: See `overview()`.
* `in_flight_batches`: See `overview()`.
* `read_workers`: See `overview()`.
* `shards`: Number of data shards. Builds the same tiles as a run without it: a coarse job, data shards, then a merge. Use it to resume after failure: run the same call again to keep finished jobs and run the rest. An ordinary run is faster on one machine. Up to four shards run as separate processes, dividing cores and memory. A signed input URL with a query is refused; use `python -m tylertoo` with `--files-from`.
* `pivot`: First zoom of the data shards, or 6. Requires `shards`. Must be above `min_zoom` and at most the finest zoom. The coarse job builds lower zooms and the plan.
* `shard_dir`: Build directory for `shards`, or the output path plus `.build`. Removed after writing the output. A directory for different input, options, or tylertoo version is refused.
* `shard_prepare`: Write the build directory and stop, so that a cluster can run the jobs with `shard_job()`. Requires `shards`. Put the build directory, input, and output on storage every job can reach. Defaults to `False`.
* `save_plan`: See `overview()`. With `layer_column`, writes a directory holding each layer's rows and plan. Allow disk for a copy of the selected input. Data shards need it on shared storage. You can move or rename the directory.
* `plan`: See `overview()`. With `layer_column`, reads the directory that `save_plan` writes. `overview()` does not read it.
* `tile_format`: See `export_pmtiles()`.
* `mlt_profile`: See `export_pmtiles()`.

### Returns

`ConvertReport | LayeredConvertReport | ShardedConvertReport | PreparedShards`: Both halves' reports, keyed `"convert"` and `"export"` like the CLI's `tiles --report` JSON. With `layer_column`, a `LayeredConvertReport` holding one such report per layer. With `shards`, a `ShardedConvertReport`: `jobs` holds the coarse job first, then the data shards, with each job's `job`, `tiles`, `duration_secs`, and `diagnostics`. A job finished by an earlier run reports what it did then. `merge` holds the merge report; `duration_secs` measures this call. With `shard_prepare`, a `PreparedShards` with the build directory and its jobs.

### Raises

* `ConfigError`: Invalid or conflicting options, refused before any input is read. Also raised for a refused sharded build directory.
* `ValueError`: A missing or mistyped column, or a property selection the input cannot satisfy.
* `MemoryError`: Too little memory for this input.
* `RuntimeError`: Conversion, export, a data shard, or the merge failed. Finished shard jobs are kept; run the same call again to build only the rest.

### Example

```python
>>> report = convert(
...     "buildings.parquet", "out.pmtiles", max_zoom=10
... )
>>> sorted(report)
['convert', 'export']
```

## `shard_job`

```python
shard_job(
    dir: str | os.PathLike[str],
    job: str,
    *,
    workers: int | None = None,
    memory_limit: int | None = None,
) -> ShardJobReport | ShardMergeReport
```

Run one job of a prepared sharded build.

Prepare the build with `convert(shards=N, shard_prepare=True)`. Run `"coarse"` first, then the data shards in any order, then `"merge"`. A coarse job or data shard that has already finished does nothing. The merge removes the build directory, so it runs once. The build directory, the input, and the output must be on storage that every job can reach.

### Parameters

* `dir`: Build directory.
* `job`: `"coarse"`, a data shard such as `"shard-0000"` or its index `"0"`, or `"merge"`. `PreparedShards` lists them.
* `workers`: Worker threads for this job. By default, the build's own setting.
* `memory_limit`: Memory limit for this job, in bytes. By default, the build's own setting.

### Returns

`ShardJobReport | ShardMergeReport`: A `ShardJobReport`, or a `ShardMergeReport` for the merge.

### Raises

* `ConfigError`: An unknown keyword or job, a bad value, or a directory that holds no build of this tylertoo version.
* `RuntimeError`: The job failed, or one that must come first has not finished.

### Example

```python
>>> build = convert("in.parquet", "out.pmtiles", shards=4, shard_prepare=True)
>>> for job in build["jobs"]:
...     report = shard_job(build["dir"], job)
```

## Report types

### `OverviewReport`

Overview output counts, sizes, and input diagnostics.

```python
class OverviewReport(TypedDict):
    diagnostics: list[Diagnostic]
    source_losses: list[SourceLoss] | SpilledSourceLosses
    input_rows: int
    source_row_ranges: list[tuple[int, int]]
    levels: list[LevelReport]
    skipped_empty_levels: list[SkippedLevel]
    input_features: int
    drawn_features: int
    total_vertices: int
    total_compressed_bytes: int
    row_groups_total: int
    row_groups_read: int
    antimeridian_suspect_features: int
    out_of_range_features: int
    unprojectable_features: int
    crs_assumed_wgs84: bool
    geo_version: GeoVersion
    out_of_range_exemplars: list[OutOfRangeExemplar]
    wrapped_features: int
    duration_secs: float
    remote_fetch: RemoteFetch | None
    effective_max_row_group_size: int | None
```

* `drawn_features`: Features that draw at each level, summed over the levels. The file holds each feature once.
* `total_compressed_bytes`: Compressed size of all the output's columns.
* `skipped_empty_levels`: Planned levels with nothing visible.
* `row_groups_read`: Row groups selected by `bbox` and `filter`.
* `antimeridian_suspect_features`: Features wider than 180° of longitude, usually a broken antimeridian crossing.
* `out_of_range_features`: Features dropped or clipped because their coordinates are outside the valid range. Longitude past ±180° but within ±540° wraps and is not counted. For EPSG:3857, y is valid up to 89.9° latitude.
* `unprojectable_features`: Features beyond ±85.05° latitude, which Web Mercator cannot tile.
* `wrapped_features`: Features past ±180° longitude but within ±540°, drawn wrapped across the antimeridian. Expected for 0..360 data; otherwise the declared CRS may be wrong. Not a loss.
* `crs_assumed_wgs84`: True when the input declared no CRS and lon/lat WGS84 was assumed. If the coordinates are not lon/lat degrees, the output is misplaced.
* `geo_version`: The input's GeoParquet version across all its files: `{"status": "known", "version": "1.1.0"}` (every file declares it, a major tylertoo reads: 1.x, 2.x); `"unknown"` (same shape, an unreadable major, so metadata may be misread); `"missing"` (no `version` key); or `"mixed"` with `version` a list of the distinct versions (`None` for a file with none). Anything but "known" also logged a warning.
* `effective_max_row_group_size`: The row-group cap actually used, when it had to be raised above `row_group_size` to keep the file under Parquet's row-group limit. None otherwise.

### `Diagnostic`

One typed diagnostic aggregated by the core operation.

```python
class Diagnostic(TypedDict):
    diagnostics: NotRequired[list[Diagnostic]]
    exemplars: NotRequired[list[OutOfRangeExemplar]]
    context: NotRequired[dict[str, Any] | None]
    repair_kind: NotRequired[str]
    cap: NotRequired[int]
    name: NotRequired[str]
    data_type: NotRequired[str]
    reason: NotRequired[dict[str, Any]]
    machine: NotRequired[int | None]
    limit: NotRequired[int]
    input: NotRequired[str]
    total: NotRequired[int]
    levels: NotRequired[list[int]]
    zooms: NotRequired[list[int]]
    gsd_min: NotRequired[float]
    gsd_max: NotRequired[float]
    input_features: NotRequired[int]
    first_written_gsd: NotRequired[float]
    first_written_zoom: NotRequired[int | None]
    largest: NotRequired[list[dict[str, int]]]
    merged_tiles: NotRequired[int]
    kind: str
    count: int
```

### `SourceLoss`

An absent source row, with its optional exported MVT feature ID.

```python
class SourceLoss(TypedDict):
    id: int
    feature_id: int | None
    zoom: int | None
    cause: str
```

### `SpilledSourceLosses`

An exact loss report that exceeds the Python memory allowance.

`count` is the number of losses. `path` names a JSON Lines file with one SourceLoss per line, in zoom and source-row order. It uses `spill_dir` when supplied and survives the call. The caller owns the file and must delete it after reading. The path is a native filesystem string, preserving non-UTF-8 bytes with surrogate escapes on Linux. Failed calls clean up undelivered report files. Small reports retain list[SourceLoss].

```python
class SpilledSourceLosses(TypedDict):
    count: int
    path: str
```

### `LevelReport`

Counts and sizes for one overview level.

```python
class LevelReport(TypedDict):
    level: int
    gsd: float
    zoom: int | None
    feature_count: int
    vertex_count: int
    uncompressed_bytes: int
    compressed_bytes: int
```

* `level`: Position among the levels that draw something, from 0, the coarsest.
* `feature_count`: Features that draw at this level.
* `vertex_count`: Vertices of their geometries at this level.
* `uncompressed_bytes`: Size of the level's own columns: its geometry and per-level values.
* `compressed_bytes`: Compressed size of the same columns.

### `SkippedLevel`

A planned level omitted because no features are visible.

```python
class SkippedLevel(TypedDict):
    planned_level: int
    gsd: float
    zoom: int | None
```

### `OutOfRangeExemplar`

Input location of a feature with out-of-range coordinates.

```python
class OutOfRangeExemplar(TypedDict):
    part: int | None
    row: int
    axis: Literal['lon', 'lat', 'x', 'y']
    value: float
```

* `part`: Input file index, or `None` for a single file.
* `axis`: `"x"` and `"y"` indicate Web Mercator (`EPSG:3857`) input.

### `RemoteFetch`

Network traffic for a remote input.

```python
class RemoteFetch(TypedDict):
    requests: int
    bytes_fetched: int
    object_size: int
```

### `ExportReport`

Exported tile counts and encoding diagnostics.

```python
class ExportReport(TypedDict):
    diagnostics: list[Diagnostic]
    source_losses: list[SourceLoss] | SpilledSourceLosses
    min_zoom: int
    max_zoom: int
    zooms: list[ZoomReport]
    total_tiles: int
    total_tile_features: int
    oversized_tiles: int
    over_limit_tiles: int
    merged_features: int
    valve_dropped_features: int
    encode_dropped_features: int
    encode_quantized_features: int
    skipped_property_columns: list[SkippedPropertyColumn]
    duration_secs: float
    variable_depth: VariableDepthReport | None
```

* `oversized_tiles`: Tiles that exceeded a size limit and triggered size reduction. The build prints one line with the features joined and left out, and options to keep more.
* `over_limit_tiles`: Tiles the size valve could not bring under the limit; written as is. Unlike `oversized_tiles`, counts tiles still over the limit, not all tiles that triggered size reduction. The report prints one summary line for these tiles; its `tiles_over_limit` diagnostic lists the largest ten (`z`, `x`, `y`, compressed `bytes`) under `largest`. Under `size_valve="merge"`, in a tile of lines or polygons, only a lone feature still over the cap at the extent floor is written over it, with a warning. Merged features are never split into their sources. `merged_tiles` counts tiles whose lone survivor is merged.
* `merged_features`: Tile features absorbed into surviving groups (`size_valve="merge"`). Groups join nearby lines or polygons with similar values and keep one member's ID and columns. Always 0 with `size_valve="drop"`.
* `valve_dropped_features`: Tile features dropped to fit a size limit, including sources carried by dropped merges. The merge valve drops features only when joining, a coarser grid, and dissolving polygon borders do not suffice.
* `encode_dropped_features`: Features removed by clipping. A nonzero count logs a warning for lost content.
* `encode_quantized_features`: Features that collapsed at the tile extent, usually harmless edge slivers.
* `skipped_property_columns`: Columns MVT cannot encode, such as binary. Struct, list, and map columns become JSON strings.
* `variable_depth`: The `variable_depth=True` summary; None otherwise.

### `ZoomReport`

Tile and feature counts for one exported zoom.

```python
class ZoomReport(TypedDict):
    zoom: int
    level: int
    level_feature_count: int
    tile_count: int
    tile_feature_count: int
    oversized_tiles: int
    over_limit_tiles: int
    encode_dropped_features: int
    encode_quantized_features: int
    merged_features: int
    valve_dropped_features: int
    max_valve_passes: int
    valve_passes: int
    stopped_tiles: int
    reduced_extent_tiles: int
    min_reduced_extent: int | None
    dropped_merged_features: int
    dropped_merged_sources: int
```

* `reduced_extent_tiles`: Tiles drawn on a coarser grid by the merge valve.
* `min_reduced_extent`: Coarsest grid used for those tiles; None otherwise.
* `dropped_merged_features`: Whole merged features shed at the extent floor.
* `dropped_merged_sources`: Source features carried by those dropped merges, also counted in `valve_dropped_features`.
* `stopped_tiles`: Tiles at this zoom that end their branch, with nothing stored below (`variable_depth=True`); 0 otherwise.

### `SkippedPropertyColumn`

A property column omitted because MVT cannot encode its type.

```python
class SkippedPropertyColumn(TypedDict):
    name: str
    data_type: str
```

### `VariableDepthReport`

How a `variable_depth=True` export stopped branches.

```python
class VariableDepthReport(TypedDict):
    canonical_max_zoom: int
    stored_max_zoom: int | None
    probed_tiles: int
    stopped_tiles: int
```

* `canonical_max_zoom`: The finest level's zoom, which every stopped tile keeps the precision of.
* `stored_max_zoom`: The deepest zoom holding a tile, the PMTiles header's max zoom.
* `probed_tiles`: Tiles tested against both size caps.
* `stopped_tiles`: Probed tiles that fit, and end their branch.

### `PyramidReport`

What `pyramid()` merged.

```python
class PyramidReport(TypedDict):
    diagnostics: list[Diagnostic]
    total_tiles: int
    bands: list[PyramidBandReport]
    skipped_tiles: int
    bands_without_bounds: list[str]
    metadata: PublicationMetadata
    metadata_conflicts: list[str]
    bands_without_metadata: list[str]
```

* `bands`: One entry per band, by zoom range, coarsest first.
* `skipped_tiles`: Tiles in a pre-tiled band at zooms outside its declared range, and so left out. Expected when one archive is split across several bands.
* `bands_without_bounds`: Bands whose archive declared no bounds, and so did not widen the merged archive's bounds.
* `metadata`: The `name`, `description` and `attribution` written: the keywords, over what the PMTiles bands carry.
* `metadata_conflicts`: Fields (`"name"`, `"description"`) the PMTiles bands disagreed on, and so left out.
* `bands_without_metadata`: PMTiles bands whose metadata is not valid JSON, and so passed on no credit.

### `PyramidBandReport`

Tiles one band contributed to a pyramid.

```python
class PyramidBandReport(TypedDict):
    layer: str
    min_zoom: int
    max_zoom: int
    tiles: int
```

### `PublicationMetadata`

An archive's `name`, `description` and `attribution`.

```python
class PublicationMetadata(TypedDict):
    name: str | None
    description: str | None
    attribution: str | None
```

* `name`: The tileset name, or `None` when the archive has none.
* `description`: The description, or `None`.
* `attribution`: The attribution text or HTML, or `None`.

### `DecodeReport`

What `decode()` read and wrote.

```python
class DecodeReport(TypedDict):
    tiles_read: int
    features_written: int
    features_skipped: int
    layers: list[str]
    zoom_range: tuple[int, int] | None
    elapsed_secs: float
```

* `tiles_read`: Tiles read, after the zoom filter.
* `features_written`: Feature rows written.
* `features_skipped`: Features whose geometry decoded to nothing, such as a polygon collapsed at the tile extent.
* `layers`: MVT layers read, after the layer filter, sorted.
* `zoom_range`: Coarsest and finest zoom written, or `None` when no feature matched the filters.
* `elapsed_secs`: Wall-clock seconds.

### `BakeReport`

What `bake()` or `strip()` wrote.

```python
class BakeReport(TypedDict):
    archive: BakedArchive
    output_bytes: int
```

* `archive`: The archive baked in, or removed.
* `output_bytes`: The output file's size in bytes.

### `BakedArchive`

Where a baked archive sits in its GeoParquet file.

```python
class BakedArchive(TypedDict):
    offset: int
    length: int
```

* `offset`: The archive's first byte, from the start of the file.
* `length`: The archive's size in bytes.

### `ValidationReport`

Validation results for an overview file.

```python
class ValidationReport(TypedDict):
    valid: bool
    checks: list[ValidationCheck]
```

* `valid`: `True` when every check passed.

### `ValidationCheck`

The result of one conformance check.

```python
class ValidationCheck(TypedDict):
    name: str
    passed: bool
    message: str
```

### `ConvertReport`

The combined report of a one-shot `convert()` run.

Both halves of the chain, keyed like the CLI's `tiles --report` JSON: the overview conversion and the PMTiles export.

```python
class ConvertReport(TypedDict):
    convert: OverviewReport
    export: ExportReport
```

### `LayeredConvertReport`

The report of a `convert(layer_column=...)` run.

```python
class LayeredConvertReport(TypedDict):
    layer_column: str
    layers: list[LayerReport]
    empty_layers: list[str]
    filtered_rows: int
    total_tiles: int
    diagnostics: list[Diagnostic]
```

* `layer_column`: The column the features were routed by.
* `layers`: One report per layer that has tiles, by layer name.
* `empty_layers`: Layers whose features all generalized or filtered away, left out of the archive.
* `filtered_rows`: Input rows `filter` or `bbox` dropped before the split, in no layer.
* `total_tiles`: Distinct tiles in the merged archive.
* `diagnostics`: The merge's own diagnostics, and those of the layers in `empty_layers`.

### `LayerReport`

One layer of a `convert(layer_column=...)` run.

```python
class LayerReport(TypedDict):
    layer: str
    input_rows: int
    convert: OverviewReport
    export: ExportReport
```

* `layer`: The MVT layer name: the column's trimmed value, or `"_unknown"` for null and blank values.
* `input_rows`: Input rows routed to this layer, after `filter` and `bbox`. Row numbers in the layer's reports count these rows, in input order.
* `convert`: The layer's overview conversion.
* `export`: The layer's PMTiles export.

### `ShardedConvertReport`

The report of a `convert(shards=...)` run.

```python
class ShardedConvertReport(TypedDict):
    jobs: list[ShardJobReport]
    merge: ShardMergeReport
    diagnostics: list[Diagnostic]
    duration_secs: float
```

* `jobs`: Coarse job first, then data shards in index order. Jobs finished by an earlier run report what they did then.
* `merge`: Merge report, with the output's tile counts.
* `diagnostics`: Combined job warnings and counters.
* `duration_secs`: Wall-clock seconds for this call.

### `ShardJobReport`

One job of a `convert(shards=...)` run.

```python
class ShardJobReport(TypedDict):
    job: str
    tiles: int
    duration_secs: float
    diagnostics: list[Diagnostic]
```

* `job`: `"coarse"`, or `"shard-"` followed by the shard's index.
* `tiles`: Tiles in the job's archive.
* `duration_secs`: Wall-clock seconds in the run that built this job.
* `diagnostics`: The job's warnings and counters.

### `ShardMergeReport`

The merge of a `convert(shards=...)` run.

```python
class ShardMergeReport(TypedDict):
    inputs: int
    tiles_total: int
    per_zoom_tile_counts: dict[int, int]
    min_zoom: int
    max_zoom: int
    unique_tiles: int
    bytes_written: int
    inputs_without_bounds: list[str]
    metadata: PublicationMetadata
    metadata_conflicts: list[str]
    inputs_without_metadata: list[str]
    duration_secs: float
```

* `inputs`: Number of archives merged.
* `tiles_total`: Tiles in the output, counting each tile location.
* `per_zoom_tile_counts`: Tile counts keyed by zoom.
* `min_zoom`: Coarsest zoom declared by inputs that hold tiles.
* `max_zoom`: Finest zoom declared by inputs that hold tiles.
* `unique_tiles`: Distinct tile bodies written.
* `bytes_written`: Bytes of tile data in the output.
* `inputs_without_bounds`: Inputs with no usable bounds, excluded from the output's bounds.
* `metadata`: Publication metadata written to the output.
* `metadata_conflicts`: Name or description fields that inputs disagree on, left out of the output.
* `inputs_without_metadata`: Inputs with absent or invalid JSON metadata, which pass on no credit.
* `duration_secs`: Wall-clock seconds for the merge.

### `PreparedShards`

What `convert(shard_prepare=True)` prepared.

```python
class PreparedShards(TypedDict):
    dir: str
    jobs: list[str]
```

* `dir`: Path of the build directory.
* `jobs`: Jobs to pass to `shard_job()`: the coarse job, the data shards, then the merge.

## Errors

### `ConfigError`

```python
class ConfigError(ValueError)
```

An option value or combination refused before any input is read. The rules are the core library's, the same ones the CLI enforces.
