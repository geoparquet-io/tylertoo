"""Random GeoParquet files, compared with the tiles they become.

Nothing here reads tylertoo's own reader: the archive is walked with
`pmtiles`, its tiles are decoded with `mapbox-vector-tile`, and geometry
is compared with shapely. Caps, validity and accounting are the checks of
scripts/verify_archive.py.
"""

from __future__ import annotations

import datetime
import decimal
import gzip
import itertools
import json
import math
import sys
import tempfile
from collections import Counter, defaultdict
from collections.abc import Iterator
from dataclasses import dataclass, field, replace
from pathlib import Path
from typing import Any

import pyarrow as pa  # type: ignore[import-untyped]
import pyarrow.parquet as pq  # type: ignore[import-untyped]
import pytest
import shapely  # type: ignore[import-untyped]
import shapely.geometry as sg  # type: ignore[import-untyped]
from hypothesis import assume, given, settings
from hypothesis import strategies as st
from pmtiles.tile import deserialize_directory, deserialize_header, tileid_to_zxy
from shapely import affinity

import tylertoo

sys.path.insert(0, str(Path(__file__).parents[3] / "scripts"))
import verify_archive as va  # type: ignore[import-not-found]

# Bugs the strategies and checks below step around. A fix deletes its line,
# and nothing else: that turns the random cases on, and an example whose
# line is left behind fails as XPASS.
UNFIXED: frozenset[str] = frozenset()

ROUNDING = 0.8  # tile units: a point moves at most sqrt(0.5)
CROSSING = 1.2  # more, for a crossing: it moves with both lines, and is rounded
GSD = 1 / 1024  # of a tile: what a factor of 1 simplifies to
UNIT = 4096  # tile units the generator places shapes in, at the finest zoom


# --- the archive ----------------------------------------------------------


@dataclass
class Archive:
    header: dict[str, Any]
    meta: dict[str, Any]
    tiles: dict[int, list[tuple[int, int, bytes]]] = field(default_factory=dict)
    # (z, x, y) -> layer -> its features, and the layer's extent
    layers: dict[tuple[int, int, int], dict[str, tuple[int, list[Any]]]] = field(
        default_factory=dict
    )

    def features(self) -> Iterator[tuple[tuple[int, int, int], int, Any]]:
        """Every feature, with its tile and the extent of that."""
        for zxy, layers in self.layers.items():
            for extent, features in layers.values():
                for feature in features:
                    yield zxy, extent, feature


def _entries(data: bytes, header: dict[str, Any]) -> Iterator[Any]:
    stack = [(header["root_offset"], header["root_length"])]
    while stack:
        at, length = stack.pop(0)
        for entry in deserialize_directory(data[at : at + length]):
            if entry.run_length == 0:
                at = header["leaf_directory_offset"] + entry.offset
                stack.append((at, entry.length))
            else:
                yield entry


def _check_directory(data: bytes, header: Any) -> bool:
    """The header's counts and zooms are those of the entries, if any."""
    entries = list(_entries(data, header))
    assert header["addressed_tiles_count"] == sum(e.run_length for e in entries)
    assert header["tile_entries_count"] == len(entries)
    assert header["tile_contents_count"] == len({e.offset for e in entries})
    if not entries:
        return False
    ends = entries[0].tile_id, entries[-1].tile_id + entries[-1].run_length - 1
    zooms = tuple(tileid_to_zxy(i)[0] for i in ends)
    assert zooms == (header["min_zoom"], header["max_zoom"])
    return True


def _decode(zxy: tuple[int, int, int], tile: bytes) -> dict[str, tuple[int, list[Any]]]:
    names = [layer.name for layer in va.TileData(tile).tile.layers]
    assert names, f"{zxy} has no layer"
    assert len(names) == len(set(names)), f"{zxy} repeats a layer"
    layers = {}
    for name in names:
        info: dict[str, int] = {}
        features = va.decode_features(*zxy, tile, name, True, info)
        assert features, f"{zxy} has the empty layer {name!r}"
        layers[name] = info["extent"], features
    return layers


