# How the defaults were chosen

We look at real map tiles first, then archive size, build time, and memory.
The defaults suit typical data. They cannot fit every dataset.
You can change each default with a flag.

## What changed

GSD means ground sample distance: the ground size of one overview pixel at a zoom.
Thinning, visibility, and simplify values are multiples of the GSD.
These are the defaults of `tylertoo tiles` and Python `convert()`.
The max zoom exceptions are:

- `overview` keeps its max zoom of 6.
- Sharded builds, `--entry-zoom`, `--representation`, `--magnitude-ladder`,
  `--tile-range`, and `--preset tippecanoe` keep 14.

| Type | Option | Old | New | Why |
| --- | --- | --- | --- | --- |
| All types | [`--max-zoom`](cli.md#option-max-zoom) | 14 | auto | 14 is too deep for coarse data and too shallow for detailed data |
| Points | [`--point-thinning`](cli.md#option-point-thinning) | 4 | 2 | More points when zoomed out |
| Points | [`--drop-rate`](cli.md#option-drop-rate) | 2.5 | 1.75 | More points when zoomed out |
| Points | [`--drop-gamma`](cli.md#option-drop-gamma) | 1.5 | 1 | Thin every area equally; dense places stay dense |
| Points | [`--drop-tile-target`](cli.md#option-drop-tile-target) | none | 4,000 | Small layers still fill coarse tiles (#947) |
| Lines | [`--coalesce-junction-angle`](cli.md#option-coalesce-junction-angle) | 0 | 60 | Continue lines through junctions |
| Lines | [`--coalesce-snap`](cli.md#option-coalesce-snap) | 1 | 0 | Join only ends that match exactly |
| Lines | [`--coalesce-max-level-rows`](cli.md#option-coalesce-max-level-rows) | 2,000,000 | 10,000,000 if memory allows | Join lines on large inputs too |
| Lines | [`--line-visibility`](cli.md#option-line-visibility) | 2 | 12 | Hide short fragments until visible |
| Lines | [`--line-thinning`](cli.md#option-line-thinning) | 1 | 0 | Keep lines that share a cell |
| Polygons | [`--simplify-factor`](cli.md#option-simplify-factor) | 1 | 0.5 | Outlines look rough at 1 GSD |

Lines keep a simplify factor of 1 because dense contour lines get holes at 0.5.

## Other defaults

| Default | Why |
| --- | --- |
| [`--point-thinning`](cli.md#option-point-thinning) is 16 with [`--cluster`](cli.md#option-cluster) | Clusters need larger cells to hold more than a few points |
| [`--polygon-visibility 2`](cli.md#option-polygon-visibility) | Simplification already collapses smaller polygons, so a higher gate only replaces more outlines with placeholder squares |
| [`--drop-rate`](cli.md#option-drop-rate) thins points only | Removing a polygon leaves a hole, and removing a line breaks a network |
| [`--max-tile-size`](cli.md#option-max-tile-size) is 2 MiB and [`--max-compressed-tile-size`](cli.md#option-max-compressed-tile-size) is 500 KiB | The compressed cap is tippecanoe's; the raw cap limits what a browser must decode |
| [`--coverage-fill`](cli.md#option-coverage-fill) is off | It makes exports slower and larger, and can overdraw scattered fields |
| [`--tile-buffer 5`](cli.md#option-tile-buffer) | Smaller archives than 8, with the same content inside each tile |
| [`--max-zoom-simplify-factor`](cli.md#option-max-zoom-simplify-factor) is 0.25 for lines and 0 for polygons | Simplifying polygons one at a time opens gaps along shared borders |

## How we chose

For each geometry type, we tuned up to five candidates on real tiles across
the zoom range and merged near-identical ones. We compared the candidates with
the old defaults on real datasets. A maintainer picked one per type and refined it.
We used these datasets:

- **Points:** world airports (OurAirports), world cities (Natural Earth),
  earthquakes (USGS), Boise and New York places and Mexican addresses
  (Overture Maps), Berlin street trees, British public transport stops,
  Oregon water wells, and world solar farms (Global Energy Monitor).
- **Lines:** Boise and Portland roads, southern Mexico and Guatemala roads,
  and European railways (Overture Maps); Dutch roads (Rijkswaterstaat);
  Estonian watercourses; Australian rivers (HydroATLAS); world power lines
  (OpenStreetMap); world gas pipelines (Global Energy Monitor); and
  Massachusetts contours (MassGIS).
- **Polygons:** Portland and Dutch buildings (Overture Maps); Madagascar
  communes and world districts (FieldMaps); Moldova, Finland, and Rwanda
  fields (Fields of The World); New Zealand runways and parcels (LINZ);
  and Vancouver parcels.

## Results

The table compares `tylertoo tiles` builds with no flags. Each time is the
median of three builds, except world districts, which uses one build per side.
Builds alternate between old and new, one at a time, with a 30 GB memory cap.
Old builds use commit `ece8939d`. New builds use commit `c52107ae`.
The measurements use a 64-core Arm Neoverse-V1 with 123 GiB of
memory on 2026-12-24.

| Dataset | Size | Build time | Deepest zoom |
| --- | --- | --- | --- |
| World airports (86,416 points) | 182 → 64 MB | 1.1 → 0.6 s | 14 → 10 |
| Earthquakes (298,149 points) | 329 → 149 MB | 2.0 → 1.2 s | 14 → 10 |
| Dutch roads (1.6 million lines) | 556 → 324 MB | 8.9 → 6.3 s | 14 |
| Mexico and Guatemala roads (2.8 million lines) | 1,218 → 814 MB | 17.6 → 11.5 s | 14 |
| World power lines (3.1 million lines) | 3,404 → 482 MB | 38.5 → 9.1 s | 14 → 11 |
| Estonian watercourses (1.0 million lines) | 185 → 54 MB | 3.3 → 1.9 s | 14 → 12 |
| World gas pipelines (4,608 lines) | 1,176 → 129 MB | 35.3 → 2.6 s | 14 → 11 |
| Massachusetts contours (964,423 lines) | 310 → 160 MB | 7.9 → 12.3 s | 14 → 13 |
| Portland buildings (813,322 polygons) | 99 → 102 MB | 2.9 → 3.1 s | 14 |
| Vancouver parcels (99,662 polygons) | 11 → 14 MB | 0.6 → 0.7 s | 14 → 15 |
| Rwanda fields (4.1 million polygons) | 373 → 378 MB | 14.2 → 17.3 s | 14 |
| World districts (56,276 polygons) | 5,647 → 806 MB | 736 → 44 s | 14 → 11 |

The two point rows predate [`--drop-tile-target`](cli.md#option-drop-tile-target).
With it, coarse zooms keep more points: airports take 80 MB and earthquakes
167 MB, and the builds take 0.4 and 0.6 seconds longer.
That compares commits `16ec9cd6` and `2bfb50a9` on the same machine, with three
builds per side.

Part of the size reduction comes from the shallower deepest zoom.
Builds take about 1.6 times as long on dense contours, about 20% longer on
Rwanda fields, and under 0.3 seconds longer on Portland buildings and Vancouver
parcels.

## What it looks like

Each picture shows you the old defaults on the left and the new defaults on
the right, at the same place and zoom.

![Western Pacific earthquakes change from scattered dots to arcs along plate edges.](../assets/reference/defaults-points.png)

Western Pacific earthquakes at zoom 2. Data: USGS, public domain.

![Dutch roads change from short loose pieces in towns to connected roads.](../assets/reference/defaults-lines.png)

Dutch roads at zoom 8.6. Data: Rijkswaterstaat, Nationaal Wegenbestand, CC0.

![Vancouver parcels change from white gaps inside blocks to parcels that fill the blocks.](../assets/reference/defaults-polygons.png)

Vancouver parcels at zoom 12. [Contains information licensed under the Open Government Licence – Vancouver.](https://opendata.vancouver.ca/pages/licence/)

## Known trade-offs

- If a line set has more than 2,000,000 lines or more than about 1 GB of
  line geometry, and joining would not fit in memory, the build joins no
  lines and warns. In measured builds, contours join with a 16 GB limit
  but not with 8 GB; power lines join with 6 GB. `--profile bounded` never
  joins such a set. Set
  [`--coalesce-max-level-rows`](cli.md#option-coalesce-max-level-rows) to join
  anyway.
- On dense contours, builds take about 1.6 times as long and use 5.3 GiB
  instead of 4.1 GiB because line joining now runs on them. The old limit
  skips joining: it also bounds geometry size, which contours reach before
  the row count. To restore it, use
  [`--coalesce-max-level-rows 2000000`](cli.md#option-coalesce-max-level-rows)
  or [`--no-coalesce-lines`](cli.md#option-no-coalesce-lines).
- When you zoom out, short lines disappear. The coarsest zooms of a
  city-sized road network can be empty. To restore the old threshold, use
  [`--line-visibility 2`](cli.md#option-line-visibility).
- On some data, auto stops below zoom 14. Map clients stretch the deepest
  tiles beyond that zoom. On detailed data, auto can go deeper than zoom 14
  and make archives larger (Vancouver parcels: 11 MB to 14 MB). To cap auto
  at zoom 14, use [`--max-zoom auto:14`](cli.md#option-max-zoom). To fix the
  deepest zoom at 14, use [`--max-zoom 14`](cli.md#option-max-zoom).
- When the deepest zoom stays the same, polygon archives grow: by 1% to 3% in
  the table, and by about 14% (3.1 GB to 3.6 GB) in the
  [Brazil tutorial](../tutorials/brazil.md), whose map draws fields from zoom 8.
  Builds with many tiles over the size limit take longer (Rwanda fields:
  14.2 s to 17.3 s) because merging features in those tiles takes more work.
  To undo, use [`--simplify-factor 1`](cli.md#option-simplify-factor).

The discussion is in [issue #964](https://github.com/geoparquet-io/tylertoo/issues/964).
