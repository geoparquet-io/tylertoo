# Build vector tiles for Madagascar's boundaries

Use tylertoo to turn Madagascar's boundary polygons from
[Field Maps](https://fieldmaps.io/) into a PMTiles archive. You'll preview
one region, build an overview for the whole country, export the tiles, and
decode one zoom level back to GeoParquet.

An **overview** is a GeoParquet file that stores geometry prepared for
multiple zoom levels. You can query it directly or use it to export tiles.

The [example scripts](https://github.com/geoparquet-io/tylertoo/tree/main/examples/madagascar-boundaries)
run in CI on every pull request. CI checks the commands and output shown on
this page.

## Before you begin

Install `tylertoo` with `cargo install tylertoo` and `gpio` with
`pip install geoparquet-io`. Make sure both commands are on your `PATH`. Run
the scripts in order from the same empty working directory.

## 1. Check the input

Download the example file and check that it's ready for tiling.

File: `01-check.sh`

```bash
#!/usr/bin/env bash
set -euo pipefail

# Download the input once: 17,465 admin-4 boundary polygons (17 MB),
# already GeoParquet, Hilbert-sorted, and ZSTD-compressed.
SRC=fieldmaps-madagascar-adm4-hilbert.parquet
if [ ! -f "$SRC" ]; then
  curl -fsSLO "https://github.com/geoparquet-io/tylertoo/releases/download/fixtures-v1/$SRC"
fi

# Check compression, bbox covering, row groups, and spatial order.
# --strict fails on warnings too.
gpio check all "$SRC" --strict
```

```text
Number of row groups: 1
...
✓ Found bbox column 'bbox' with proper metadata covering
...
✓ ZSTD compression on geometry column 'geometry'
...
✓ Data appears to be spatially ordered
...
  ✓ 30 checks passed
```

To prepare your own input, run
`gpio convert geoparquet input.parquet output.parquet`. This sorts rows by
location, adds a bounding box column, and compresses the file. tylertoo
keeps the input row order. It reads data in any coordinate reference system
that has an EPSG code and reprojects it to WGS84.

## 2. Preview one region

Use `--bbox` to test your settings on a small region. Use the `--bbox=` form
if the first coordinate is negative, so the command reads it as part of the
box.

File: `02-preview.sh`

```bash
#!/usr/bin/env bash
set -euo pipefail

# Build a quick overview of Antananarivo only. --bbox reads just the row
# groups whose bounds touch the box (xmin,ymin,xmax,ymax in lon/lat).
tylertoo overview fieldmaps-madagascar-adm4-hilbert.parquet preview-ov.parquet \
  --max-zoom 12 \
  --bbox=47.3,-19.1,47.7,-18.7
```

```text
✓ Overview fieldmaps-madagascar-adm4-hilbert.parquet → preview-ov.parquet
  943 input features → 7,694 drawn across 13 levels in 0.14s
  lvl        gsd(m)    features    vertices         bytes
    0      39135.76           1           5  933 B
    1      19567.88           6          30  1021 B
    2       9783.94          26         130  1.24 KiB
    3       4891.97         104         519  1.97 KiB
    4       2445.98         363       1,778  6.41 KiB
    5       1222.99         688       3,546  17.35 KiB
    6        611.50         860       5,406  29.19 KiB
    7        305.75         932       7,598  41.55 KiB
    8        152.87         942      10,196  54.65 KiB
    9         76.44         943      13,415  69.81 KiB
   10         38.22         943      17,435  87.64 KiB
   11         19.11         943      22,360  108.19 KiB
   12          9.55         943      58,321  238.70 KiB
...
```

The preview keeps the features whose bounding boxes intersect the box. The
file has one row group, so tylertoo reads all of it and filters the features.

The `gsd(m)` column shows how much ground one pixel covers. At low zooms,
tylertoo draws polygons that are too small to see as small squares.

## 3. Build and validate the overview

tylertoo writes one row for each boundary to one GeoParquet file. The row holds
the original geometry, and the `levels` column holds the geometry to draw at
each of the ten zooms. The lower zooms use simplified geometry. The `level`
column names the first level that draws the boundary. In this file,
`level = 0` corresponds to zoom level 1.

File: `03-overview.sh`

```bash
#!/usr/bin/env bash
set -euo pipefail

# Build the full pyramid, z1 to z10, then check it against the spec.
tylertoo overview fieldmaps-madagascar-adm4-hilbert.parquet madagascar-ov.parquet \
  --min-zoom 1 \
  --max-zoom 10
tylertoo validate madagascar-ov.parquet
```

```text
✓ Overview fieldmaps-madagascar-adm4-hilbert.parquet → madagascar-ov.parquet
  17,465 input features → 135,724 drawn across 10 levels in 0.30s
  lvl        gsd(m)    features    vertices         bytes
    0      19567.88       1,652       8,199  19.77 KiB
    1       9783.94       4,933      24,543  83.50 KiB
    2       4891.97      10,468      55,009  246.34 KiB
    3       2445.98      15,042      90,992  485.23 KiB
    4       1222.99      16,651     129,506  720.42 KiB
    5        611.50      17,188     178,573  989.43 KiB
    6        305.75      17,399     241,714  1.29 MiB
    7        152.87      17,461     326,133  1.70 MiB
    8         76.44      17,465     438,520  2.22 MiB
    9         38.22      17,465   1,749,880  6.99 MiB
...
Validating madagascar-ov.parquet
...
✓ valid overview file (6 checks passed)
```

`tylertoo validate` checks the overview's metadata, that each row matches the
levels that the metadata lists, and that every geometry in `levels` decodes. Look
for `valid overview file` before exporting.

## 4. Export PMTiles

Set `--min-zoom 1` to match the overview's first zoom. If you style the
tiles on a map, use `boundaries` as the source layer.

File: `04-export.sh`

```bash
#!/usr/bin/env bash
set -euo pipefail

# Cut the overview into vector tiles, then report tile weight per zoom.
tylertoo export-pmtiles madagascar-ov.parquet madagascar.pmtiles \
  --layer-name boundaries \
  --min-zoom 1
tylertoo stats madagascar.pmtiles
```

```text
Exporting madagascar-ov.parquet → madagascar.pmtiles
  zooms z1..z10
  z1  (level 0):       1 tiles,      1651 features, 1 collapsed at extent
...
  z4  (level 3):       4 tiles,     15494 features, 1 oversized, 24 collapsed at extent
  z5  (level 4):       4 tiles,     14772 features, 1 oversized, 9 collapsed at extent
...
  z10 (level 9):     524 tiles,     25791 features, 10 collapsed at extent

✓ 751 tiles, 155945 features, 2 oversized tiles in 0.34s
...
 z  tiles      total     mean      p50      p99      max
 1      1     74,550   74,550   74,550   74,550   74,550
...
10    524  3,792,268    7,237    5,812   26,520   84,063

Largest 10 tile(s):
z   x   y    bytes
6  40  35  434,900
...
```

The export counts two tiles as `oversized` because they exceeded the size
limit before tylertoo adjusted them. The stats show the sizes of the tiles in the
finished archive.

Open `madagascar.pmtiles` in the [PMTiles viewer](https://pmtiles.io/). To
publish the archive, host it on a server that supports HTTP range requests.

## 5. Decode tiles back to GeoParquet

Decode the tiles to inspect the geometry and attributes they store.

File: `05-decode.sh`

```bash
#!/usr/bin/env bash
set -euo pipefail

# Read the z8 tiles back out as GeoParquet.
tylertoo decode madagascar.pmtiles z8.parquet --zoom 8
```

```text
Decoding madagascar.pmtiles → z8.parquet
  zooms z8..z8, layers: boundaries

✓ 20,301 features from 44 tiles (0 skipped as degenerate) in 0.11s
```

The decoded geometry keeps the simplification and clipping from the tiles. A
boundary that crosses a tile edge can appear in multiple rows, one for each
tile it touches. Use `zoom`, `layer`, and `mvt_id` to inspect where a row
came from.

## Run the whole workflow

Run all five scripts from a fresh directory.

```bash
git clone https://github.com/geoparquet-io/tylertoo.git
mkdir madagascar
cd madagascar
for step in ../tylertoo/examples/madagascar-boundaries/0*.sh; do
  bash "$step"
done
```