def read_archive(data: bytes, decode: bool = True) -> Archive:
    """Check the header against a directory walk, and decode every tile."""

    def get(at: int, length: int) -> bytes:
        return data[at : at + length]

    header: Any = deserialize_header(get(0, va.HEADER_LEN))
    raw = get(header["metadata_offset"], header["metadata_length"])
    out = Archive(header, json.loads(gzip.decompress(raw)))
    if _check_directory(data, header):
        out.tiles = va.walk_tiles(get, header)
    if not decode:
        return out
    va.check_header(header)
    for z, tiles in out.tiles.items():
        for x, y, stored in tiles:
            tile = va.decompress(stored, header["tile_compression"])
            out.layers[z, x, y] = _decode((z, x, y), tile)
    drawn = {name for layers in out.layers.values() for name in layers}
    assert drawn <= {layer["id"] for layer in out.meta["vector_layers"]}
    return out


# --- the input ------------------------------------------------------------


def _size(z: int) -> int:
    return UNIT << z


def to_lonlat(shape: Any, z: int) -> Any:
    """`shape`, in tile units of the world at zoom `z`, in degrees."""
    n = _size(z)
    return shapely.transform(
        shape,
        lambda c: [
            (
                x / n * 360 - 180,
                math.degrees(math.atan(math.sinh(math.pi * (1 - 2 * y / n)))),
            )
            for x, y in c
        ],
    )


def to_units(shape: Any, size: int) -> Any:
    """`shape`, in degrees, in units of a world `size` wide.

    Only vertices move: an edge is straight in Web Mercator, as tippecanoe
    and tylertoo draw it, not in degrees.
    """

    def vertex(lon: float, lat: float) -> tuple[float, float]:
        y = 1 - math.asinh(math.tan(math.radians(lat))) / math.pi
        return (lon + 180) / 360 * size, y / 2 * size

    return shapely.transform(shape, lambda c: [vertex(*v) for v in c])


_STEP = st.integers(-8, 8)
_OFFSETS = st.lists(st.tuples(_STEP, _STEP), min_size=2, max_size=6)


@st.composite
def _star(draw: st.DrawFn, bowtie: bool = False) -> Any:
    """A polygon around the origin, concave or not, often with a hole."""
    if bowtie:
        a, c = draw(st.integers(4, 8)), draw(st.integers(4, 8))
        # One lobe is clearly the larger, and stays so when it is rounded.
        b, d = draw(st.permutations([draw(st.integers(1, 3)), 8]))
        return sg.Polygon([(-a, -b), (c, d), (c, -d), (-a, b)])
    radii = draw(st.lists(st.integers(1, 8), min_size=3, max_size=9))
    turn = 2 * math.pi / len(radii)
    ring = [
        (r * math.cos(i * turn), r * math.sin(i * turn)) for i, r in enumerate(radii)
    ]
    hole = 0.3 * min(radii)
    holes = [[(hole, 0), (0, hole), (-hole, 0), (0, -hole)]]
    return sg.Polygon(ring, holes if draw(st.booleans()) else [])


@st.composite
def _comb(draw: st.DrawFn) -> Any:
    teeth = draw(st.lists(st.integers(1, 8), min_size=1, max_size=4))
    boxes = [sg.box(2 * i, 0, 2 * i + 1, h) for i, h in enumerate(teeth)]
    return shapely.unary_union([sg.box(0, -1, 2 * len(teeth), 0), *boxes])


def _shapes() -> st.SearchStrategy[Any]:
    """Shapes about 16 across, to scale and place."""
    point = _OFFSETS.map(lambda c: sg.Point(c[0]))
    line = _OFFSETS.map(sg.LineString)
    polygon = st.one_of(_star(), _comb())
    if "self-crossing polygons" not in UNFIXED:
        polygon |= _star(bowtie=True)
    points = point
    if "MultiPoint clipping" not in UNFIXED:
        points = _OFFSETS.map(sg.MultiPoint)
    collection = st.tuples(points, line, polygon).map(sg.GeometryCollection)
    if "MultiPoint clipping" in UNFIXED:
        collection = point.map(lambda p: sg.GeometryCollection([p]))
    return st.one_of(
        point,
        points,
        line,
        st.lists(_OFFSETS, min_size=1, max_size=3).map(sg.MultiLineString),
        polygon,
        st.tuples(_star(), _star()).map(
            lambda p: sg.MultiPolygon([p[0], affinity.translate(p[1], 17)])
        ),
        collection,
    )


