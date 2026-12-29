"""Hypothesis over the option surface (#677; replaces mutation testing).

Core owns option validation. The oracle below is the documented range of
each option (docs/reference/tuning.md, the CLI help, core's own tests), not
core's code, so a loosened bound fails: a refused value raises
``tylertoo.ConfigError`` (a ``ValueError``) naming the argument before the
input is read; an accepted value fails later, on the missing input.
"""

from __future__ import annotations

import gzip
import json
import math
import struct
import tempfile
from collections.abc import Callable
from pathlib import Path
from typing import Any

import mapbox_vector_tile  # type: ignore[import-untyped]
import pyarrow as pa  # type: ignore[import-untyped]
import pyarrow.parquet as pq  # type: ignore[import-untyped]
import pytest
import test_cli
from hypothesis import given, settings
from hypothesis import strategies as st
from pmtiles.reader import MmapSource, Reader, all_tiles

import tylertoo

MISSING = "/nonexistent/tylertoo-677/never-read.parquet"
FIXTURE = Path(__file__).parents[3] / "tests/fixtures/realdata/open-buildings.parquet"


def _finite_ge(low: float) -> Callable[[float], bool]:
    return lambda v: math.isfinite(v) and v >= low


# keyword -> (strategy, name in the message, documented-valid, documented-invalid)
_INTS = st.integers(min_value=-5, max_value=2_000_000)
_FLOATS = st.one_of(st.floats(), st.sampled_from([0.0, 0.5, 1.0, 2.0]))
_KNOBS: dict[str, Any] = {
    "read_batch_size": (
        _INTS,
        "read-batch-size",
        lambda v: 1 <= v <= 1_048_576,
        lambda v: not 1 <= v <= 1_048_576,
    ),
    "extent": (_INTS, "extent", lambda v: v >= 1, lambda v: v == 0),
    "simplify_factor": (
        _FLOATS,
        "simplify.factor",
        _finite_ge(0),
        lambda v: not (math.isfinite(v) and v >= 0),
    ),
    # Documented "exponent (>=1)".
    "drop_gamma": (
        _FLOATS,
        "drop.gamma",
        _finite_ge(1),
        lambda v: not (math.isfinite(v) and v >= 1),
    ),
}
# Boundary values, so a loosened bound fails deterministically.
_BOUNDARIES: list[tuple[str, Any]] = [
    ("read_batch_size", v) for v in (0, 1, 2, 1_048_575, 1_048_576, 1_048_577)
] + [("extent", 0), ("extent", 1), ("extent", 4096)]
_BOUNDARIES += [
    (k, v)
    for k in ("simplify_factor", "drop_gamma")
    for v in (math.nan, math.inf, -math.inf)
]
_BOUNDARIES += [
    ("simplify_factor", 0.0),
    ("simplify_factor", -1.0),
    ("drop_gamma", 1.0),
]


def _outcome(keyword: str, value: object) -> BaseException:
    kwargs: dict[str, Any] = {keyword: value}
    with tempfile.TemporaryDirectory() as tmp:
        try:
            # `max_zoom="auto"` reads the input to pick a zoom, so a rule
            # checked after it would surface as the missing input's error.
            tylertoo.convert(
                MISSING, str(Path(tmp) / "o.pmtiles"), max_zoom="auto", **kwargs
            )
        except Exception as exc:
            return exc
    raise AssertionError("the input is missing, so something must fail")


def _check(keyword: str, value: Any) -> None:
    _, needle, valid, invalid = _KNOBS[keyword]
    exc = _outcome(keyword, value)
    refused = isinstance(exc, tylertoo.ConfigError)
    if valid(value):
        assert not refused, f"{keyword}={value!r} is documented valid: {exc}"
    if invalid(value):
        assert refused, f"{keyword}={value!r} is documented invalid: {exc!r}"
    if refused:
        assert isinstance(exc, ValueError)
        names = (keyword, keyword.replace("_", "-"), needle, needle.replace(".", "-"))
        assert any(n in str(exc) for n in names), f"{keyword}={value!r}: {exc}"
    else:
        assert isinstance(exc, RuntimeError), repr(exc)


