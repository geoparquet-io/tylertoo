"""One set of features, written every way Parquet and GeoParquet allow.

Whatever the layout, the tiles are those of the canonical file (WKB in a
`binary` column, plain strings, one codec) to the byte, or the refusal is on
the list in `test_refused_layouts`.
"""

from __future__ import annotations

import json
import tempfile
from pathlib import Path
from typing import Any

import pyarrow as pa  # type: ignore[import-untyped]
import pyarrow.parquet as pq  # type: ignore[import-untyped]
import pytest
import shapely  # type: ignore[import-untyped]
import shapely.geometry as sg  # type: ignore[import-untyped]
import test_random_tiles as tiles
from hypothesis import given
from hypothesis import strategies as st
from shapely import affinity

import tylertoo

ZOOM = 4

# Lists around the coordinates of each native encoding of GeoParquet 1.1.
NATIVE = {
    "point": 0,
    "linestring": 1,
    "multipoint": 1,
    "polygon": 2,
    "multilinestring": 2,
    "multipolygon": 3,
}


def _geometry(encoding: str) -> st.SearchStrategy[Any]:
    """Shapes of one type, somewhere in the world."""
    # Near each other, so that low zooms thin them.
    corner = st.tuples(st.integers(0, 20), st.integers(40, 60))
    line = corner.map(lambda c: [c, (c[0] + 9, c[1] + 3), (c[0] + 2, c[1] + 8)])
    holed = corner.map(
        lambda c: sg.box(c[0], c[1], c[0] + 9, c[1] + 8).difference(
            sg.box(c[0] + 2, c[1] + 2, c[0] + 3, c[1] + 4)
        )
    )
    return {
        "point": corner.map(sg.Point),
        "multipoint": corner.map(lambda c: sg.MultiPoint([c])),
        "linestring": line.map(sg.LineString),
        "multilinestring": st.lists(line, min_size=1, max_size=3).map(
            sg.MultiLineString
        ),
        "polygon": holed,
        "multipolygon": holed.map(
            lambda p: sg.MultiPolygon([p, affinity.translate(p, 20)])
        ),
    }[encoding]


def _coordinates(shape: Any) -> Any:
    """`shape` as nested lists, as deep as its native encoding."""
    if hasattr(shape, "geoms"):
        return [_coordinates(part) for part in shape.geoms]
    if shape.geom_type == "Polygon":
        return [_coordinates(ring) for ring in (shape.exterior, *shape.interiors)]
    points = [dict(zip("xyz", c, strict=False)) for c in shape.coords]
    return points[0] if shape.geom_type == "Point" else points


def native(encoding: str, geometries: list[Any], large: bool = False) -> Any:
    axes = "xyz" if any(g is not None and g.has_z for g in geometries) else "xy"
    type_ = pa.struct([pa.field(axis, pa.float64(), nullable=False) for axis in axes])
    for _ in range(NATIVE[encoding]):
        type_ = pa.large_list(type_) if large else pa.list_(type_)
    return pa.array([None if g is None else _coordinates(g) for g in geometries], type_)


def table(geometry: Any, text: Any, raw: Any, **how: Any) -> Any:
    """A GeoParquet table. `how` may set `name`, `encoding`, `version`, and
    the GeoArrow `extension` name of the geometry."""
    name = how.get("name", "geometry")
    column = {"encoding": how.get("encoding", "WKB"), "geometry_types": []}
    geo = {
        "version": how.get("version", "1.1.0"),
        "primary_column": name,
        "columns": {name: column},
    }
    extension = how.get("extension")
    fields = [
        pa.field("fid", pa.int64()),
        pa.field("class", text.type),
        pa.field("raw", raw.type),
        pa.field(name, geometry.type).with_metadata(
            {"ARROW:extension:name": extension} if extension else {}
        ),
    ]
    columns = [pa.array(range(len(geometry)), pa.int64()), text, raw, geometry]
    schema = pa.schema(fields, {"geo": json.dumps(geo)})
    return pa.Table.from_arrays(columns, schema=schema)


def _check_baked(source: Path, archive: Path, options: dict[str, Any]) -> None:
    """With its archive baked in, `source` reads as both, and strips back."""
    folder = source.parent / "baked"
    folder.mkdir()
    # The same stem, which names the layer.
    baked, again, plain = (folder / n for n in ("in.parquet", "again", "plain"))
    tylertoo.bake(str(source), str(archive), str(baked))
    tylertoo.convert(str(baked), str(again), **options)
    assert again.read_bytes() == archive.read_bytes()
    assert tylertoo.stats(str(baked)) == tylertoo.stats(str(archive))
    decoded = [folder / "ours", folder / "theirs"]
    for one, out in zip((baked, archive), decoded, strict=True):
        tylertoo.decode(str(one), str(out))
    assert decoded[0].read_bytes() == decoded[1].read_bytes()
    tylertoo.strip(str(baked), str(plain))
    assert plain.read_bytes() == source.read_bytes()