_EMPTY = st.sampled_from(
    [
        None,
        sg.Point(),
        sg.MultiPoint(),
        sg.LineString(),
        sg.Polygon(),
        sg.MultiPolygon(),
        sg.GeometryCollection(),
    ]
)


@st.composite
def _geometries(draw: st.DrawFn, z: int) -> list[Any]:
    """Shapes from under a tile unit to whole tiles, near tile corners."""
    n = 1 << z
    out = []
    for _ in range(draw(st.integers(1, 3))):
        # A tile corner, x = 0 and x = n being the date line.
        cx = draw(st.integers(0, n)) * UNIT
        cy = draw(st.integers(1, max(n - 1, 1))) * UNIT * (1 if n > 1 else 0.5)
        scale = draw(st.sampled_from([0.05, 0.25, 2, 20, 200]))
        if draw(st.integers(0, 3)) == 0:
            side = draw(st.integers(1, 6))
            out += [
                sg.box(
                    cx + i * scale,
                    cy + j * scale,
                    cx + (i + 1) * scale,
                    cy + (j + 1) * scale,
                )
                for i in range(side)
                for j in range(side)
            ]
            continue
        at = st.one_of(st.sampled_from([0, -80, 80]), st.integers(-2048, 2048))
        for shape, dx, dy in draw(
            st.lists(st.tuples(_shapes(), at, at), min_size=1, max_size=8)
        ):
            grown = affinity.scale(shape, scale, scale, origin=(0, 0))
            out.append(affinity.translate(grown, cx + dx, cy + dy))
    world = [to_lonlat(shape, z) for shape in out]
    for gap in draw(st.lists(_EMPTY, max_size=2)):
        world.insert(draw(st.integers(0, len(world))), gap)
    return world


_EPOCH = datetime.date(1970, 1, 1)
_WORDS = st.sampled_from(["", "a", 'é"\\', "x" * 300, "🗺", "b"])
_ROW = st.fixed_dictionaries(
    {
        "i": st.sampled_from([None, -(2**63), 2**63 - 1, 2**53 + 1, 0, -1]),
        "u": st.sampled_from([None, 2**64 - 1, 2**63, 0, 7]),
        "f": st.sampled_from([None, math.inf, -0.0, 0.1, 1e300]),
        "b": st.sampled_from([None, True, False]),
        "d": st.none() | st.dates(_EPOCH, datetime.date(2100, 1, 1)),
        "m": st.none() | st.decimals(-9999, 9999, places=2),
        "s": st.none() | _WORDS,
        "n": st.none() | st.lists(st.integers(-9, 9), max_size=2),
        "k": st.sampled_from([None, "a", "b", " "]),
    }
)
_TYPES = {
    "i": pa.int64(),
    "u": pa.uint64(),
    "f": pa.float64(),
    "b": pa.bool_(),
    "d": pa.date32(),
    "m": pa.decimal128(9, 2),
    "s": pa.string(),
    "n": pa.list_(pa.int64()),
    "k": pa.string(),
}