@pytest.mark.parametrize(("keyword", "value"), _BOUNDARIES)
def test_documented_boundaries(keyword: str, value: Any) -> None:
    _check(keyword, value)


@settings(max_examples=40, deadline=None)
@given(data=st.data(), keyword=st.sampled_from(sorted(_KNOBS)))
def test_documented_ranges(data: st.DataObject, keyword: str) -> None:
    _check(keyword, data.draw(_KNOBS[keyword][0]))


@pytest.mark.parametrize("value", [0.0, 0.5, -1.0])
def test_drop_gamma_below_one_is_refused(value: float) -> None:
    assert isinstance(_outcome("drop_gamma", value), tylertoo.ConfigError)


@settings(max_examples=6, deadline=None)
@given(extent=st.integers(min_value=256, max_value=8192))
def test_accepted_extent_builds_an_archive(extent: int) -> None:
    """An accepted extent is not just unrefused: a real export honors it."""
    with tempfile.TemporaryDirectory() as tmp:
        ovr, pm = Path(tmp) / "o.parquet", Path(tmp) / "o.pmtiles"
        tylertoo.overview(
            str(FIXTURE), str(ovr), min_zoom=13, max_zoom=14, polygon_visibility=0.0
        )
        report = tylertoo.export_pmtiles(str(ovr), str(pm), extent=extent)
        assert report["total_tiles"] > 0
        assert pm.read_bytes()[:8] == b"PMTiles\x03"


# #840: the options that chose the level-banded overview file. #767: the fill.
_REMOVED = st.dictionaries(
    st.sampled_from(["mode", "cogp_compat", "coverage_fill"]),
    st.one_of(
        st.sampled_from(["duplicating", "partitioning"]),
        st.booleans(),
        st.none(),
        st.text(max_size=8),
    ),
    min_size=1,
)
_OTHERS = st.fixed_dictionaries(
    {},
    optional={
        "cluster": st.booleans(),
        "verbatim": st.booleans(),
        "coalesce_lines": st.booleans(),
        "simplify_factor": st.floats(min_value=0, max_value=4),
        "row_group_size": st.integers(min_value=1, max_value=10_000),
    },
)


def _pyramid(source: str, output: str, **options: Any) -> Any:
    return tylertoo.pyramid([f"0-2:{source}"], output, **options)


@settings(max_examples=60, deadline=None)
@given(
    function=st.sampled_from(
        [tylertoo.overview, tylertoo.convert, tylertoo.export_pmtiles, _pyramid]
    ),
    removed=_REMOVED,
    others=_OTHERS,
)
def test_a_removed_option_is_refused_by_name(
    function: Callable[..., Any], removed: dict[str, Any], others: dict[str, Any]
) -> None:
    """Whatever its value and whatever else is set: before anything is read."""
    with (
        tempfile.TemporaryDirectory() as tmp,
        pytest.raises(tylertoo.ConfigError, match=r"was removed.*Drop the option") as e,
    ):
        function(MISSING, str(Path(tmp) / "out"), **others, **removed)
    assert any(str(e.value).startswith(name) for name in removed)


@settings(max_examples=40, deadline=None)
@given(others=_OTHERS)
def test_what_remains_never_mentions_a_removed_option(others: dict[str, Any]) -> None:
    """Without them, the same calls get as far as the missing input."""
    with (
        tempfile.TemporaryDirectory() as tmp,
        pytest.raises(RuntimeError, match="cannot open") as e,
    ):
        tylertoo.overview(MISSING, str(Path(tmp) / "out.parquet"), **others)
    assert "removed" not in str(e.value)


