# GeoParquet Overviews Specification

!!! warning "Draft specification"

    `geo:overviews` is a **draft** and remains at format version 0.x.
    Its version is independent of the tylertoo release version. A reader of
    0.3 refuses files of version 0.2 and older. It reads later 0.x files and
    ignores fields it does not recognize.

!!! info "Status"

    - **Spec**: draft, version 0.3.0.
    - **Implementation**: tylertoo writes spec version 0.3.0 and checks files
      against it with its `validate` subcommand.
    - **Standardization**: submission to the official GeoParquet
      process
      ([opengeospatial/geoparquet](https://github.com/opengeospatial/geoparquet))
      is pending — no submission has been filed yet. The remaining
      steps are tracked in
      [#701](https://github.com/geoparquet-io/tylertoo/issues/701).

Version: `0.3.0`
Status: Draft
License intent: CC BY 4.0
Standardization target: candidate official GeoParquet extension via
the opengeospatial/geoparquet process (the `covering` path into 1.1)

This document specifies **multi-resolution overviews** embedded in a
GeoParquet file. Each source feature is stored once, with its source
geometry and with one generalized geometry for each level it draws at.
A client reads only the row groups and the column of the level it needs
over HTTP range requests. The file remains a valid GeoParquet 1.1 file
that any GeoParquet tool can read.

It is designed for standardization through the **official GeoParquet
spec process** (opengeospatial/geoparquet): the metadata is structured
so it can be merged into the `geo` file metadata as a spec-level
extension (as `covering` was in 1.1), and it incubates under its own
footer key until then.

Point clustering (§12) and line coalescing (§13) are optional parts of
this version. A file that uses them has extra columns, which a reader can
ignore.

Format 0.2 stored each level as its own rows; readers refuse it, so
convert the source again.

The key words MUST, MUST NOT, REQUIRED, SHOULD, SHOULD NOT, MAY, and
OPTIONAL are to be interpreted as in RFC 2119. Sections and blocks
labeled **(informative)** carry no conformance requirements; RFC 2119
key words appearing inside informative text describe requirements
stated normatively elsewhere.

---

## 1. Scope and terminology

### 1.1 Purpose

Provide "COG for vector": a single self-describing GeoParquet file that
carries several precomputed generalizations of a dataset at increasing
levels of detail. A renderer can request a coarse overview cheaply and
progressively refine it. An analyst reads the source data from the same
file by leaving out the columns this format adds.

### 1.2 Terms

- **Overview file**: a GeoParquet 1.1 file conforming to this spec.
- **Level**: one rendering scale. A level has an index and a GSD, and
  usually a zoom. A lower index is a coarser level.
- **GSD (ground sample distance)**: the approximate smallest distance,
  **in Web Mercator meters**, that is independently meaningful at a level.
  GSD governs which features and vertices survive at a level; it is not an
  accuracy guarantee (§7.1).
- **Entry level**: the coarsest level a feature draws at.
- **Finest level**: the last level in the footer's list. In a complete
  file, it draws the source geometry moved to grid cells (§2.3).
- **Source geometry**: the primary geometry column, unchanged from the
  source.
- **Level geometry**: the geometry a feature draws at one level.
- **Grid cell**: one of the `2^grid_bits` steps on each axis of the Web
  Mercator square (§4.6).
- **Packed geometry**: a level geometry encoded as grid-cell steps (§4.7).
- **Generalization**: the process of producing a coarser rendering:
  feature thinning (leaving out whole features), simplification (vertex
  reduction), and optional collapse (for example, polygon to point).
- **Covering**: the GeoParquet 1.1 `bbox` struct column
  (`xmin, ymin, xmax, ymax`) of the source geometry.
- **Row group**: a Parquet row group. Row-group indexes are zero-based.

### 1.3 Relationship to prior art (informative)

- **Cloud Optimized GeoTIFF**: like a COG, the file holds precomputed
  overviews, and a client reads one of them with range requests.
- **COPC and COGP**: like both, a feature has one place in the file, at the
  coarsest level that shows it, and a reader reads a prefix of levels.
- **ESRI Spatially Optimized Parquet**: like it, a row holds one geometry
  for each scale. Here, those geometries are the children of one struct
  column.

---

## 2. Level model

### 2.1 Row model (normative)

A file MUST store each source feature in at most one row. That row holds:

- the source columns, including the source geometry
- the entry level and the position of the feature in the input
- one packed geometry for each level, in the children of the struct column
  `levels`

A writer MAY leave features out of the file. tylertoo leaves out features
with a null geometry, features that `--bbox`, `--filter`, or `--mask`
exclude, and features that no level can draw.

A writer MAY also leave out source columns. tylertoo does so with
`--include-property` and `--exclude-property`. The footer does not record
which columns are missing.

### 2.2 Entry level (normative)

The `level` column holds a row's entry level. A row MUST NOT hold a
geometry at a level coarser than its entry level. At its entry level and
at each finer level, it holds a packed geometry or an empty value. An empty
value means that the row draws nothing at that level. For example, a line
that is part of a merged line (§13) is empty at that level when another row
holds the merged geometry.

A row that draws at no level has the finest level as its entry level, an
empty value there, and a null `extent`.

### 2.3 Finest level (normative)

In a complete file, the finest level MUST draw the source geometry without
simplification or collapse. The coordinates move to the center of their grid
cell (§4.6), so the finest level is not bit-identical to the source geometry.

### 2.4 Source fidelity (normative)

The source columns that the file holds MUST be value-identical to the source
row, in the coordinate reference system (CRS) that the file declares.
"Value-identical" means identical attribute values, and geometry whose
coordinates are bit-for-bit equal after decoding: no simplification,
reprojection, or rounding. Physical encoding (compression, dictionary, page
layout) MAY differ. These source columns can differ:

- The geometry of an input file whose CRS is not the one the output declares.
  tylertoo writes EPSG:4326, unless every input file is in EPSG:3857.
- A column whose name this format reserves is renamed (§4.1).
- The covering of the source geometry is computed again (§4.4).

Row order is not the source order. `ORDER BY input_row` restores it.

A source MAY have other geometry columns besides the primary one. The file
copies them as they are. They have no packed geometry and no covering.
tylertoo copies WKB columns without reading the values, so their entry in
the `geo` metadata has an empty `geometry_types` list, which in GeoParquet
means that the types are not known, and no `bbox`. When the input files
declare different CRSs or epochs for such a column, tylertoo writes
`"crs": null`, which in GeoParquet means that the CRS is not known. It refuses
files that declare different `edges`.

---

## 3. Footer metadata

### 3.1 Key strategy

- **Key name**: `geo:overviews` (UTF-8 string). The value is a UTF-8 JSON
  object with the schema in §3.2. The `geo:`-prefixed sibling key signals
  spec-track intent while keeping the incubating structure out of the `geo`
  object itself, so no reader can mistake it for ratified 1.1/2.0 metadata.
  Upon standardization, the object moves verbatim to an `overviews` member
  of the `geo` metadata and the sibling key is dropped.

The name may still be refined with the GeoParquet spec maintainers.
Implementations MUST keep it a single named constant so that a rename is a
one-line change.

### 3.2 JSON schema

```
{
  "version":        string,      // REQUIRED, MAJOR.MINOR.PATCH
  "grid_bits":      integer,     // REQUIRED, 32..48 (§4.6)
  "levels":         [Level],     // REQUIRED, non-empty, coarse→fine
  "generalization": Provenance   // OPTIONAL (§3.5)
}

Level := {
  "index":    integer,   // REQUIRED, 0..255: names the level (§3.4)
  "gsd":      number,    // REQUIRED, Web Mercator meters, > 0
  "zoom":     integer,   // OPTIONAL, Web Mercator zoom (§5.2)
  "features": integer    // REQUIRED, rows that draw at this level
}
```

### 3.3 `levels` constraints (normative)

- `levels` MUST be non-empty and ordered coarse → fine.
- `index` MUST be strictly increasing.
- `gsd` MUST be a positive, finite number and MUST be strictly decreasing.
- `zoom` MUST be present on every level or on none. If present, it MUST be
  a non-negative integer and MUST be strictly increasing.
- `features` MUST equal the number of rows whose packed geometry at the
  level is neither null nor empty. It MAY be 0 (§7.3).

### 3.4 Level index (normative)

`index` is the level's position in the pyramid that the producer planned.
It names the level everywhere in the file: it is the value of `level`, and
the child of each per-level column is `l<index>`.

A file can list only some of the planned levels. Readers MUST take the
index from the footer, and MUST NOT assume that it starts at 0 or that it
equals the position in the `levels` array.

### 3.5 `generalization` provenance

An OPTIONAL object recording how each level was generalized, for
reproducibility and debugging. Every member except `engine` and
`levels` is OPTIONAL; readers MUST tolerate the absence of any
OPTIONAL member and MUST ignore unrecognized members (§3.7).

The block is informative, with these exceptions. A `clustering` member
with `enabled: true` (§12.4) and a `coalescing` member with
`enabled: true` (§13.4) each assert facts about the file that a validator
MUST check. `zoom_ceiling` and `source_subset` state that the file holds
only a part of the data.

The `renamed_columns` member records collisions between input column
names and the columns this format reserves (§4.1). The rename is a property
of *this file* and not of the data it came from. A consumer that does not
carry a reserved column forward MAY therefore publish the renamed
column under its recorded source name; it MUST NOT do so when that
name is already taken by a column it is publishing, nor when it has
already restored another column onto that name (two columns MAY be
renamed away from one reserved name, so the map's values need not be
distinct). tylertoo's PMTiles export, for example, drops `level` from tile
properties and restores a source `level`. A reader that ignores the member
keeps the renamed names.

The `zoom_ceiling` member marks a **partial** file. tylertoo writes one for
the coarse job of a sharded build. Such a file lists only the levels at or
coarser than the recorded zoom. Its finest level is an ordinary generalized
level, so §2.3 does not hold for it, and features that only finer levels
draw are not in it. A validator that recognizes the member MUST report the
file as not conforming, and a consumer that recognizes it MUST NOT treat the
file as the whole dataset (§5.3). Producers SHOULD treat partial files as
intermediates, not as published artifacts. tylertoo refuses one as input data.

The `source_subset` member marks the file of one data shard. The file holds
the features near the shard's tiles, and only the levels at or finer than the
zoom where the build is divided. Neighboring shards overlap: a row can be in
several files, and the points of its cluster can be in another one. The
accounting and sum rules of §12.1 therefore apply neither to one shard file
nor to a sum over the shard files. tylertoo refuses one as input data.

```
Provenance := {
  "engine":       string,      // e.g. "tylertoo 0.6.0"
  "gsd_base":     number,      // OPTIONAL: non-default tile-band base
                               // used to derive levels[].gsd (§5.2);
                               // absent when the default 1024 was used
  "levels":       [ {          // parallel to top-level "levels"
      "simplify_tolerance_m": number,   // world-space tolerance, meters
      "thinning_factor":      number,   // cell-winner factor
      "visibility_gate_m":    number,   // min bbox-diagonal kept, meters
      "geometry_types":       [string]  // MAY be empty: not recorded
  } ],
  "cascade":      boolean,     // OPTIONAL: cascading simplification —
                               // each level simplified from the
                               // next-finer level's output; absent
                               // when levels were simplified from
                               // the source geometry directly
  "collapse":     string,      // OPTIONAL: below-tolerance polygon
                               // disposition when not the drop
                               // default: "point" (representative
                               // point, §7.5 opt-in) or "square"
                               // (area-dithered ~1×GSD placeholder
                               // square, type-preserving); absent
                               // when collapsed polygons were dropped
  "representation": [ {        // OPTIONAL: zoom-band representation
      "zooms": [number, number],  // inclusive [lo, hi] zoom range
      "repr":  string             // "point" | "square" | "geom"
  } ],                         // absent when no bands were requested
  "ranking":      Ranking,     // OPTIONAL: cell-winner priority source
  "entry_zoom":   EntryZoom,   // OPTIONAL: attribute-driven entry
                               // zoom ladder; absent when none
                               // applied
  "density_drop": DensityDrop, // OPTIONAL: per-level feature budget
  "line_thinning": number,     // OPTIONAL: line cell-winner grid, ×
                               // GSD; absent at 1.0 (the historical default)
  "clustering":   Clustering,  // OPTIONAL: point clustering (§12.4)
  "coalescing":   Coalescing,  // OPTIONAL: line coalescing (§13.4)
  "renamed_columns": { string: string, ... }
                               // OPTIONAL: JSON object map of
                               // OUTPUT column name → the SOURCE
                               // column name it was moved aside
                               // from (§4.1); absent when nothing
                               // was renamed
  "zoom_ceiling": integer,     // OPTIONAL: partial-file marker: the
                               // level plan reached finer than this
                               // zoom but only the levels at or
                               // coarser than it were written;
                               // absent on every complete file
  "source_subset": boolean     // OPTIONAL: true when the file holds one
                               // data shard; absent otherwise
}

Ranking := {
  "mode":         string,      // e.g. "explicit-sort-key",
                               // "class-ranking", "size-fallback"
  "column":       string,      // OPTIONAL: source column read
  "ranks":        { string: number, ... },
                               // OPTIONAL: JSON object map of class
                               // value → priority; higher priority
                               // wins, e.g. {"motorway": 5,
                               // "primary": 4, "residential": 2}
  "unknown_rank": number       // OPTIONAL: priority of unlisted values
}

EntryZoom := {
  "mode":       string,        // "dense-rank" (derived from the
                               // column) or "explicit" (hand-placed)
  "column":     string,        // column read, as named in this file
  "step":       integer,       // OPTIONAL: zooms between rungs
                               // ("dense-rank" only)
  "base_zoom":  integer,       // OPTIONAL: zoom of rung 0, the
                               // coarsest PLANNED level's zoom
                               // ("dense-rank" only)
  "max_zoom":   integer,       // OPTIONAL: finest PLANNED level's
                               // zoom ("dense-rank" only)
  "rung_count": integer,       // rungs in the resolved ladder
  "rungs":      { string: integer, ... }
                               // OPTIONAL: JSON object map of column
                               // value → entry zoom, present when
                               // rung_count <= 64, e.g.
                               // {"5000": 2, "250": 5}
}

DensityDrop := {
  "drop_rate":            number,  // each coarser level keeps 1/rate
  "gamma":                number,  // spatial-fairness exponent (>= 1)
  "tile_target":          integer, // OPTIONAL: about how many points the
                                   // level's busiest tile keeps (looser when
                                   // gamma > 1). The setting, even if no
                                   // level reached it; absent when it is
                                   // 0 or lines or polygons are thinned
  "supercell_gsd_factor": number,  // fairness neighborhood, × GSD
  "drop_lines":           boolean, // OPTIONAL: the budget also dropped
                                   // lines; absent when it did not
  "drop_polygons":        boolean  // OPTIONAL: the budget also dropped
                                   // polygons; absent when it did not
}
```

`EntryZoom` records an attribute-driven ladder that admits each
feature it places to the levels from its entry zoom inward. A feature
with entry zoom `z` is first admitted to the coarsest level whose zoom
is at least `z`, or to the finest level when no level qualifies. The
ladder exempts the features it places from the visibility gate and
cell-winner thinning. Later stages still apply. A feature that
simplifies below a level's tolerance can be dropped there, and so can
one that the density budget sheds. `Ranking` then
describes only the features the ladder leaves to ordinary thinning,
so a laddered file can carry `"ranking": {"mode": "size-fallback"}`
alongside an `entry_zoom` block. The block is absent when the ladder
placed no feature.

The block describes the ladder as resolved against the data, not as
requested. A requested rung that matches no value in the column is
dropped and does not appear. Each `rungs` key is the matched column
value, written as the shortest decimal that round-trips to the same
`f64`. A value stored as `f32` therefore appears widened: `0.3`
appears as `"0.30000001192092896"`. A reader matches keys against
column values exactly.

A `"dense-rank"` ladder ranks the column's distinct finite values in
descending order. The value of rank `r` enters at
`base_zoom + r * step`, and a value whose zoom would pass `max_zoom`
gets no rung. Both zooms come from the planned levels. The footer can list
fewer: tylertoo leaves out levels that keep no feature, and a zoom ceiling
cuts the finest levels. A reader can rebuild
a dense-rank ladder from these fields and the column even when
`rungs` is omitted.

`Ranking`, `EntryZoom`, and `DensityDrop` record which mechanism a
producer used; `Clustering` and `Coalescing` are defined in §12.4 and
§13.4. With the same `levels[].simplify_tolerance_m`, cascaded and
non-cascaded producers write different coarse-level coordinates, so a
producer that cascades SHOULD record `"cascade": true`. This spec does not
fix producer defaults for these mechanisms. For tylertoo, they are in
`docs/reference/tuning.md`.
When no simplify factor is set, tylertoo records the line tolerance in
`levels[].simplify_tolerance_m`, an upper bound because polygons use half.

Writers MUST serialize `ranks` as a JSON object map as shown above, not as
an array of pairs.

### 3.6 Example

```json
{
  "version": "0.3.0",
  "grid_bits": 32,
  "levels": [
    {"index": 0, "gsd": 9.554628536701202, "zoom": 12, "features": 831},
    {"index": 1, "gsd": 4.777314268350601, "zoom": 13, "features": 989},
    {"index": 2, "gsd": 2.3886571341753005, "zoom": 14, "features": 1000}
  ],
  "generalization": {
    "engine": "tylertoo 0.9.2",
    "levels": [
      {"simplify_tolerance_m": 9.554628536701202, "thinning_factor": 0.0, "visibility_gate_m": 19.109257073402404, "geometry_types": []},
      {"simplify_tolerance_m": 4.777314268350601, "thinning_factor": 0.0, "visibility_gate_m": 9.554628536701202, "geometry_types": []},
      {"simplify_tolerance_m": 2.3886571341753005, "thinning_factor": 0.0, "visibility_gate_m": 4.777314268350601, "geometry_types": []}
    ],
    "cascade": true,
    "collapse": "square",
    "ranking": {"mode": "size-fallback"},
    "density_drop": {"drop_rate": 1.75, "gamma": 1.0, "supercell_gsd_factor": 128.0},
    "line_thinning": 0.0,
    "coalescing": {"enabled": true, "snap_tolerance_gsd_factor": 0.0, "junction_angle": 60.0, "max_level_rows": 10000000, "coalesced_count_column": "coalesced_count", "merged": false}
  }
}
```

### 3.7 Versioning

`version` is `MAJOR.MINOR.PATCH`: three numbers, with no pre-release or
build suffix. The format version is independent of the tylertoo release
version.

- A reader of 0.3 MUST refuse a file of version 0.2 or older, and a file
  whose MAJOR is not 0.
- A reader of 0.3 reads later 0.x files. A later 0.x MUST NOT change the
  meaning of what 0.3 defines.
- Readers MUST ignore fields they do not recognize.

---

## 4. Columns and physical layout

### 4.1 Added columns (normative)

A file contains its source columns (§2.1) in source order, then these
columns:

| Column | Type | Value |
|---|---|---|
| `level` | `INT32`, NOT NULL | Index of the row's entry level (§2.2). |
| `input_row` | `INT64` with an unsigned 64-bit logical type, NOT NULL | Position of the feature in the input. |
| `extent` | struct of `xmin`, `ymin`, `xmax`, `ymax`: `INT64`, NOT NULL; the struct is nullable | Grid cells, inclusive, that the row's level geometries span together. Null when the row draws at no level. |
| `levels` | struct with one nullable `BINARY` child `l<index>` for each listed level; the struct is NOT NULL | Packed geometry at each level (§4.7). Null at a level coarser than the entry level, empty where the row draws nothing. |
| `levels_<name>` | struct with the same child names, NOT NULL; the children have the type of the attribute and are nullable | One column for each attribute whose value changes with the level. Null where the row draws nothing. |

After these columns comes the covering of the source geometry (§4.4).

**`input_row`.** The position counts over every input file in order and over
every row group of each file, including row groups the writer did not read.
The count comes from footer row counts, so a writer that reads only a part of
the input (a shard) numbers each row as a writer that reads all of it does.

**`levels_<name>`.** `point_count` (§12.2), `coalesced_count` (§13.2),
accumulated attributes (§12.3), and category counts (§12.3.1) use this form.
A reader that renders a level publishes the child of that level as `<name>`,
in place of a source column of that name. The source column keeps the source
values.

**Column marker.** Each added column except the covering MUST have the Arrow
field metadata key `tylertoo:overview` in the Arrow schema that the Parquet
footer embeds. The value is `<name>` for a `levels_<name>` column and an empty
string for the others. The marker tells an added column from a source column
with a similar name.

**Reserved names.** `level`, `input_row`, `extent`, `levels`, and the
`levels_<name>` columns of the file are reserved. Names are compared without
case, because SQL engines commonly resolve identifiers that way. A writer
MUST NOT write a source column under a reserved name. It MUST rename the
column or reject the source, and SHOULD record a rename in
`generalization.renamed_columns` (§3.5). tylertoo renames: `LEVEL` becomes
`LEVEL_`, and a source column `levels_<name>` becomes `_levels_<name>`.
tylertoo also renames a source column that has the published name of a count,
such as `point_count`.

### 4.2 Row groups (normative)

- A row group MUST hold rows of one entry level.
- Over the row groups of one level, in file order, `input_row` MUST be
  strictly ascending.
- Each row group MUST have minimum and maximum statistics for `level` and
  `input_row`, and SHOULD have them for the children of `extent`.

The order of levels in the file is not fixed. A reader MUST find the row
groups of a level by the statistics of `level`. tylertoo writes a row group
when it is full, so row groups of different levels alternate in a large file.
The last, partly filled groups go from coarse to fine.

### 4.3 Spatial order (SHOULD)

Rows of one level SHOULD be spatially clustered so that the statistics of
`extent` prune well. Hilbert-curve order is RECOMMENDED.

tylertoo keeps the input order within each level, so sort the input before
the conversion. An unsorted file is conforming, but prunes poorly.

### 4.4 Covering column (normative for GeoParquet 1.1)

- The file MUST declare GeoParquet 1.1 `bbox` covering metadata at
  `geo.columns.<primary>.covering.bbox`.
- The covering MUST be a struct column with the child fields `xmin`, `ymin`,
  `xmax`, and `ymax`, each with minimum and maximum statistics for each row
  group.
- The covering describes the **source geometry**, in the source CRS. Use it to
  prune the source geometry, and use `extent` to prune level geometry.

tylertoo names the column `bbox` when the geometry column is `geometry` or
`geography`, and `<column>_bbox` otherwise. It replaces a covering that the
source has under that name.

### 4.5 Encoding recommendations

- Compression: ZSTD is RECOMMENDED for all columns.
- The source geometry, the children of `levels`, and the children of the
  covering SHOULD NOT use dictionary encoding.
- The source geometry and the children of `levels` SHOULD NOT have
  statistics: nobody compares these values.
- `level` SHOULD use dictionary encoding, since it is constant within a row
  group.
- Row-group size SHOULD be tuned for bounded-latency range fetches.

### 4.6 Grid (normative)

All level geometry is on one grid, whatever the CRS of the source. The grid
cuts the Web Mercator square into `N = 2^grid_bits` cells on each axis. Cell
(0, 0) is at the north-west corner. `x` grows east and `y` grows south.

A position belongs to the cell found by rounding down:

```
from lon/lat in degrees (EPSG:4326):
  x = floor((lon / 360 + 0.5) * N)
  y = floor((0.5 - asinh(tan(lat)) / (2 * pi)) * N)

from meters (EPSG:3857), with H = 20037508.342789244:
  x = floor((X / (2 * H) + 0.5) * N)
  y = floor((0.5 - Y / (2 * H)) * N)
```

- A position on the east or south edge of the square belongs to the last cell.
- For EPSG:4326, a writer clamps the latitude to ±89.9 degrees.
- A cell index can be outside `0 .. N - 1`: for latitudes beyond 85.05
  degrees, and for longitudes beyond ±180 degrees. Readers MUST accept an
  index that is at most 2^51 cells from `N / 2`.

A reader places a vertex at the **center** of its cell:

```
lon = (x + 0.5) / N * 360 - 180
lat = atan(sinh(pi * (1 - 2 * (y + 0.5) / N)))
```

A vertex therefore moves by at most half a cell on each axis. At 32 bits, that
is less than 5 mm at the equator.

`grid_bits` is the same for every level of a file. tylertoo derives it from the
finest planned zoom and the tile extent, so that each tile unit spans two cells
or more: `clamp(zoom + log2(extent rounded up to a power of two) + 1, 32, 48)`.

### 4.7 Packed geometry (normative)

A packed geometry is one kind byte, followed by its content:

| Kind | Geometry | Content |
|---|---|---|
| 0 | Point | 1 vertex |
| 1 | Line (one segment) | 2 vertices |
| 2 | LineString | a run |
| 3 | Polygon | ring count, then each ring as a run |
| 4 | MultiPoint | a run |
| 5 | MultiLineString | line count, then each line as a run |
| 6 | MultiPolygon | polygon count, then each polygon as in kind 3 |
| 7 | GeometryCollection | member count, then each member as a packed geometry with its own kind byte |
| 8 | Rect | 2 vertices: opposite corners |
| 9 | Triangle | 3 vertices |

- A **count** is an unsigned LEB128 varint.
- A **run** is a vertex count, then that many vertices.
- A **vertex** is two zigzag varints: the steps `dx` and `dy` from the
  previous vertex's cell. The first vertex of the value steps from cell (0, 0).
  The previous vertex carries over between rings, parts, and members.
- A **zigzag varint** of a signed 64-bit `d` is the LEB128 varint of
  `(d << 1) ^ (d >> 63)`.
- A ring leaves out its closing vertex. The first ring of a polygon is the
  exterior. A polygon MUST have at least one ring.
- A value MUST end after its geometry, with no bytes left over.

Readers MUST NOT trust the counts: check a vertex count against the bytes left
(a vertex takes at least 2 bytes) before you allocate memory for it, and limit
the nesting depth of collections.

---

## 5. Read protocols

### 5.1 Rendering (progressive display)

Given a viewport at display scale, a renderer:

1. **Computes the target GSD**: the Web Mercator meters per screen pixel for
   the viewport, optionally biased by a quality factor.
2. **Selects a level**: the finest level whose `gsd` is greater than or equal
   to the target. If the target is coarser than the first level, it selects the
   first level. Call the index of that level `k`.
3. **Selects row groups**: those whose `level` statistic is less than or equal
   to `k`.
4. **Prunes row groups**: converts the viewport to grid cells (§4.6), and drops
   the row groups whose `extent` statistics do not intersect it.
5. **Reads columns**: `extent`, `levels.l<k>`, and the attributes it renders,
   with range requests for those column chunks.
6. **Draws rows**: skips rows whose `levels.l<k>` is null or empty, or whose
   `extent` does not intersect the viewport.

When the display zooms in from level `k` to the next level, the renderer reads
the column of the new level, for the row groups it already has and for the row
groups that enter at the new level.

### 5.2 GSD / zoom mapping (Web Mercator)

For Web Mercator zoom `z`, the GSD in meters is:

```
gsd(z) = 40075016.69 / 1024 / 2^z
```

40075016.69 m is the Web Mercator equatorial circumference, and 1024 is the
assumed number of samples across a tile. A producer that uses another number
SHOULD record it as `generalization.gsd_base`. Reference values:

| z | gsd (m)   |   | z | gsd (m)  |
|---|-----------|---|---|----------|
| 0 | 39135.76  |   | 5 | 1223.0   |
| 1 | 19567.88  |   | 6 | 611.50   |
| 2 | 9783.94   |   | 7 | 305.75   |
| 3 | 4891.97   |   | 8 | 152.87   |
| 4 | 2445.98   |   | 9 | 76.44    |

### 5.3 Analysis

To read the source data, drop the columns this format adds. No row filter is
needed, because each feature has one row:

1. Drop `level`, `input_row`, `extent`, `levels`, and every `levels_<name>`
   column. To find them without knowing the names, look for the column marker
   (§4.1).
2. Drop the covering (§4.4) if the source had none.
3. To restore the source names, apply `generalization.renamed_columns` (§3.5).
4. To restore the source order, sort by `input_row`.

A partial file or a shard file (`generalization.zoom_ceiling` and
`source_subset`, §3.5) does not hold the whole dataset. Rows and columns that
the writer left out (§2.1) cannot be recovered from any file.

Example DuckDB SQL, for a file whose only per-level attribute is
`coalesced_count`:

```sql
-- the source data: one row per source feature
SELECT * EXCLUDE (level, input_row, extent, levels, levels_coalesced_count)
FROM 'overview.parquet'
ORDER BY input_row;

-- level 1 inside a viewport given as grid cells (packed geometry)
SELECT input_row, levels.l1
FROM 'overview.parquet'
WHERE level <= 1
  AND octet_length(levels.l1) > 0
  AND extent.xmin <= :maxx AND extent.xmax >= :minx
  AND extent.ymin <= :maxy AND extent.ymax >= :miny;
```

DuckDB reads a packed geometry as a blob; decode it as in §4.7. It uses the
statistics of `level` and `extent` to skip row groups.

---

## 6. Writer conformance and validation

### 6.1 Writer MUST

1. Produce a valid GeoParquet 1.1 file (valid `geo` metadata, primary
   geometry column, WKB or native encoding).
2. Store each source feature in at most one row, with its source columns
   unchanged (§2.1, §2.4).
3. Declare the `bbox` covering column of the source geometry, with statistics
   for each row group (§4.4).
4. Write the added columns with the names, types, and markers of §4.1.
5. Write row groups of one entry level, with `input_row` ascending over the
   groups of a level, and with statistics for `level` and `input_row` (§4.2).
6. Write level geometry on the grid that `grid_bits` names, packed as in §4.7.
7. Write the `geo:overviews` footer key with valid JSON per §3.

### 6.2 Validation checklist

`tylertoo validate` runs these checks. A check in the second table runs only
when the footer enables the feature.

| Check | Passes when |
|---|---|
| `geo_overviews_valid` | The footer object parses, its version is readable, `grid_bits` and `levels` satisfy §3.2 and §3.3, the added columns have the types and markers of §4.1, and each row group has usable statistics for `level` and `input_row` and holds only listed levels. |
| `source_geometry` | The `geo` key names a version and a primary geometry column, which has a valid `bbox` covering. |
| `renamed_columns` | Runs only when the footer lists renames. Each rename names a column of the file and a source column. |
| `entry_pure_row_groups` | Each row group holds rows of one level. |
| `complete_pyramid` | Reported only as a failure, when the footer has `zoom_ceiling`. |
| `rows_match_footer` | In each level, `input_row` ascends. No input row is stored twice. `level` is the first level that draws, and no finer level is null. Each packed geometry decodes. `extent` equals the cells spanned. The `features` counts are right. |

| Check | Runs with | Passes when |
|---|---|---|
| `cluster_point_count_column` | `clustering` | The named count is one `INT64` for each level. |
| `cluster_point_count_values` | `clustering` | The count is at least 1 where the row draws, and 1 at the finest level of a complete file. |
| `cluster_category_counts` | `clustering.categories` | No count is negative, and each row's counts sum to its point count at every level it draws at. |
| `cluster_sum_invariant` | `clustering`, without `zoom_ceiling` | Every level's point counts sum to the number of source points. Passes as not applicable with `source_subset`. |
| `coalesce_count_column` | `coalescing` | The named count is one `INT32` for each level. |
| `coalesce_count_values` | `coalescing` | The count is at least 1 where the row draws, and 1 at the finest level of a complete file. |

The checks of count values run only when the rows can be read and match their
levels.

A validator checks structure, not cartographic quality: whether level 0 is a
good coarse rendering is a **producer responsibility**.

---

## 7. Constraints and edge cases

### 7.1 CRS handling

- The source geometry MUST use **EPSG:4326 or EPSG:3857**. Other projected CRSs
  are deferred to a future version. The CRS in the `geo` metadata applies to the
  source geometry.
- Level geometry is on the Web Mercator grid for every source CRS (§4.6).
- `gsd`, `simplify_tolerance_m`, and `visibility_gate_m` are Web Mercator
  meters. A Web Mercator meter equals a meter on the ground at the equator only.

### 7.2 Antimeridian

A geometry whose bounding box spans about 360 degrees of longitude defeats
pruning, both in the covering and in `extent`. Producers SHOULD split geometry
that crosses the antimeridian before they convert it.

### 7.3 Empty levels

- A producer SHOULD leave out a planned level that keeps no feature. A level
  MAY be listed with `features: 0`. Readers skip it.
- A dataset of small features (for example, buildings) can be invisible at
  world scales, so its first listed level can have an index above 0. Readers
  MUST take a level's scale from `gsd` and `zoom`, not from its index.
- At least one level MUST draw a feature.

### 7.4 Files with one level

A file with one level is conforming. Its `level` column is constant.

### 7.5 Geometry types per level

Generalization MAY change the geometry type at a coarser level: a polygon MAY
become a point, and a multipolygon MAY lose parts. The kind byte of each packed
geometry gives its type (§4.7). The `geometry_types` in the `geo` metadata
describe the source geometry only.

Collapse of a polygon to a point MUST be opt-in for producers, default off, so
that a renderer does not meet a type change that the producer did not ask for.
A producer SHOULD record it in `generalization` (§3.5). Two cases refine this
rule:

- **Collapse by zoom range**: a producer MAY draw every polygon as its
  representative point over a range of zooms, for example points at z0–7 and
  the full geometry from z8. This is also opt-in. Producers SHOULD record the
  ranges in `generalization.representation`.
- **Placeholder squares**: a producer MAY replace polygons below the tolerance
  with small synthetic squares. The geometry is still a polygon, so this needs
  no opt-in. Producers SHOULD record `generalization.collapse: "square"`,
  because the coordinates are synthetic.

---

## 8. Non-goals

This spec explicitly does NOT address:

- **Topology preservation across features** (shared borders staying
  coincident after independent simplification). Each feature is
  generalized independently; slivers/gaps at coarse levels are expected.
- **Membership of merged features.** A feature is one row, so its identity
  holds across levels. A cluster or a merged line is stored on the row of its
  winner, and the file does not list the other members.
- **In-place updates.** Overview files are treated as immutable build
  artifacts; editing means regenerating.
- **Multi-layer / multi-dataset files.** One dataset per file. Layering is
  an application concern.
- **New CRS models or tile-matrix-set semantics.**
- **Mandating a specific thinning/simplification algorithm.** The spec
  constrains layout and metadata; the generalization engine is
  implementation-defined (tylertoo supplies one).
- **Topology-aware network merging beyond §13.** Line coalescing (§13)
  chains touching segments; it does not build a routable graph or
  guarantee planarity.

---

## 9. Worked example (informative)

This file holds 1,000 buildings at three levels, z12 to z14. It comes from:

```bash
tylertoo overview tests/fixtures/realdata/open-buildings.parquet \
  buildings_overview.parquet --min-zoom 12 --max-zoom 14
```

### 9.1 Footer `geo:overviews` JSON

```json
{
  "version": "0.3.0",
  "grid_bits": 32,
  "levels": [
    {"index": 0, "gsd": 9.554628536701202, "zoom": 12, "features": 831},
    {"index": 1, "gsd": 4.777314268350601, "zoom": 13, "features": 989},
    {"index": 2, "gsd": 2.3886571341753005, "zoom": 14, "features": 1000}
  ]
}
```

### 9.2 Row-group table

| level | zoom | row group | rows entering | row groups a reader needs | features drawn |
|---|---|---|---|---|---|
| 0 | 12 | 0 | 831 | 0 | 831 |
| 1 | 13 | 1 | 158 | 0–1 | 989 |
| 2 | 14 | 2 | 11 | 0–2 | 1000 |

A z13 reader needs row groups 0–1 and the column `levels.l1`. Of the 1,000 rows,
989 draw at z13: 831 that enter at z12, and 158 that enter at z13.

### 9.3 Query a z12 renderer issues

At zoom 12, the target GSD is 9.55 m, so the renderer selects level 0:

```sql
-- level 0 (z12) inside a viewport given as grid cells
SELECT boundary_id, levels.l0
FROM 'buildings_overview.parquet'
WHERE level <= 0
  AND octet_length(levels.l0) > 0
  AND extent.xmin <= :maxx AND extent.xmax >= :minx
  AND extent.ymin <= :maxy AND extent.ymax >= :miny;
```

Over HTTP, the client reads the footer, finds that row group 0 is the only one
with `level` 0, compares the statistics of `extent` with the viewport, and
requests the `levels.l0` and attribute column chunks.

### 9.4 Query an analyst issues

This query returns the 1,000 source rows in source order:

```sql
SELECT * EXCLUDE (level, input_row, extent, levels, levels_coalesced_count)
FROM 'buildings_overview.parquet'
ORDER BY input_row;
```

---

## 10. Forward compatibility: GeoParquet 2.0 / native GEOMETRY

GeoParquet 2.0 introduces a Parquet-native `GEOMETRY`/`GEOGRAPHY` logical
type with native geometry statistics, which removes the need for a separate
covering column. For an overview file, this concerns the source geometry only:

1. **Covering → native statistics.** In a 2.0 overview file, native geometry
   statistics replace the covering column (§4.4). During the transition, 2.0
   files **dual-emit** the covering and the native statistics; the covering is
   dropped once 2.0 reader support is widespread.
2. **Footer key unchanged.** The `geo:overviews` key and its fields
   (`version`, `grid_bits`, and `levels[].index`, `gsd`, `zoom`, `features`)
   carry over, until the object is merged into the `geo` metadata (§3.1).
3. **Added columns unchanged.** `level`, `input_row`, `extent`, `levels`, and
   `levels_<name>` stay as they are. Level geometry stays packed.
4. **Version bump.** A 2.0 overview file uses a new format version and declares
   GeoParquet 2.0 in its `geo` metadata. Validators MUST accept native
   statistics in place of the covering when the file declares 2.0.

---

## 11. Design decisions (informative)

- **Key name (§3.1):** the format incubates under `geo:overviews`, designed for
  a verbatim move into the `geo` metadata through the official process.
- **CRS (§7.1):** the source geometry is EPSG:4326 or EPSG:3857; arbitrary
  projected CRSs are deferred.
- **Geometry-type collapse (§7.5):** opt-in, default off.
- **GeoParquet 2.0 (§10):** files dual-emit the covering and native statistics
  during the transition.

---

## 12. Point clustering

An OPTIONAL part of the format. A clustered file has one more per-level
attribute (§12.2) and one provenance member (§12.4). The requirements below
apply only to files whose footer has a `generalization.clustering` member with
`enabled: true`.

### 12.1 Model (normative)

Clustering applies to **point features only** (Point/MultiPoint rows;
lines and polygons are unaffected). It MUST be opt-in for producers, default
off.

At each level, the generalization engine's per-cell survivor
**absorbs** the point features that were thinned out of its cell at
that level's grid, instead of them simply vanishing. The accounting and sum
rules do not apply to the file of a data shard (`source_subset`, §3.5).

- **Accounting (strict).** At every level, every source point feature
  MUST be counted in the point count of exactly one point row that draws at
  that level: its own row if it survives the level, otherwise the row
  of the winner that absorbed it. A feature whose cell winner is
  itself removed after absorption (for example, by a density budget) MUST be
  re-assigned to a surviving point row of the same level. Which survivor is
  implementation-defined (tylertoo: the nearest).
- **Sum invariant (normative).** Consequently, at every level, the
  sum of the point counts over the point rows that draw at the level MUST equal
  the total source point-feature count exactly, including when a density
  budget or any other post-thinning drop mechanism is active.
- Absorption is **per level**: a feature absorbed at level `k` can draw
  itself, with its own, smaller cluster, at level `k+1`.
- The winner keeps its **own geometry** and its own values for every
  non-accumulated column. (DIVERGENCE from supercluster, which
  re-centers a cluster at its members' centroid: keeping the winner's
  geometry is deterministic and anchors the cluster at a real
  feature.)

### 12.2 Point count column (normative when clustering)

A clustered file MUST contain a per-level attribute (§4.1) with the point
count:

- **Column**: `levels_point_count`, published as `point_count` (recorded in
  metadata, §12.4, so readers need not hard-code it).
- **Type of each child**: `INT64`.
- **Domain**: `>= 1` where the row draws. Rows that are not points, and points
  that absorb no other point, carry `1`.
- At the **finest level** of a complete file, every value MUST be `1`.

Exported tiles may show point counts above 1 at the last zoom, though the file's finest level has 1.

### 12.3 Attribute accumulation (normative when used)

A writer MAY additionally aggregate **numeric** columns across each
cluster (the tippecanoe `--accumulate-attribute` convention). The per-level
attribute `levels_<column>` then holds, at each level, the `sum` | `max` |
`min` | `mean` over the winner plus the features it absorbed at that level:

- Aggregates MUST be computed per level **from source values** (never
  from a coarser level's already-aggregated values), so `mean` is exact
  at every level.
- Null member values do not contribute; a cluster with no non-null
  member keeps the winner's null.
- At the finest level, the value is the source value.
- The `sum` of a signed integer column MUST be `INT64`, and of an unsigned
  one `UINT64`, regardless of source width. A writer MUST NOT clamp a sum.
- Every other aggregate has the type of the source column; producers SHOULD
  prefer floating-point columns for `mean`.
- The source column itself keeps the source values (§2.4).

### 12.3.1 Category counts (normative when used)

A writer MAY count category values using §12.3 accumulation: each
source member contributes an implicit `1` to its category's count and
`0` to the others, combined by `sum` from source values at each level.
Counts MUST be per-level attributes published as `COLUMN:value`, so the column
is `levels_COLUMN:value`, and have type `INT64`. A null count where the row
draws MUST mean zero. A row that stands for one point MUST count `1` in
its own value's slot. A writer MAY group values into an `other`
slot; null source values MUST count there. Each row's category counts
MUST sum to its point count at every level it draws at.

### 12.4 Metadata (normative when clustering)

Clustering is recorded in the `generalization` provenance block
(§3.5) as its `Clustering` member:

```
Clustering := {
  "enabled":            true,
  "point_count_column": string,   // e.g. "point_count"
  "accumulated": [ { "column": string,
                     "op": "sum"|"max"|"min"|"mean" } ], // OPTIONAL
  "categories": { "column": string,
                  "values": [string] }                // OPTIONAL
}
```

When `clustering.enabled` is true, a validator MUST check §12.2, the sum
invariant of §12.1, and, when `categories` is present, that each row's category
counts sum to its point count (§12.3.1). §6.2 lists the checks.

### 12.5 Implementation note (informative)

tylertoo clusters points with the opt-in `--cluster`
flag, with optional accumulation via `--accumulate-attribute COL:OP`;
enabling clustering also changes the engine's point-thinning default
(a sparser grid is harmless when losers are summarized rather than
discarded). Engine defaults and tuning guidance live in
`docs/reference/tuning.md`; they are implementation choices, not
requirements of this spec.

---

## 13. Line coalescing

An OPTIONAL part of the format. A coalesced file has one more per-level
attribute (§13.2) and one provenance member (§13.4). The requirements below
apply only to files whose footer has a `generalization.coalescing` member with
`enabled: true`.

### 13.1 Model (normative)

Coalescing applies to **line features only** (LineString rows, and
MultiLineString rows whose only non-empty part has two or more
vertices, which chain as that part would; other MultiLineString rows
pass through unmerged, and points and polygons are unaffected). Whether a
producer enables it by default is an implementation choice (§13.5).

At each level coarser than the finest, BEFORE the visibility gate and
cell-winner thinning run, the generalization engine chains touching
compatible line segments into single "stroke" LineStrings:

- **Compatibility**: segments MUST chain only within the same class
  value of the active class-ranking column (when one is active); with
  no class ranking, all lines are compatible. Null class values are
  compatible with each other only.
- **Chaining**: endpoints are matched exactly first, then chain ends
  within a snap tolerance of `snap_tolerance_gsd_factor × gsd`
  (§13.3). Nodes of **degree 2** always continue a chain; junctions
  (three or more compatible endpoints) MUST terminate chains by
  default, preserving network topology. An implementation MAY
  optionally continue, through a junction, the pair(s) of lines that
  best continue each other within a bounded angular deviation from
  straight (stroke building).
- **Storage**: the merged line is the level geometry of its highest-priority
  member (the same priority order the cell-winner stage uses). That row keeps
  its own attribute values and carries the member count (§13.2). The other
  members draw nothing at that level.
- The visibility gate and thinning then evaluate the **merged
  chains**, so a chain of individually sub-visibility fragments
  survives as one visible artery. This ordering is the point of
  coalescing.

The **finest level of a complete file MUST NOT be coalesced** (§2.3).

### 13.2 Coalesced count column (normative when coalescing)

A coalesced file MUST contain a per-level attribute (§4.1) with the number of
merged lines, also when no line was merged:

- **Column**: `levels_coalesced_count`, published as `coalesced_count`
  (recorded in metadata, §13.4).
- **Type of each child**: `INT32`.
- **Domain**: `>= 1` where the row draws. Rows that are not lines, and lines
  that were not merged, carry `1`.
- At the **finest level** of a complete file, every value MUST be `1`.

### 13.3 Snap tolerance (normative)

The snap tolerance is expressed in GSD multiples so it scales with
each level's resolution: two endpoints closer than one ground sample
are indistinguishable at the level, so `1.0` is the natural default.
`0` restricts chaining to exact endpoint matches. Implementations MAY
realize the snap by grid quantization of endpoints (deterministic,
O(n)); the effective join distance then lies between 0 and √2 × the
tolerance.

### 13.4 Metadata (normative when coalescing)

Coalescing is recorded in the `generalization` provenance block
(§3.5) as its `Coalescing` member:

```
Coalescing := {
  "enabled":                   true,
  "snap_tolerance_gsd_factor": number,   // snap tolerance, × GSD (§13.3)
  "junction_angle":            number,   // degrees; 0 = strict degree-2
                                         // chaining (junction
                                         // continuation off, §13.1)
  "max_level_rows":            integer,  // per-level candidate-line
                                         // ceiling; levels with more
                                         // candidate lines were written
                                         // uncoalesced (counts all 1)
  "coalesced_count_column":    string,   // e.g. "coalesced_count"
  "merged":                    boolean   // OPTIONAL: whether any chain
                                         // joined >= 2 segments at any
                                         // planned coarser level
                                         // (including levels a
                                         // `zoom_ceiling` did not write)
}
```

`merged` is informative: it lets a consumer decide whether the count carries
information without scanning it. It describes the whole conversion, so a
partial file (§3.5 `zoom_ceiling`) agrees with the complete file. Readers MUST
tolerate its absence.

A writer that emits the `coalescing` block MUST include
`snap_tolerance_gsd_factor`, `junction_angle`, `max_level_rows`, and
`coalesced_count_column`, so that the coalescing is reproducible from the file
alone. Readers MUST treat an absent `junction_angle` or `max_level_rows` as
unknown, not as any default.

When `coalescing.enabled` is true, a validator MUST check §13.2. §6.2 lists the
checks.

With no limit set, tylertoo records its default ceiling in `max_level_rows`,
but memory limits or the bounded profile can stop joining below it.

### 13.5 Implementation note (informative)

tylertoo enables coalescing by default (opt-out via
`--no-coalesce-lines`) with junction continuation up to 60 degrees from
straight and a snap tolerance of `0` (only exactly equal endpoints join).
To bound memory, levels whose candidate line count or modeled geometry bytes
exceed a ceiling skip coalescing. With no limit set, the default guard also
skips joining above its lower threshold if the join would exceed the run's
memory allowance. A user-set limit or `--profile speed` skips that memory
check. Pass 1 decides once; a saved plan carries the decision for shards
and replays. When joins are skipped, the file still has the count (all `1`) and
the provenance block. Engine defaults and tuning guidance live in
`docs/reference/tuning.md`; they are implementation choices, not
requirements of this spec.

---

## 14. Embedded tile archive (`geo:pmtiles`)

A GeoParquet file can carry its rows unchanged (§2.1) and a PMTiles v3
archive of the same data. `geo:pmtiles` has its own version, independent
of `geo:overviews` (§3.7). This section specifies version `0.1.0`.

### 14.1 Layout (normative)

```text
PAR1 | row groups, page indexes | PMTiles v3 archive | FileMetaData | footer length | PAR1
```

- The archive MUST lie between the last data byte and the footer, ending
  at the footer. No offset of the original file
  moves: a reader that follows the footer reads the GeoParquet file as
  if the archive were absent.
- The archive MUST be a complete PMTiles v3 archive, copied byte for byte.
  PMTiles offsets are relative to the archive's first byte, so a reader
  reads byte `n` of the archive at file offset `offset + n`.
- The file MUST remain valid GeoParquet: its `geo` metadata is unchanged.

### 14.2 Footer entry (normative)

The footer's `key_value_metadata` MUST hold one entry with key
`geo:pmtiles` whose value is a JSON object:

| Member | Type | Meaning |
|---|---|---|
| `spec` | string | The version of this convention, `"0.1.0"`. |
| `offset` | integer | The archive's first byte, from the start of the file. |
| `length` | integer | The archive's size in bytes. |

The entry SHOULD be the last entry of `key_value_metadata`, so a reader
can find it in one read of the file's last few kilobytes without
decoding the whole footer. The archive's own header records the PMTiles
version, tile type, and compression; the entry MUST NOT repeat them.

Before writing, a writer MUST check that the archive and its proposed
footer entry pass the reader validation rules (§14.3). A file with a
valid archive MUST be stripped before another archive is baked into it.

A writer SHOULD rewrite only `key_value_metadata` and copy every other
footer byte. Removing the archive and its entry then restores the original
file byte for byte when its key-value list header uses the shortest Thrift
encoding, as Parquet writers do.

### 14.3 Reader validation (normative)

`spec` is a string `MAJOR.MINOR.PATCH`: three numbers, with no pre-release
or build suffix. An entry without `spec` is stale.

- A reader of 0.1 MUST refuse an entry whose MAJOR is not 0, reporting an
  error rather than treating it as stale. A writer MUST NOT replace such
  an entry.
- A reader of 0.1 reads later 0.x entries. A later 0.x MUST NOT change the
  meaning of what 0.1 defines.
- Readers MUST ignore members they do not recognize.

A reader MUST use the archive only when all of these hold, and MUST
otherwise treat the file as carrying no archive:

1. `offset >= 4` and `offset + length` equals the footer's first byte.
2. `length >= 127`, and the archive's first 127 bytes are a PMTiles v3 header.
3. Every section the header declares (root directory, metadata, leaf
   directories, tile data) ends within `length`.

A tool that rewrites a file's data while copying its footer metadata
can leave a `geo:pmtiles` entry whose offset no longer addresses an archive.
A tool that appends rows after the archive while keeping the entry also
leaves a stale entry.
These checks make such a stale entry harmless. A writer that bakes a new
archive into a file with a stale entry MUST replace the entry.

### 14.4 Implementation note (informative)

`tylertoo bake` writes and `tylertoo bake --strip` removes an embedded
archive. `tylertoo tiles --bake PATH` writes a baked copy of its input at
`PATH`. `stats`, `decode`, `merge`, and `serve` read a baked file like the
archive it carries; `serve` serves the embedded range as `/{name}.pmtiles`.
`pyramid` treats a baked file as GeoParquet input.

tylertoo's archive readers report an error for a file with a stale entry;
its GeoParquet readers ignore the entry.

---

## 15. Changelog

- **v0.3.0**: each source feature is one row, with its source geometry and a
  packed geometry for each level (§2, §4). `input_row` is required. The footer
  gains `grid_bits`, `levels[].index`, and `levels[].features`, and has no
  `mode`, `canonical_level`, or `levels[].row_group_end`. Point counts,
  coalesced counts, and accumulated attributes are stored per level (§12, §13).
  Integer sums are `INT64` or `UINT64` (§12.3).
  Readers refuse older versions.
  Optional embedded PMTiles archives use `geo:pmtiles` version `0.1.0` (§14).
- **v0.2.0 (2026-07-03)**: added point clustering and line coalescing.
- **v0.1.0 (2026-07-02)**: initial draft.