@dataclass
class Source:
    """Rows of one input file, by feature id."""

    zoom: int
    ids: list[int]
    geometries: list[Any]
    rows: list[dict[str, Any]]
    row_group: int

    def table(self) -> Any:
        columns = {
            name: pa.array([row[name] for row in self.rows], type_)
            for name, type_ in _TYPES.items()
        }
        wkb = [None if g is None else shapely.to_wkb(g) for g in self.geometries]
        columns["geometry"] = pa.array(wkb, pa.binary())
        columns["fid"] = pa.array(self.ids, pa.uint64())
        column = {"encoding": "WKB", "geometry_types": []}
        geo = {
            "version": "1.1.0",
            "primary_column": "geometry",
            "columns": {"geometry": column},
        }
        return pa.table(columns).replace_schema_metadata({"geo": json.dumps(geo)})

    def write(self, path: Path) -> str:
        pq.write_table(self.table(), path, row_group_size=self.row_group)
        return str(path)

    def only(self, rows: list[int]) -> Source:
        """These rows alone."""
        return replace(
            self,
            ids=[self.ids[i] for i in rows],
            geometries=[self.geometries[i] for i in rows],
            rows=[self.rows[i] for i in rows],
        )

    def layers(self, column: str) -> dict[str, list[int]]:
        """The rows of each layer that `column` names."""
        out: dict[str, list[int]] = defaultdict(list)
        for i, row in enumerate(self.rows):
            out[(row[column] or "").strip() or "_unknown"].append(i)
        return out

    def drawable(self) -> bool:
        return any(g is not None and not g.is_empty for g in self.geometries)


@st.composite
def sources(draw: st.DrawFn, zoom: int | None = None) -> Source:
    z = draw(st.integers(0, 9)) if zoom is None else zoom
    geometries = draw(_geometries(z))
    count = len(geometries)
    first = draw(st.sampled_from([0, 2**53, 2**64 - 200]))
    # A few rows repeated: values matter here, not how many there are.
    rows = draw(st.lists(_ROW, min_size=1, max_size=4))
    return Source(
        zoom=z,
        ids=list(draw(st.permutations(range(first, first + count)))),
        geometries=geometries,
        rows=[rows[i % len(rows)] for i in range(count)],
        row_group=draw(st.sampled_from([1, 5, 1000])),
    )


# The source-value oracle does not expect computed cluster properties.
_OPTIONS = st.fixed_dictionaries(
    {
        "min_zoom": st.integers(0, 9),
        "tile_buffer": st.sampled_from([5, 0, 64]),
        "extent": st.sampled_from([4096, 512, 8192]),
        "max_zoom_simplify_factor": st.sampled_from([0.0, None, 1.0]),
    },
    optional={
        "simplify_factor": st.sampled_from([0.0, 1.0, 4.0]),
        "density_drop": st.booleans(),
        "drop_rate": st.sampled_from([1.5, 2.5]),
        "coalesce_lines": st.booleans(),
        "collapse": st.just(True),
        "collapse_square": st.just(True),
        "point_thinning": st.sampled_from([0.0, 4.0]),
        "line_visibility": st.sampled_from([0.0, 4.0]),
        "polygon_visibility": st.sampled_from([0.0, 4.0]),
        "sort_key": st.sampled_from(["f", "u"]),
        "feature_order": st.sampled_from(["i", "u:desc"]),
        "row_group_size": st.sampled_from([3, 100]),
        "simple_clip_fastpath": st.booleans(),
    },
).filter(lambda o: not ("collapse" in o and "collapse_square" in o))
_CAPS = st.fixed_dictionaries(
    {
        "tile_size_limit": st.integers(200, 8000),
        "max_compressed_tile_size": st.integers(200, 4000),
        "size_valve": st.sampled_from(["merge", "drop"]),
        "valve_scope": st.sampled_from(["smooth", "tile", "zoom"]),
    }
)
_NO_CAPS = st.just({"tile_size_limit": 0, "max_compressed_tile_size": 0})
_SCHEDULE = st.fixed_dictionaries(
    {
        "workers": st.sampled_from([1, 2, 5]),
        "profile": st.sampled_from(["bounded", "speed"]),
        "read_batch_size": st.sampled_from([1, 7, 5000]),
    }
)


# --- the checks -----------------------------------------------------------


def _expected(value: Any) -> Any:
    if isinstance(value, datetime.date):
        return value.isoformat()
    if isinstance(value, decimal.Decimal):
        return float(value)
    return value


def check_values(archive: Archive, source: Source, without: str = "") -> None:
    """Every feature of every tile has the values of its source row."""
    rows = {
        fid: {k: _expected(v) for k, v in row.items() if v is not None and k != without}
        for fid, row in zip(source.ids, source.rows, strict=True)
    }
    for zxy, _, feature in archive.features():
        got = dict(feature["properties"])
        got.pop("coalesced_count", None)
        if "n" in got:
            got["n"] = json.loads(got["n"])
        assert got == rows[feature["id"]], f"{zxy} feature {feature['id']}"
        assert isinstance(got.get("b", True), bool)