# Keyword -> values that change what the archive holds.
_BUILD = st.fixed_dictionaries(
    {},
    optional={
        "min_zoom": st.integers(0, 12),
        "cluster": st.booleans(),
        "simplify_factor": st.floats(min_value=0, max_value=4),
        "polygon_visibility": st.floats(min_value=0, max_value=8),
        "point_thinning": st.floats(min_value=0, max_value=4),
        "drop_gamma": st.floats(min_value=1, max_value=3),
        "collapse": st.booleans(),
        "collapse_square": st.booleans(),
        "tile_buffer": st.integers(0, 256),
        "extent": st.integers(9, 13).map(lambda bits: 1 << bits),
        "tile_size_limit": st.integers(0, 20_000),
        "size_valve": st.sampled_from(["merge", "drop"]),
        "valve_scope": st.sampled_from(["smooth", "tile", "zoom"]),
        "sort_key": st.sampled_from(["confidence", "area_in_meters"]),
        "filter": st.sampled_from(["confidence > 0.7", "area_in_meters <= 100"]),
        "exclude_properties": st.lists(
            st.sampled_from(["full_plus_code", "area_in_meters"]), max_size=2
        ),
        "read_batch_size": st.integers(1, 5_000),
        "row_group_size": st.integers(1, 5_000),
    },
)
_FLAGS = {
    "tile_size_limit": "max-tile-size",
    "exclude_properties": "exclude-property",
}


def _untimed(report: str) -> Any:
    """`report` without its times and the free memory, which vary by run."""

    def kept(fields: dict[str, Any]) -> dict[str, Any] | None:
        if fields.get("kind") == "memory_budget":
            return None
        return {k: v for k, v in fields.items() if not k.endswith("_secs")}

    return json.loads(report, object_hook=kept)


@settings(max_examples=12, deadline=None)
@given(options=_BUILD, workers=st.integers(1, 8))
def test_the_binding_builds_what_the_cli_does(
    options: dict[str, Any], workers: int
) -> None:
    """Same archive and report, whatever the workers, or both fail."""
    flags = []
    for keyword, value in options.items():
        flag = "--" + _FLAGS.get(keyword, keyword).replace("_", "-")
        for one in value if isinstance(value, list) else [value]:
            if one is not False:
                flags.append(flag if one is True else f"{flag}={one}")
    with tempfile.TemporaryDirectory() as tmp:
        ours, theirs, report = (Path(tmp) / n for n in ("a", "b", "report"))
        args = ["tiles", str(FIXTURE), str(theirs), "--max-zoom=14", *flags]
        cli = test_cli.tylertoo(*args, f"--report={report}", f"--workers={workers}")
        try:
            built = tylertoo.convert(str(FIXTURE), str(ours), max_zoom=14, **options)
        except (RuntimeError, ValueError) as e:
            built, code = None, 2 if isinstance(e, tylertoo.ConfigError) else 1
        else:
            code = 0
        assert cli.returncode == code, cli.stderr
        assert theirs.exists() == (built is not None)
        if built is None:
            return
        assert ours.read_bytes() == theirs.read_bytes()
        assert _untimed(report.read_text()) == _untimed(json.dumps(built))


_POINT = st.tuples(
    # Few places, so that points cluster, over a few far regions.
    st.sampled_from([-120.0, 0.0, 10.0, 10.001]),
    st.floats(min_value=0, max_value=0.01),
    st.one_of(st.none(), st.floats(min_value=-1e6, max_value=1e6)),
    st.sampled_from(["a", "b", "c", None]),
)


@settings(max_examples=25, deadline=None)
@given(
    rows=st.lists(_POINT, min_size=1, max_size=60),
    op=st.sampled_from(["sum", "mean", "min", "max", None]),
    categories=st.booleans(),
    max_zoom=st.integers(1, 14),
)
def test_a_saved_plan_replays_the_clusters(
    rows: list[Any], op: Any, categories: bool, max_zoom: int
) -> None:
    """A plan holds the cluster tables: its replay writes the same file (#980)."""
    metadata = {
        "version": "1.1.0",
        "primary_column": "geometry",
        "columns": {"geometry": {"encoding": "WKB", "geometry_types": ["Point"]}},
    }
    table = pa.table(
        {
            "geometry": [struct.pack("<BIdd", 1, 1, x + d, d) for x, d, _, _ in rows],
            "v": pa.array([r[2] for r in rows], pa.float64()),
            "k": pa.array([r[3] for r in rows], pa.string()),
        }
    ).replace_schema_metadata({b"geo": json.dumps(metadata).encode()})
    options: dict[str, Any] = {"cluster": True, "max_zoom": max_zoom}
    if op:
        options["accumulate_attributes"] = {"v": op}
    if categories:
        options["cluster_categories"] = "k"
    with tempfile.TemporaryDirectory() as tmp:
        source, plan, once, replayed = (
            str(Path(tmp) / n) for n in ("in.parquet", "plan", "once", "replayed")
        )
        pq.write_table(table, source)
        tylertoo.overview(source, once, save_plan=plan, **options)
        tylertoo.overview(source, replayed, plan=plan, **options)
        assert Path(once).read_bytes() == Path(replayed).read_bytes()