def convert(
    source: Any, options: dict[str, Any], baked: bool = False, **layout: Any
) -> Any:
    """The tiles, metadata and skipped columns of `source`."""
    with tempfile.TemporaryDirectory() as tmp:
        given, out = Path(tmp) / "in.parquet", Path(tmp) / "out.pmtiles"
        rows = layout.pop("row_group_size", None)
        with pq.ParquetWriter(given, source.schema, **layout) as writer:
            writer.write_table(source, rows)
            if not layout.get("store_schema", True):
                writer.add_key_value_metadata(source.schema.metadata)
        known: Any = {
            "min_zoom": 0,
            "max_zoom": ZOOM,
            "feature_id": "fid",
            "workers": 2,
        }
        report = tylertoo.convert(str(given), str(out), **known, **options)
        archive = tiles.read_archive(out.read_bytes(), decode=False)
        if baked:
            _check_baked(given, out, {**known, **options})
    parts: Any = report.get("layers", [report])
    skipped = [
        [column["name"] for column in part["export"]["skipped_property_columns"]]
        for part in parts
    ]
    return archive.tiles, archive.meta, skipped


_TEXT = [
    pa.large_string(),
    pa.string_view(),
    pa.dictionary(pa.int8(), pa.string()),
    pa.dictionary(pa.int32(), pa.large_string()),
]
_RAW = [pa.large_binary(), pa.binary_view(), pa.dictionary(pa.int32(), pa.binary())]
# The column picks the rank by itself where its values are road classes.
_CLASSES = ["motorway", "residential", "é", None]
_SINKS = st.sampled_from(
    [
        {},
        {"tile_format": "mlt"},
        {"layer_column": "class"},
        {"filter": "class = 'motorway'"},
        {"class_rank_column": "class", "class_ranks": {"motorway": 2.0, "é": 1.0}},
        {"include_properties": ["class", "fid"]},
        {"cluster": True, "cluster_categories": "class"},
    ]
)


def _cast(array: Any, type_: Any) -> Any:
    if pa.types.is_dictionary(type_):
        plain = array.dictionary_encode()
        values = plain.dictionary.cast(type_.value_type)
        indices = plain.indices.cast(type_.index_type)
        return pa.DictionaryArray.from_arrays(indices, values)
    return array.cast(type_)


def _wkb(draw: st.DrawFn, geometries: list[Any]) -> Any:
    flavors: list[dict[str, Any]] = [
        {"byte_order": 0},
        {"flavor": "iso"},
        {"flavor": "extended", "include_srid": True},
    ]
    how = draw(st.sampled_from(flavors))
    known = [g and shapely.set_srid(g, 4326) for g in geometries]
    stored = pa.array([g and shapely.to_wkb(g, **how) for g in known], pa.binary())
    return _cast(stored, draw(st.sampled_from([pa.binary(), *_RAW])))


_LAYOUTS = st.fixed_dictionaries(
    {
        "compression": st.sampled_from(
            ["none", "snappy", "gzip", "brotli", "lz4", "zstd"]
        ),
        "data_page_version": st.sampled_from(["1.0", "2.0"]),
        "row_group_size": st.sampled_from([1, 3, 1000]),
        "use_dictionary": st.booleans(),
        "write_statistics": st.booleans(),
        "write_page_index": st.booleans(),
        "write_page_checksum": st.booleans(),
        "store_schema": st.booleans(),
    }
)