def _by_dimension(shape: Any) -> dict[int, list[Any]]:
    """The non-empty simple parts of `shape`: points, lines, polygons."""
    out: dict[int, list[Any]] = {0: [], 1: [], 2: []}
    if hasattr(shape, "geoms"):
        for part in shape.geoms:
            for dimension, parts in _by_dimension(part).items():
                out[dimension] += parts
    elif not shape.is_empty:
        out[shapely.get_dimensions(shape)].append(shape)
    return out


def _filled(polygon: Any) -> Any:
    """What tippecanoe's `fill_type_positive` draws of a polygon.

    Of two lobes, the one that winds as the whole ring does: the larger.
    """
    if polygon.is_valid:
        return polygon
    valid = shapely.make_valid(polygon)
    return max(shapely.get_parts(valid), key=shapely.area)


def _merged(parts: list[Any]) -> Any:
    """The union of `parts`, a line of no length counting as a point."""
    solid = [
        sg.Point(p.coords[0])
        if p.geom_type == "LineString" and not p.length
        else _filled(p)
        for p in parts
        if not p.is_empty
    ]
    return shapely.union_all(solid)


def _extent(shape: Any) -> float:
    """How long the longest piece of `shape` is."""
    boxes = shapely.bounds(shapely.get_parts(shape))
    return max((math.hypot(b[2] - b[0], b[3] - b[1]) for b in boxes), default=0)


def _line_can_snap_away(line: Any, tolerance: float) -> bool:
    """A retained RDP chord can land entirely on one grid node."""
    start, end = line.coords[0], line.coords[-1]
    return (
        tolerance > 0
        and start != end
        and all(
            math.floor(a + 0.5) == math.floor(b + 0.5)
            for a, b in zip(start, end, strict=True)
        )
        and _extent(line) >= tolerance
        and line.hausdorff_distance(sg.LineString([start, end])) <= tolerance
    )


def check_part(
    parts: list[Any],
    drawn: list[tuple[Any, Any]],
    *,
    dimension: int,
    size: int,
    tolerance: float,
) -> None:
    """Compare drawn pieces to the source, allowing simplification and snapping."""
    near = ROUNDING + tolerance
    source = _merged(parts)
    copies = [affinity.translate(part, k * size) for k in (-1, 0, 1) for part in parts]
    whole = _merged(copies)
    if dimension == 2 and not sg.MultiPolygon(copies).is_valid:
        near += CROSSING
    stray = _merged([piece for piece, _ in drawn]).difference(whole.buffer(near))
    assert stray.is_empty, f"{source.wkt[:400]}: drawn at {stray.wkt[:400]}"
    # What touches the date line is drawn on either side of it, and a point on
    # the last latitude counts as outside the world.
    required = whole
    if dimension == 1 and tolerance > 0:
        required = _merged(
            [part for part in copies if not _line_can_snap_away(part, tolerance)]
        )
    wanted = required.intersection(sg.box(1, 1, size - 1, size - 1))
    if dimension == 2:
        wanted = wanted.buffer(-1)
    inside = _merged([piece.intersection(tile) for piece, tile in drawn])
    lost = wanted.difference(inside.buffer(near))
    # A piece may round to nothing in the corner of a tile.
    fine = lost.is_empty or (dimension > 0 and _extent(lost) < 1.5)
    assert fine, f"{source.wkt[:400]}: not drawn at {lost.wkt[:400]}"


def _finest_drawn(
    archive: Archive, zoom: int, unit: int
) -> dict[tuple[int, int], list[tuple[Any, Any]]]:
    drawn: dict[tuple[int, int], list[tuple[Any, Any]]] = defaultdict(list)
    for (z, x, y), extent, feature in archive.features():
        if z == zoom:
            assert extent == unit
            shape = sg.shape(feature["geometry"])
            shape = affinity.translate(shape, x * unit, y * unit)
            tile = affinity.translate(sg.box(0, 0, unit, unit), x * unit, y * unit)
            for dimension, parts in _by_dimension(shape).items():
                drawn[feature["id"], dimension] += [(part, tile) for part in parts]
    return drawn


