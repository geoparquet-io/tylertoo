# Tuning knobs

Use this page to choose what to change. The [CLI reference](cli.md) and
[Python reference](python.md) own the accepted values, limits, and defaults.
Check the result in your map style as well as the build report.
For the reasons behind the settings, see [How the defaults were chosen](defaults.md).

## How a level is built

A ground sample distance (GSD) sets the scale for each level. Choose a zoom
range with [`--min-zoom`](cli.md#option-min-zoom) and [`--max-zoom`](cli.md#option-max-zoom), or supply distances with [`--gsd`](cli.md#option-gsd).
For `tiles` and `convert()`, max zoom defaults to `auto`, which chooses
it from your data. Some options use a fixed zoom instead; see
[`--max-zoom`](cli.md#option-max-zoom) in the CLI reference.
With zoom-based levels, increasing [`--gsd-base`](cli.md#option-gsd-base) keeps more detail.

The build selects input rows, chooses features for each level, simplifies
geometry, and exports tiles. Selection changes which features can appear.
Simplification changes their shapes. The export size valve can change both.

An overview file stores each feature once, with its geometry at every zoom.
`--mode` is gone: one file serves every use, so drop the option.
See the [overview specification](../spec/overviews.md).

## Complete tiles or small tiles

Decide which information your map needs before adjusting individual knobs.

| If you need | Try | Trade-off |
| --- | --- | --- |
| A polygon coverage with connected borders | [`--no-simplification-of-shared-nodes`](cli.md#option-no-simplification-of-shared-nodes) | Extra work and memory to keep shared stretches aligned |
| Every selected feature and its source geometry | [`--verbatim`](cli.md#option-verbatim) | Dense tiles can become too large to serve |
| Fewer features at coarse scales | Thinning and the density budget | Some features disappear |
| Smaller tiles within a delivery limit | Tile caps and the size valve | Geometry or attributes can change |

Compare the finest level as well as coarse levels. A style that draws polygon
fills cannot draw polygons represented as points without a circle layer.
For compatibility choices, see the [tippecanoe guide](../guides/tippecanoe.md).

## More or fewer features at coarse zooms

[`--point-thinning`](cli.md#option-point-thinning), [`--line-thinning`](cli.md#option-line-thinning), and [`--polygon-thinning`](cli.md#option-polygon-thinning) control the
selection grid for each geometry type. Line thinning is off by default.
Larger cells keep fewer winners.
Polygon thinning can remove a nested polygon whose center shares another
polygon's cell. If every administrative area must remain, avoid thinning
polygons to reduce tile bytes.

[`--line-visibility`](cli.md#option-line-visibility) and [`--polygon-visibility`](cli.md#option-polygon-visibility) compare bounding-box diagonals
with the level's GSD. Lower a gate if small features disappear too early.
Polygons rejected by the gate can contribute collapse squares, so lowering
it does not necessarily add more visible area.

The density budget selects points after thinning. [`--drop-lines`](cli.md#option-drop-lines) and
[`--drop-polygons`](cli.md#option-drop-polygons) extend it to those geometry types. Dropping polygons can
open holes in a coverage. [`--no-density-drop`](cli.md#option-no-density-drop) disables the budget.
If points crowd the middle zooms, increase [`--drop-rate`](cli.md#option-drop-rate). The budget stops
once the busiest tile of a zoom is down to [`--drop-tile-target`](cli.md#option-drop-tile-target), so
lower that too if the map stays crowded, or raise it for fuller tiles. If sparse areas lose too many
points, increase [`--drop-gamma`](cli.md#option-drop-gamma) to protect them.

### Ranking and entry zooms

Use [`--sort-key`](cli.md#option-sort-key) with [`--sort-direction`](cli.md#option-sort-direction) to choose the winner of a cell by a
numeric property. Use [`--class-rank`](cli.md#option-class-rank) for categorical priorities; in Python,
pass `class_rank_column=`, `class_ranks=`, and `class_rank_unknown=` instead.
[`--no-auto-rank`](cli.md#option-no-auto-rank) disables built-in ranking
for recognized schemas.

Use [`--magnitude-ladder`](cli.md#option-magnitude-ladder) with [`--ladder-step`](cli.md#option-ladder-step) when property values should
enter at successive zooms. Use [`--entry-zoom`](cli.md#option-entry-zoom) when you need explicit entry
zooms per value. These features skip the visibility gate and cell thinning,
so check that the result still fits your tile budget. The density budget can
still drop them unless `--sort-key` ranks on the same column.

## Geometry detail

Lower [`--simplify-factor`](cli.md#option-simplify-factor) if coarse outlines lose detail.
Without a factor, polygons keep more detail than lines.
A factor you pass applies to every type. Higher values
remove more vertices. [`--no-cascade`](cli.md#option-no-cascade) simplifies each level from the source
rather than the next finer level, at the cost of more work.

For shared borders, use [`--no-simplification-of-shared-nodes`](cli.md#option-no-simplification-of-shared-nodes). Lowering the
tolerance alone does not make neighboring polygons simplify identically.
[`--max-zoom-simplify-factor`](cli.md#option-max-zoom-simplify-factor) controls a separate export step at the finest
level. It leaves the overview file unchanged; independent polygon
simplification can separate shared borders.

### Collapse and representation

Collapse squares preserve an approximation of the area of small polygons.
[`--collapse-square`](cli.md#option-collapse-square) requests squares explicitly. [`--collapse`](cli.md#option-collapse) requests
representative points, which need a point style. Add `--polygon-visibility 0` to keep every small
polygon as a point when coarse zooms come out empty. [`--no-collapse`](cli.md#option-no-collapse) drops the
small polygons instead. Under an entry-zoom ladder, automatic collapse uses
points; an explicit square request keeps squares.

Use [`--representation`](cli.md#option-representation) to choose geometry, points, or squares by zoom band.
For a build that combines feature and cell representations, see
[Several layers](#several-layers).

[`--verbatim`](cli.md#option-verbatim) turns off generalization. Explicit tuning options override it.
If you need source features at the finest scale but generalized coarse
levels, adjust the individual controls rather than making everything verbatim.

## Tile size

[`--max-compressed-tile-size`](cli.md#option-max-compressed-tile-size) caps delivery bytes. [`--max-tile-size`](cli.md#option-max-tile-size) is the
raw-size backstop. With several layers, both apply to the joined tile.
If a cap is exceeded, [`--size-valve`](cli.md#option-size-valve) chooses merging or feature dropping.
Both remeasure the tile after each step. A tile that can't be made to fit is written over the cap, with a warning.
Point tiles always use dropping.

| Choice | You keep | You give up |
|---|---|---|
| `merge` (default) | Nearly all coverage. Nearby lines and polygons with similar column values join; large and overlapping shapes stay separate as far as space allows. | Some exact values and identities: each group keeps the ID and columns of one member, usually its most visible. More columns, especially unrelated ones, make values less exact. Dense tiles dissolve polygon borders, use a coarser grid, or drop features if needed. |
| `drop` | Each survivor's own shape, ID, and columns. Polygons and points thin evenly; smaller polygons go first in proportion to their size. Lines favor long connected roads across the tile and within each part. | Missing features leave gaps, so map counts and areas are too low. |

Choose `merge` for coverage or `drop` for exact values on surviving features.
The build prints a summary line with the number of features joined and left out, each counted
once in every tile that has it.
If the build reports tiles over the limit, try these changes in order:

- Raise [`--max-compressed-tile-size`](cli.md#option-max-compressed-tile-size) or [`--max-tile-size`](cli.md#option-max-tile-size) to keep more detail, at the cost of larger downloads.
- Use [`--exclude-property`](cli.md#option-exclude-property) or [`--include-property`](cli.md#option-include-property) to keep only the columns the map uses, or [`--property-min-zoom`](cli.md#option-property-min-zoom) to hide columns at low zooms. Tiles don't have the values you leave out.
- Raise [`--max-zoom`](cli.md#option-max-zoom) to split dense places over more tiles at the finest zoom, at the cost of more tiles and a larger archive.
- Simplify more, at the cost of shape detail: raise [`--simplify-factor`](cli.md#option-simplify-factor) for the zooms below the last, and [`--max-zoom-simplify-factor`](cli.md#option-max-zoom-simplify-factor) for the last one.
- Lower [`--extent`](cli.md#option-extent) for coarser coordinates: fewer bytes, but less exact shapes.
- Use [`--size-valve`](cli.md#option-size-valve) to choose what is lost: exact values and identities with `merge`, or whole features with `drop`.
- Use [`--valve-scope tile`](cli.md#option-valve-scope) to reduce only tiles over the limit, at the cost of visible steps in density next to them.

In the densest tiles, `merge` can show square edges and small gaps when the map is enlarged far past its last zoom;
raise [`--max-zoom`](cli.md#option-max-zoom) if people zoom in further.
On dense parcels, `drop` looks speckled. In a layer with both roads and points, it thins both.

[`--valve-scope`](cli.md#option-valve-scope) controls how far reductions spread beyond a dense tile.
With smooth scope, [`--valve-max-step`](cli.md#option-valve-max-step) controls the change between neighboring
tiles. If density changes look abrupt, reduce the step; inspect surrounding
tiles because the reduction can spread farther.

[`--tile-buffer`](cli.md#option-tile-buffer) extends geometry across seams. [`--extent`](cli.md#option-extent) controls coordinate
resolution inside a tile. Changing either can affect geometry and bytes.
[`--no-simple-clip-fastpath`](cli.md#option-no-simple-clip-fastpath) selects the full polygon overlay when you need
stable ring ordering across clipping paths.

Use [`--generate-variable-depth-tile-pyramid`](cli.md#option-generate-variable-depth-tile-pyramid) only if your server can find the
nearest ancestor when a tile is absent. Stop tiles carry finest-level features.

[`--tile-format`](cli.md#option-tile-format) chooses the encoding. For MLT, choose a compatible
[`--mlt-profile`](cli.md#option-mlt-profile) for your renderer. Check renderer support in the reference
before choosing a profile to reduce bytes.

## Points and lines

[`--cluster`](cli.md#option-cluster) combines points within a thinning cell and adds `point_count`.
Use [`--accumulate-attribute`](cli.md#option-accumulate-attribute) for numeric aggregates and [`--cluster-categories`](cli.md#option-cluster-categories)
for category counts. An integer `sum` is 64-bit, regardless of source width.
Integer sums are added exactly; if a sum does not fit its 64-bit type, the run
stops during overview creation and asks you to cast the column to DOUBLE.
The representative keeps its location and other attributes. Lines and polygons are not point clusters.

With `--cluster`, points hidden by tile size limits or smooth valve scope pass their `point_count`, accumulated attributes,
and category counts to a nearby point kept in the same layer. Each tile keeps at least one of its own points per layer that has one,
even if it exceeds its limit. At each zoom, `point_count` for points inside the tiles sums to the source point count,
plus one for each polygon drawn as a point;
exclude buffer copies of neighbors' points. A point at maximum zoom can have a count above 1; the overview file's finest
level still has 1. A joined mean is weighted by `point_count` and is approximate if the column has nulls or `point_count` is excluded.
If an integer sum exceeds its 64-bit type when joined during export, it is written as a double.
With `--point-thinning 0`, points omitted by the density budget are counted too.

Line coalescing joins touching lines of the same class. [`--coalesce-snap`](cli.md#option-coalesce-snap)
controls endpoint snapping; by default, only exactly equal endpoints join.
[`--coalesce-junction-angle`](cli.md#option-coalesce-junction-angle) lets chains
continue through a junction when the turn is small enough.
If unrelated roads join, reduce junction
continuation, or use [`--no-coalesce-lines`](cli.md#option-no-coalesce-lines).

[`--coalesce-max-level-rows`](cli.md#option-coalesce-max-level-rows) bounds the candidates held for chaining. Long
lines can reach its geometry-size guard before its row-count guard.
When unset, the limit also depends on the run's memory allowance. If joining
would not fit, the build skips it and warns with the flag to set. A value
sets the only limits, regardless of memory. `--profile bounded` uses a lower
ceiling; `--profile speed` skips the memory check. Free memory can affect
the result. The first pass decides once, and a saved
[`--plan`](cli.md#option-plan) carries the decision for shards and replays.

Clustering and coalescing reserve output columns. Input columns with those
names are renamed; see the option help before relying on a property name.

## Several layers

Use [`--layer-name`](cli.md#option-layer-name) for a layer's name, or [`--layer-column`](cli.md#option-layer-column) to split one input
into layers by property value. [`--feature-order`](cli.md#option-feature-order) controls painting order
within each tile unless the style overrides it. [`--feature-id`](cli.md#option-feature-id) supplies an
integer identifier for feature state; merged features keep a representative id.

On [`tiles`](cli.md#tylertoo-tiles), [`--band`](cli.md#option-band) can mix geometry, points, squares, and aggregation cells
by zoom range. On [`pyramid`](cli.md#tylertoo-pyramid), the same flag assigns separate inputs to zoom
bands. See each command's help for the distinct syntax.

For `pyramid`, [`--generalize`](cli.md#option-generalize) applies generalization to GeoParquet bands.
[`--allow-missing-zooms`](cli.md#option-allow-missing-zooms) accepts sparse pre-tiled bands, whose missing zooms
render empty. Use [`--work-dir`](cli.md#option-work-dir) to place temporary band files on suitable disk.

For cell-table inputs, use [`--cell-column`](cli.md#option-cell-column) to roll rows up by cell ID
without geometry. If rows represent multiple features, use
[`--weight-column`](cli.md#option-weight-column) to weight counts, means, and category counts.

## Memory and speed {#memory}

Start with [`--profile auto`](cli.md#option-profile), which sizes buffers to the machine and spills
when needed. Choose `bounded` when memory is tight and disk is available.
Choose `speed` when the working set fits in RAM. Profiles change only speed
and memory use, except for large line inputs with default coalescing limits.

[`--memory-limit`](cli.md#option-memory-limit) replaces the detected available memory; it is not an extra
limit layered over detection. Set it only to memory the run can use.
[`--workers`](cli.md#option-workers) also caps the core count used to size buffers. The thread pool
is process-wide, so the first Python call sets it.

Use [`--spill-dir`](cli.md#option-spill-dir) or `TMPDIR` on real local disk with enough free space.
A tmpfs `/tmp` counts against the memory limit. A slow network volume makes
staging, intermediate writes, and spill reads slow.

[`--remote-staging`](cli.md#option-remote-staging) picks how remote input reaches that disk. `full`
stages everything before the build starts, so it reads the network once.
`rolling` stages a few whole input files ahead of each read, then frees them.
It needs far less disk but fetches some columns twice, and it saves nothing on
a single input file. `auto` uses `rolling` for a `--shard coarse` job, or when
`full` would not fit on the disk. The output is identical in every mode.

### When the memory check refuses a build

Read the estimate in the preflight message. Reduce the selected input with a
region or filter, use a larger machine, or reuse a compatible [`--plan`](cli.md#option-plan) to
skip the first scan. A saved plan avoids the feature table, not export memory.
Wide property schemas add to the working set; exclude properties you do not need.
When many points share a location, a [`--cluster`](cli.md#option-cluster) build with
`--accumulate-attribute` or `--cluster-categories` can need several times the estimate.
To use less, sum fewer attributes or build fewer zooms.
The default line guard skips joining when its memory check fails. If line
chaining still uses too much memory, lower
[`--coalesce-max-level-rows`](cli.md#option-coalesce-max-level-rows) or use
[`--no-coalesce-lines`](cli.md#option-no-coalesce-lines). To size a run, use `true_peak_mib` from the
`TYLERTOO_PROFILE_JSON` record rather than the process high-water RSS.

Many polygon and line inputs need much less memory, because the first scan
assigns their levels without a feature table. This applies when the file
metadata declares only polygons or lines, and the build uses no clustering,
line chaining, shared-border handling, entry-zoom ladder, polygon thinning,
`point` representation band for polygons, line ranking, or density budget that covers polygons or lines.
Builds that draw tiny polygons as squares also need fewer than about 4 billion rows. Lines also need spatially sorted row groups with bounds. The log names
the path each run takes, and the output is identical on both. If the log recommends adding a
`bbox` column, rewrite the input with the `gpio` command it prints.

If a single tile exceeds memory, changing [`--partition-wave`](cli.md#option-partition-wave) cannot split it.
Rebuild with fewer features at that zoom. With [`--verbatim`](cli.md#option-verbatim), turn thinning
back on for the dense geometry type, or drop verbatim mode. You can also raise
[`--min-zoom`](cli.md#option-min-zoom) to omit the dense coarse levels. Override a preflight refusal only when you
have checked that its estimate or detected limit is wrong; follow the error's
instructions.

### Read batches and reusable work

Leave [`--in-flight-batches`](cli.md#option-in-flight-batches), [`--read-workers`](cli.md#option-read-workers), and [`--partition-wave`](cli.md#option-partition-wave) on
`auto` until profiling identifies a bottleneck. More concurrency also holds
more work in memory. Lower [`--read-batch-size`](cli.md#option-read-batch-size) if individual decoded batches
are too large; it does not change feature selection.

[`--temp-compression`](cli.md#option-temp-compression) trades intermediate-file bytes against codec work.
[`--keep-overview`](cli.md#option-keep-overview) retains that intermediate for later exports.
[`--save-plan`](cli.md#option-save-plan) records selection work; [`--plan`](cli.md#option-plan) reuses it only when the
fingerprint matches the inputs and options.

### Paths and interrupted exports

An interrupted export can leave a checkpoint at `OUTPUT.partial`.
A later attempt preserves an existing partial as `OUTPUT.partial.prev`.
A completed export renames the new partial into place. Keep a recoverable
checkpoint before retrying if you need it.

## Filtering and selection

Use [`--bbox`](cli.md#option-bbox) for a longitude/latitude region, [`--mask`](cli.md#option-mask) for an intersecting
polygon region, and [`--filter`](cli.md#option-filter) for property predicates. They combine with
AND. Bounding-box and property statistics can skip row groups before reading
their data. If a feature crosses the antimeridian and covers more than 270
degrees of longitude, split it at the antimeridian into separate rows, one
per side, before you build, because `--bbox` or `--mask` can otherwise skip
its row group and leave it out without a warning. Prepare spatially sorted
input as in the
[Madagascar tutorial](../tutorials/madagascar.md#2-preview-one-region).

When the box starts with a negative longitude, write `--bbox=` with an
equals sign so the value is not read as a flag:

```bash
tylertoo tiles input.parquet output.pmtiles --bbox=-74,40,-73,41 --filter 'confidence > 0.8'
```

### Expression syntax

Put the column on the left of a comparison. The value can be a number,
a quoted string, or a Boolean. Combine predicates with logical operators
and parentheses.

- Use `AND`, `OR`, and `NOT` to combine or negate predicates.
- Use `IN` to test membership in a list.
- Use `IS NULL` or `IS NOT NULL` to test missing values.
- Use `LIKE` for string patterns, or `ILIKE` to ignore case.

Double an embedded quote in a string. Double-quote column names that contain
spaces.

Only true predicates keep rows. Nulls and NaNs produce unknown comparisons;
negating such a comparison does not keep the row. Test missing values
explicitly. These examples are checked by the filter parser:

<!-- check:filter -->
```text
confidence > 0.8
class IN ('primary', 'secondary') AND name IS NOT NULL
NOT (height < 10) OR height IS NULL
"road name" ILIKE 'são%'
name = 'it''s a road'
```

Use [`--include-property`](cli.md#option-include-property), [`--exclude-property`](cli.md#option-exclude-property), or
[`--exclude-all-properties`](cli.md#option-exclude-all-properties) to reduce attributes. Inclusion takes precedence.
Keep columns required by filtering, ranking, ordering, or identifiers.
At conversion time, excluded properties can avoid decoding work; at export
time, the overview still contains them.

[`--property-min-zoom`](cli.md#option-property-min-zoom) leaves a property out of the coarser tiles only:
`--property-min-zoom name:14:32px` names large buildings, and every building
from zoom 14.

[`--string-property`](cli.md#option-string-property) writes a property as text in every tile. Use it for
integer ids past 2^53, such as quadbin or S2 cells: JavaScript clients read
tile numbers as doubles and round them. MVT and MLT exports warn about each
integer property it writes as a number (a 64-bit integer, or a decimal
without a fraction) that holds a value past 2^53 or below –2^52. The negative
limit comes from JavaScript decoding of MVT's zigzag-encoded integers.
The overview keeps the number, so
[`--sort-key`](cli.md#option-sort-key), [`--filter`](cli.md#option-filter),
[`--accumulate-attribute`](cli.md#option-accumulate-attribute) and
[`--cluster`](cli.md#option-cluster) still read it. [`--feature-order`](cli.md#option-feature-order)
reads the tiles' value, so it sorts that property as text: `10` before `9`.
A whole number in a floating-point column, such as a cell band's sum, is written without a fraction (`2385`, not `2385.0`).

## Output layout

In a reusable overview, each row group holds features that first appear at one
level. [`--row-group-size`](cli.md#option-row-group-size) caps its rows.
[`--row-group-size-policy`](cli.md#option-row-group-size-policy) can increase the cap toward coarse levels. It
has no effect on the temporary overview of `tiles`. Larger groups
can reduce requests for broad queries but read more data for small viewports.
[`--full-column-stats`](cli.md#option-full-column-stats) keeps statistics on large columns when clients need
property filtering.

[How the defaults were chosen](defaults.md) explains the shipped settings.