@st.composite
def _files(draw: st.DrawFn) -> tuple[Any, Any, dict[str, Any]]:
    """A canonical table, one with the same rows, and how to write that."""
    encoding = draw(st.sampled_from(sorted(NATIVE)))
    shapes = draw(st.lists(_geometry(encoding), min_size=1, max_size=9))
    geometries = [*shapes, *draw(st.lists(st.none(), max_size=4))]
    # The filter needs a row, and the last row groups may be all null.
    texts = pa.array((_CLASSES * 4)[: len(geometries)], pa.string())
    raws = texts.cast(pa.binary())
    wkb = pa.array([g and shapely.to_wkb(g) for g in geometries], pa.binary())
    how: dict[str, Any] = {
        "name": draw(
            st.sampled_from(["geometry", "geom", "SHAPE", "geo.metry", "Géo"])
        ),
        "version": draw(st.sampled_from(["1.1.0", "1.0.0"])),
    }
    layout = draw(_LAYOUTS)
    high = draw(st.booleans())
    solid = [g and shapely.force_3d(g, 5.0) if high else g for g in geometries]
    if draw(st.booleans()):
        how["encoding"] = encoding
        how["extension"] = draw(st.sampled_from([None, f"geoarrow.{encoding}"]))
        geometry = native(encoding, solid, large=draw(st.booleans()))
    else:
        geometry = _wkb(draw, solid)
    text = _cast(texts, draw(st.sampled_from(_TEXT)))
    raw = _cast(raws, draw(st.sampled_from(_RAW)))
    return table(wkb, texts, raws), table(geometry, text, raw, **how), layout


@given(files=_files(), sink=_SINKS)
def test_every_layout_draws_the_same_tiles(
    files: tuple[Any, Any, dict[str, Any]], sink: dict[str, Any]
) -> None:
    canonical, other, layout = files
    drawn = convert(other, sink, baked=True, **layout)
    assert drawn == convert(canonical, sink)


_POINTS = [sg.Point(1, 2), sg.Point(3, 4)]
_WKB = [shapely.to_wkb(p) for p in _POINTS]


@pytest.mark.parametrize(
    ("geometry", "encoding", "extension", "message"),
    [
        pytest.param(
            pa.array([[1.0, 2.0], [3.0, 4.0]], pa.list_(pa.float64(), 2)),
            "point",
            None,
            'column "geometry" the encoding "point"',
            id="interleaved coordinates",
        ),
        pytest.param(
            pa.array([{"y": 2.0, "x": 1.0}] * 2, pa.struct([("y", "f8"), ("x", "f8")])),
            "point",
            None,
            'column "geometry" the encoding "point"',
            id="y before x",
        ),
        pytest.param(
            native("point", _POINTS),
            "polygon",
            None,
            'column "geometry" the encoding "polygon"',
            id="points declared polygons",
        ),
        pytest.param(
            native("point", _POINTS),
            "WKB",
            None,
            'column "geometry" the encoding "WKB", but the file stores it as',
            id="points declared WKB",
        ),
        pytest.param(
            pa.array(_WKB, pa.binary(21)),
            "WKB",
            None,
            'column "geometry" the encoding "WKB", but the file stores it as',
            id="WKB of a fixed size",
        ),
    ],
)
def test_refused_layouts(
    geometry: Any, encoding: str, extension: str | None, message: str
) -> None:
    """What GeoParquet does not allow is refused, and says why."""
    text = pa.array(["a", "b"])
    source = table(geometry, text, text, encoding=encoding, extension=extension)
    with pytest.raises((RuntimeError, ValueError), match=message):
        convert(source, {})


_AT = {"x": 30.0, "y": 40.0}
_RING = [{"x": x, "y": y} for x, y in [(1, 1), (9, 1), (9, 9), (1, 1)]]
_HOLES: dict[str, list[Any]] = {
    "point": [{"x": None, "y": 40.0}, {"x": 30.0, "y": None}],
    "linestring": [[_AT, None, _AT], [_AT, {"x": 1.0, "y": None}]],
    "multipoint": [[_AT, None], [{"x": None, "y": 1.0}]],
    "polygon": [[[*_RING[:2], None, *_RING[2:]]], [_RING, None]],
    "multilinestring": [[[_AT, None, _AT]], [None, _RING]],
    "multipolygon": [[[[None, *_RING]]], [[_RING, None]], [None, [_RING]]],
}


@pytest.mark.parametrize("annotated", [False, True])
@pytest.mark.parametrize(
    ("encoding", "hole"), [(e, hole) for e, holes in _HOLES.items() for hole in holes]
)
def test_a_null_inside_a_geometry_is_refused(
    encoding: str, hole: Any, annotated: bool
) -> None:
    """There is no coordinate to draw. A null geometry is only skipped."""
    type_ = pa.struct([("x", pa.float64()), ("y", pa.float64())])
    for _ in range(NATIVE[encoding]):
        type_ = pa.list_(type_)
    text = pa.array(["a", "b"])
    source = table(
        pa.array([None, hole], type_),
        text,
        text,
        encoding=encoding,
        extension=f"geoarrow.{encoding}" if annotated else None,
    )
    with pytest.raises(RuntimeError, match='column "geometry" has a null inside'):
        convert(source, {})