def check_geometry(archive: Archive, source: Source, options: dict[str, Any]) -> None:
    """The finest zoom draws every source geometry, and nothing else.

    To a rounding, and to what `max_zoom_simplify_factor` lets a line move.
    """
    unit = options["extent"]
    simplify = options.get("max_zoom_simplify_factor")
    factors = (0, 0.25, 0) if simplify is None else [simplify] * 3
    drawn = _finest_drawn(archive, source.zoom, unit)
    size = unit << source.zoom
    for fid, geometry in zip(source.ids, source.geometries, strict=True):
        shape = to_units(geometry or sg.Point(), size)
        for dimension, parts in _by_dimension(shape).items():
            tolerance = factors[dimension] * GSD * unit
            pieces = drawn[fid, dimension]
            check_part(
                parts, pieces, dimension=dimension, size=size, tolerance=tolerance
            )


def check_tiles(archive: Archive, options: dict[str, Any]) -> None:
    """Nothing lies past the buffer."""
    # The merge valve draws a coarse grid half a unit back (#922).
    back = options.get("size_valve") == "merge"
    for zxy, extent, feature in archive.features():
        reach = math.ceil(options["tile_buffer"] * extent / 256) + back
        shape = sg.shape(feature["geometry"])
        least, most = min(shape.bounds[:2]), max(shape.bounds[2:])
        fits = -reach <= least and most <= extent + reach
        assert fits, f"{zxy} feature {feature['id']}: {shape.wkt[:400]}"


def check_lines(archive: Archive) -> None:
    """No line repeats a point: the MVT spec's LineTo moves the cursor."""
    for zxy, _, feature in archive.features():
        for line in _by_dimension(sg.shape(feature["geometry"]))[1]:
            again = any(a == b for a, b in itertools.pairwise(line.coords))
            assert not again, f"{zxy} feature {feature['id']}: {line.wkt[:400]}"


def check_tilestats(archive: Archive) -> None:
    stats = archive.meta.get("tilestats", {"layers": []})["layers"]
    drawn: Counter[str] = Counter()
    for layers in archive.layers.values():
        for name, (_, features) in layers.items():
            drawn[name] += len(features)
    assert {s["layer"]: s["count"] for s in stats if s["count"]} == dict(drawn)


def check_over_limit(scans: dict[int, Any], report: Any) -> None:
    over = {z["zoom"]: z["over_limit_tiles"] for z in report["export"]["zooms"]}
    for z, scan in scans.items():
        large = {tile for tile, _ in scan.over_compressed + scan.over_raw}
        assert len(large) == over[z], f"zoom {z}: {large}"


def check_accounting(
    archive: Archive, layer: str, source: Source, options: dict[str, Any], report: Any
) -> None:
    """verify_archive's strict checks: caps, validity, accounting.

    Without a report, validity and the declared properties.
    """
    held = defaultdict(list)
    for z, tiles in archive.tiles.items():
        for tile in tiles:
            if (z, *tile[:2]) in archive.layers:
                held[z].append(tile)
    if not held:
        return
    ids = report is not None
    caps = options["tile_size_limit"], options["max_compressed_tile_size"]
    compression = archive.header["tile_compression"]
    scans = va.strict_scan(held, layer, compression, caps, ids, 1)
    columns = [name for name in _TYPES if name != options.get("layer_column")]
    rows = len(source.ids), columns, source.ids
    checks = va.evaluate(scans, archive.meta, layer, report, caps, ids, False, rows)
    # A binding cap may leave a zoom fewer features than its parent has, and a
    # tile that cannot be made to fit is reported.
    known = ("monotone", "tile_size")
    failed = [c for c in checks if not c.ok and c.invariant not in known]
    assert not failed, failed
    if ids:
        check_over_limit(scans, report)