def _counted(path: Path) -> dict[int, dict[str, list[float]]]:
    """Per zoom, the points and the `v` its tiles' own points stand for."""
    zooms: dict[int, dict[str, list[float]]] = {}
    with path.open("rb") as f:
        for (z, _, _), data in all_tiles(Reader(MmapSource(f)).get_bytes):
            tile = mapbox_vector_tile.decode(
                gzip.decompress(data), default_options={"y_coord_down": True}
            )
            for name, layer in tile.items():
                total = zooms.setdefault(z, {}).setdefault(name, [0, 0])
                for feature in layer["features"]:
                    x, y = feature["geometry"]["coordinates"]
                    # The rest are copies, for the neighbour's points to draw whole.
                    if 0 <= x < layer["extent"] and 0 <= y < layer["extent"]:
                        total[0] += feature["properties"]["point_count"]
                        total[1] += feature["properties"]["v"]
    return zooms


@settings(max_examples=30, deadline=None)
@given(
    rows=st.lists(
        st.tuples(
            st.sampled_from([-120.0, 0.0, 10.0]),
            st.floats(min_value=0, max_value=5),
            st.integers(-(2**40), 2**40),
            st.sampled_from(["a", "b", "c"]),
        ),
        min_size=1,
        max_size=200,
    ),
    options=st.fixed_dictionaries(
        {
            "tile_size_limit": st.one_of(st.none(), st.integers(1, 3000)),
            "point_thinning": st.sampled_from([0.0, 0.5, 4.0]),
            "size_valve": st.sampled_from(["merge", "drop"]),
            "valve_scope": st.sampled_from(["smooth", "tile", "zoom"]),
        }
    ),
    layered=st.booleans(),
)
def test_every_zoom_counts_every_point(
    rows: list[Any], options: dict[str, Any], layered: bool
) -> None:
    """No size limit, thinning or layering loses a point from the counts (#992)."""
    metadata = {
        "version": "1.1.0",
        "primary_column": "geometry",
        "columns": {"geometry": {"encoding": "WKB", "geometry_types": ["Point"]}},
    }
    table = pa.table(
        {
            "geometry": [struct.pack("<BIdd", 1, 1, x + d, d) for x, d, _, _ in rows],
            "v": pa.array([r[2] for r in rows], pa.int64()),
            "k": pa.array([r[3] for r in rows], pa.string()),
        }
    ).replace_schema_metadata({b"geo": json.dumps(metadata).encode()})
    want: dict[str, list[float]] = {}
    for *_, v, k in rows:
        total = want.setdefault(k if layered else "all", [0, 0])
        total[0] += 1
        total[1] += v
    names: dict[str, Any] = {"layer_column": "k"} if layered else {"layer_name": "all"}
    with tempfile.TemporaryDirectory() as tmp:
        source, tiles = Path(tmp) / "in.parquet", Path(tmp) / "out.pmtiles"
        pq.write_table(table, source)
        tylertoo.convert(
            str(source),
            str(tiles),
            min_zoom=0,
            max_zoom=3,
            cluster=True,
            accumulate_attributes={"v": "sum"},
            max_compressed_tile_size=None,
            **options,
            **names,
        )
        assert _counted(tiles) == dict.fromkeys(range(4), want)