def check_layer(
    archive: Archive, layer: str, source: Source, options: dict[str, Any], report: Any
) -> None:
    """Every check, of the one layer that `source` was drawn in."""
    tiles = {
        zxy: {layer: ls[layer]} for zxy, ls in archive.layers.items() if layer in ls
    }
    archive = replace(archive, layers=tiles)
    check_accounting(archive, layer, source, options, report)
    check_tiles(archive, options)
    check_values(archive, source, options.get("layer_column", ""))
    if "repeated line points" not in UNFIXED:
        check_lines(archive)
    if not options["tile_size_limit"]:
        check_geometry(archive, source, options)


def build(source: Source, options: dict[str, Any]) -> tuple[Any, bytes]:
    """`tylertoo.convert` of `source`: its report and archive."""
    with tempfile.TemporaryDirectory() as tmp:
        given = source.write(Path(tmp) / "in.parquet")
        path = Path(tmp) / "out.pmtiles"
        known: Any = {"feature_id": "fid", "max_zoom": source.zoom, "workers": 3}
        report = tylertoo.convert(given, str(path), **(known | options))
        return report, path.read_bytes()


def build_and_check(source: Source, options: dict[str, Any]) -> bytes:
    """Convert and check it all: the archive."""
    report, data = build(source, options)
    archive = read_archive(data)
    if "tilestats" not in UNFIXED:
        check_tilestats(archive)
    if "layer_column" not in options:
        check_layer(archive, options["layer_name"], source, options, report)
        return data
    rows = source.layers(options["layer_column"])
    names = [part["layer"] for part in report["layers"]]
    assert {*names, *report["empty_layers"]} == set(rows)
    for name, part in zip(names, report["layers"], strict=True):
        # The layers' own reports miss what joining them to a cap merges.
        known = None if options["tile_size_limit"] else part
        check_layer(archive, name, source.only(rows[name]), options, known)
    return data


# --- the tests ------------------------------------------------------------

_BUILDS = st.tuples(_OPTIONS, _NO_CAPS | _CAPS).map(lambda parts: parts[0] | parts[1])


@given(source=sources(), options=_BUILDS, schedule=_SCHEDULE, layered=st.booleans())
def test_tiles_draw_their_source(
    source: Source, options: dict[str, Any], schedule: Any, layered: bool
) -> None:
    """What is decoded is the input, and does not depend on scheduling."""
    options["min_zoom"] = min(options["min_zoom"], source.zoom)
    options["layer_name"] = "l"
    if not source.drawable():
        with pytest.raises(RuntimeError, match="no output rows"):
            build(source, options)
        return
    if layered and not read_archive(build(source, options)[1]).tiles:
        # One layer without a tile is no error.
        return
    if layered:
        del options["layer_name"]
        options["layer_column"] = "k"
    data = build_and_check(source, options)
    assert data == build(source, options | schedule)[1], schedule


_EXAMPLES: dict[str, list[Any]] = {
    "MultiPoint clipping": [
        sg.MultiPoint([(100, 100), (9000, 9000)]),
        sg.GeometryCollection([sg.LineString([(100, 100), (9000, 9000)])]),
    ],
    "self-crossing polygons": [
        sg.Polygon([(200, 100), (600, 500), (600, 100), (200, 400)]),
        sg.Polygon([(3800, 100), (4200, 500), (4200, 100), (3800, 400)]),
    ],
    "repeated line points": [sg.LineString([(100, 100), (100, 100.1), (200, 100)])],
    "tilestats": [
        sg.box(20 * i, 30 * j, 20 * i + 15, 30 * j + 20)
        for i in range(8)
        for j in range(2)
    ],
}


_UNFIXED = pytest.mark.xfail(strict=True, raises=AssertionError)


@pytest.mark.parametrize(
    "bug",
    [pytest.param(bug, marks=[_UNFIXED] * (bug in UNFIXED)) for bug in _EXAMPLES],
)
def test_fixed_bugs(bug: str, monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setattr(sys.modules[__name__], "UNFIXED", UNFIXED - {bug})
    shapes = [to_lonlat(shape, 2) for shape in _EXAMPLES[bug]]
    ids = list(range(len(shapes)))
    rows = [dict.fromkeys(_TYPES) | {"k": "ab"[i // 2 % 2]} for i in ids]
    options: Any = {
        "tile_buffer": 5,
        "extent": 4096,
        "max_zoom_simplify_factor": 0.0,
    }
    options |= {"tile_size_limit": 0, "max_compressed_tile_size": 0}
    if bug == "tilestats":
        # Layers joined past a cap are encoded again.
        options |= {"layer_column": "k", "tile_size_limit": 300}
    else:
        options["layer_name"] = "l"
    build_and_check(Source(2, ids, shapes, rows, 1000), options)


def test_nearly_closed_line_can_snap_to_one_point() -> None:
    shapes = [
        sg.Point(100, 100),
        sg.MultiLineString(
            [[(1.75, 2048), (0, 2046.25), (0.75, 2050), (1.5, 2047.75)]]
        ),
    ]
    source = Source(
        0,
        [0, 1],
        [to_lonlat(shape, 0) for shape in shapes],
        [dict.fromkeys(_TYPES)] * 2,
        1,
    )
    options = {
        "min_zoom": 0,
        "layer_name": "l",
        "tile_buffer": 5,
        "extent": 4096,
        "tile_size_limit": 0,
        "max_compressed_tile_size": 0,
    }
    for factor in (0.0, 1.0):
        build_and_check(source, options | {"max_zoom_simplify_factor": factor})


# Each job is a process.
@settings(max_examples=settings().max_examples // 5)
@given(source=sources(), options=_BUILDS, shards=st.integers(1, 3), data=st.data())
def test_shards_draw_the_same_tiles(
    source: Source, options: dict[str, Any], shards: int, data: st.DataObject
) -> None:
    # A shard cannot see what a whole zoom needs.
    assume(options.get("valve_scope") != "zoom")
    assume(source.zoom and source.drawable())
    pivot = data.draw(st.integers(1, source.zoom))
    options |= {"layer_name": "l", "min_zoom": min(options["min_zoom"], pivot - 1)}
    options["cluster"] = data.draw(st.booleans())
    whole = read_archive(build(source, options)[1])
    split = {"shards": shards, "pivot": pivot}
    sharded = read_archive(build(source, options | split)[1])
    assert sharded.tiles == whole.tiles
    # A merge leaves an archive without tiles out of the layer's zooms.
    declared = [
        [(layer["id"], layer["fields"]) for layer in a.meta["vector_layers"]]
        for a in (sharded, whole)
    ]
    assert not whole.tiles or declared[0] == declared[1]
    if "tilestats" not in UNFIXED:
        check_tilestats(sharded)


_PYRAMID_OPTIONS = {
    "tile_buffer",
    "extent",
    "max_zoom_simplify_factor",
    "simple_clip_fastpath",
    "feature_order",
    "tile_size_limit",
    "max_compressed_tile_size",
    "size_valve",
    "valve_scope",
}


@settings(max_examples=settings().max_examples // 3)
@given(source=sources(), other=sources(), options=_BUILDS, schedule=_SCHEDULE)
def test_a_pyramid_draws_every_band(
    source: Source, other: Source, options: dict[str, Any], schedule: Any
) -> None:
    assume(source.drawable() and other.drawable())
    lowest = options["min_zoom"]
    options = {k: v for k, v in options.items() if k in _PYRAMID_OPTIONS}
    layers = {"a": source, "b": other}
    del schedule["read_batch_size"]
    with tempfile.TemporaryDirectory() as tmp:
        bands = [
            f"{min(lowest, s.zoom)}-{s.zoom}:{s.write(Path(tmp) / name)}:{name}"
            for name, s in layers.items()
        ]
        path = Path(tmp) / "out.pmtiles"
        built = []
        options |= {"feature_id": "fid", "allow_missing_zooms": True}
        for given in (options, options | schedule):
            tylertoo.pyramid(bands, str(path), **given)
            built.append(path.read_bytes())
    assert built[0] == built[1], schedule
    archive = read_archive(built[0])
    if "tilestats" not in UNFIXED:
        check_tilestats(archive)
    for name, s in layers.items():
        check_layer(archive, name, s, options, None)
