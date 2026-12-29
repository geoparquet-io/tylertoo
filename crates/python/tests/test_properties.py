"""Hypothesis over the option surface (#677; replaces mutation testing).

Core owns option validation. The oracle below is the documented range of
each option (docs/reference/tuning.md, the CLI help, core's own tests), not
core's code, so a loosened bound fails: a refused value raises
``tylertoo.ConfigError`` (a ``ValueError``) naming the argument before the
input is read; an accepted value fails later, on the missing input.
"""

from __future__ import annotations

import gzip
import inspect
import json
import logging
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
from hypothesis import find, given, settings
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


# Keyword -> its values. The columns are `v` (a number), `k` (a category), `id`.
_OFF = st.just(False)
_ON = st.just(True)
_BUILD: dict[str, st.SearchStrategy[Any]] = {
    "min_zoom": st.integers(0, 7),
    "max_zoom": st.sampled_from([3, 5, "auto", "auto:4"]),
    "gsds": st.just([5000.0, 1000.0, 100.0]),
    "gsd_base": st.floats(min_value=256, max_value=1e5),
    "bands": st.sampled_from(
        [["0-3:point", "4-6:geom"], ["0-2:h3", "3-6:geom"], ["0-2:h3"]]
    ),
    "verbatim": _ON,
    "preset": st.just("tippecanoe"),
    "cluster": _ON,
    "accumulate_attributes": st.sampled_from([{"v": "sum"}, {"v": "max", "id": "min"}]),
    "cluster_categories": st.just("k"),
    "simplify_factor": st.floats(min_value=0, max_value=4),
    "max_zoom_simplify_factor": st.floats(min_value=0, max_value=4),
    "cascade": _OFF,
    "no_simplification_of_shared_nodes": _ON,
    "line_visibility": st.floats(min_value=0, max_value=8),
    "polygon_visibility": st.floats(min_value=0, max_value=8),
    "point_thinning": st.floats(min_value=0, max_value=4),
    "line_thinning": st.floats(min_value=0, max_value=4),
    "polygon_thinning": st.floats(min_value=0, max_value=4),
    "density_drop": _OFF,
    "drop_rate": st.floats(min_value=1, max_value=4),
    "drop_gamma": st.floats(min_value=1, max_value=3),
    "drop_tile_target": st.integers(0, 50),
    "drop_lines": _ON,
    "drop_polygons": _ON,
    "coalesce_lines": _OFF,
    "coalesce_snap": st.floats(min_value=0, max_value=4),
    "coalesce_max_level_rows": st.integers(1, 200),
    "coalesce_junction_angle": st.floats(min_value=0, max_value=90),
    "collapse": _ON,
    "collapse_square": _ON,
    "no_collapse": _ON,
    "representation": st.just("0-2:point"),
    "sort_key": st.sampled_from(["v", "id", "k", "absent"]),
    "sort_direction": st.sampled_from(["asc", "desc"]),
    "no_auto_rank": _ON,
    "class_ranks": st.just({"a": 3.0, "b": 2.0}),
    "entry_zoom": st.just("v:49=2,0=5"),
    "magnitude_ladder": st.just("v"),
    "ladder_step": st.integers(1, 3),
    "tile_buffer": st.integers(0, 256),
    "extent": st.integers(9, 13).map(lambda bits: 1 << bits),
    "tile_size_limit": st.integers(0, 20_000),
    "max_compressed_tile_size": st.integers(0, 5_000),
    "size_valve": st.sampled_from(["merge", "drop"]),
    "valve_scope": st.sampled_from(["smooth", "tile", "zoom"]),
    "valve_max_step": st.floats(min_value=1.1, max_value=4),
    "variable_depth": _ON,
    "tile_format": st.just("mlt"),
    "mlt_profile": st.sampled_from(["native", "min-size"]),
    "simple_clip_fastpath": _OFF,
    "feature_order": st.sampled_from(["v:desc", "id"]),
    "feature_id": st.sampled_from(["id", "k"]),
    "string_properties": st.just(["v", "id"]),
    "property_min_zooms": st.just(["v:3"]),
    "filter": st.sampled_from(["v > 10", "k = 'a'"]),
    "bbox": st.just((10.0, 45.0, 10.4, 45.1)),
    "mask": st.just("mask.geojson"),
    "include_properties": st.just(["v"]),
    "exclude_properties": st.lists(st.sampled_from(["v", "k"]), max_size=2),
    "exclude_all_properties": _ON,
    "layer_name": st.just("x"),
    "layer_column": st.just("k"),
    "name": st.just("x"),
    "description": st.just("x"),
    "attribution": st.just("x"),
    "read_batch_size": st.integers(1, 5_000),
    "row_group_size": st.integers(1, 5_000),
    "row_group_size_policy": st.just("zoom-scaled"),
    "full_column_stats": _ON,
    "temp_compression": st.just("zstd"),
    "profile": st.sampled_from(["speed", "bounded"]),
    "memory_limit": st.just(1 << 31),
    "read_workers": st.integers(1, 4),
    "in_flight_batches": st.integers(1, 4),
    "partition_wave": st.integers(1, 4),
    "workers": st.integers(1, 8),
    "remote_staging": st.sampled_from(["full", "rolling"]),
    "tile_range": st.just("1..4"),
    "spill_dir": st.just("spill"),
    "keep_overview": st.just("kept"),
    "bake": st.just("baked"),
    "save_plan": st.just("saved"),
    "plan": st.just("saved"),
    "shards": st.integers(1, 3),
    "pivot": st.integers(1, 5),
    "shard_dir": st.just("jobs"),
    "shard_prepare": _ON,
}
_PATHS = {
    "mask",
    "spill_dir",
    "bake",
    "keep_overview",
    "save_plan",
    "plan",
    "shard_dir",
}
_FLAGS = {
    "gsds": "gsd",
    "bands": "band",
    "accumulate_attributes": "accumulate-attribute",
    "tile_size_limit": "max-tile-size",
    "string_properties": "string-property",
    "property_min_zooms": "property-min-zoom",
    "include_properties": "include-property",
    "exclude_properties": "exclude-property",
    "variable_depth": "generate-variable-depth-tile-pyramid",
}
# What needs another option, to reach the runs that both sides accept.
_NEEDS: dict[str, dict[str, Any]] = {
    "accumulate_attributes": {"cluster": True},
    "cluster_categories": {"cluster": True},
    "sort_direction": {"sort_key": "v"},
    "ladder_step": {"magnitude_ladder": "v"},
    "mlt_profile": {"tile_format": "mlt"},
    "valve_max_step": {"valve_scope": "smooth"},
    **{key: {"shards": 2, "pivot": 3} for key in ("pivot", "shard_dir")},
    "shard_prepare": {"shards": 2, "pivot": 3},
}


@st.composite
def _options(draw: st.DrawFn) -> dict[str, Any]:
    """A few keywords, each with what it needs or without."""
    keys = draw(st.lists(st.sampled_from(list(_BUILD)), max_size=5, unique=True))
    options = {key: draw(_BUILD[key]) for key in keys}
    for key in keys:
        if key in _NEEDS and draw(st.integers(0, 3)):
            options = {**_NEEDS[key], **options}
    # #992: clustering fails beside an option that decides where a feature appears.
    if options.get("point_thinning") == 0 or options.keys() & {
        "drop_polygons",
        "entry_zoom",
        "magnitude_ladder",
    }:
        for key in ("cluster", "accumulate_attributes", "cluster_categories"):
            options.pop(key, None)
    return options


def _flags(options: dict[str, Any]) -> list[str]:
    """The CLI's spelling of Python's keywords."""
    flags = []
    for key, value in options.items():
        flag = "--" + _FLAGS.get(key, key).replace("_", "-")
        if key == "class_ranks":
            flags.append(
                "--class-rank=k:" + ",".join(f"{c}={r}" for c, r in value.items())
            )
        elif value is True:
            flags.append(flag)
        elif value is False:
            flags.append("--no-" + flag[2:])
        elif key in ("gsds", "bbox"):
            flags.append(f"{flag}={','.join(map(str, value))}")
        elif isinstance(value, dict):
            flags += [f"{flag}={column}:{op}" for column, op in value.items()]
        elif isinstance(value, list):
            flags += [f"{flag}={one}" for one in value]
        else:
            flags.append(f"{flag}={value}")
    return flags


def _write_input(path: Path, shape: str) -> None:
    """A lattice of touching features, in input order."""

    def wkb(i: int) -> bytes:
        x, y = 10 + i % 12 * 0.05, 45 + i // 12 * 0.01
        if shape == "Point":
            return struct.pack("<BIdd", 1, 1, x, y)
        if shape == "LineString":
            line = (x, y, x + 0.02, y + 0.003, x + 0.05, y)
            return struct.pack("<BII6d", 1, 2, 3, *line)
        e, n = x + 0.05, y + 0.01
        return struct.pack("<BIII10d", 1, 3, 1, 5, x, y, e, y, e, n, x, n, x, y)

    column = {"encoding": "WKB", "geometry_types": [shape]}
    geo = {
        "version": "1.1.0",
        "primary_column": "geometry",
        "columns": {"geometry": column},
    }
    rows = range(144)
    table = pa.table(
        {
            "geometry": [wkb(i) for i in rows],
            "id": list(rows),
            "v": [float(i * 31 % 50) for i in rows],
            "k": ["abc"[i // 12 % 3] for i in rows],
        }
    ).replace_schema_metadata({b"geo": json.dumps(geo).encode()})
    pq.write_table(table, path)


class _Warnings(logging.Handler):
    """The warnings that reach a Python caller."""

    def __init__(self) -> None:
        super().__init__(logging.WARNING)
        self.said: list[str] = []

    def emit(self, record: logging.LogRecord) -> None:
        self.said.append(record.getMessage())

    def __enter__(self) -> list[str]:
        logging.getLogger("tylertoo_core").addHandler(self)
        return self.said

    def __exit__(self, *_: object) -> None:
        logging.getLogger("tylertoo_core").removeHandler(self)


def _untimed(report: str) -> Any:
    """`report` without its times and the free memory, which vary by run."""

    def kept(fields: dict[str, Any]) -> dict[str, Any] | None:
        if fields.get("kind") == "memory_budget":
            return None
        fields = {k: v for k, v in fields.items() if not k.endswith("_secs")}
        if "diagnostics" in fields:
            fields["diagnostics"] = [d for d in fields["diagnostics"] if d]
        return fields

    return json.loads(report, object_hook=kept)


def test_every_keyword_of_convert_is_compared() -> None:
    """A new one goes in `_BUILD`; class ranks are one flag on the CLI."""
    keywords = set(inspect.signature(tylertoo.convert).parameters)
    others = {"input", "output", "class_rank_column", "class_rank_unknown"}
    assert keywords - others == set(_BUILD)


def _same_on_both(shape: str, options: dict[str, Any]) -> bool:
    """Whether both build; the archive, the report and the warnings match."""
    # A run of its own for each side, whose paths differ only in "ours".
    with tempfile.TemporaryDirectory() as tmp:
        ours, theirs = (Path(tmp) / side for side in ("ours", "their"))
        for side in (ours, theirs):
            (side / "spill").mkdir(parents=True)
            _write_input(side / "in", shape)
            (side / "mask.geojson").write_text(
                '{"type":"Polygon","coordinates":'
                "[[[9,44],[10.4,44],[10.4,46],[9,46],[9,44]]]}"
            )
        if not options.keys() & {"max_zoom", "gsds", "bands"}:
            options = {**options, "max_zoom": 6}

        def on(side: Path) -> dict[str, Any]:
            paths = {k: str(side / options[k]) for k in _PATHS & options.keys()}
            return {**options, **paths}

        report = theirs / "report"
        args = ["tiles", str(theirs / "in"), str(theirs / "out"), *_flags(on(theirs))]
        if "shard_prepare" not in options:
            args.append(f"--report={report}")
        cli = test_cli.tylertoo(*args)
        kwargs = on(ours)
        if ranks := kwargs.get("class_ranks"):
            kwargs = {**kwargs, "class_rank_column": "k", "class_ranks": ranks}
        built: Any = None
        with _Warnings() as said:
            try:
                built = tylertoo.convert(str(ours / "in"), str(ours / "out"), **kwargs)
                code = 0
            except (RuntimeError, ValueError) as e:
                code = 2 if isinstance(e, tylertoo.ConfigError) else 1
        assert cli.returncode == code, cli.stderr
        left = [
            {str(f.relative_to(side)) for f in side.rglob("*")}
            for side in (ours, theirs)
        ]
        assert left[0] == left[1] - {"report"}
        # A plan holds its input's path and time, so two never match.
        for name in {"out", "kept", "baked"} & left[0]:
            assert (ours / name).read_bytes() == (theirs / name).read_bytes(), name
        for warning in said:
            assert warning.replace(str(ours), str(theirs)) in cli.stderr
        assert len(said) == cli.stderr.count(" WARN  tylertoo_core"), cli.stderr
        if report.exists():
            mine = json.dumps(built).replace(str(ours), str(theirs))
            assert _untimed(report.read_text()) == _untimed(mine)
        return code == 0


_SHAPES = ["Point", "LineString", "Polygon"]


@settings(max_examples=60, deadline=None)
@given(shape=st.sampled_from(_SHAPES), options=_options())
def test_the_binding_builds_what_the_cli_does(
    shape: str, options: dict[str, Any]
) -> None:
    """The same files, report and warnings, or the same class of refusal."""
    _same_on_both(shape, options)


@pytest.mark.parametrize("keyword", list(_BUILD))
def test_a_keyword_alone_does_what_its_flag_does(keyword: str) -> None:
    """Without the option it needs, if it needs one."""
    value = find(_BUILD[keyword], lambda _: True)
    _same_on_both("Point", {keyword: value})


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


def _levels(tmp: Path) -> tuple[str, str, str]:
    source, levels, archive = (str(tmp / n) for n in ("q", "levels", "a"))
    Path(source).write_bytes(FIXTURE.read_bytes())
    tylertoo.overview(source, levels, min_zoom=1, max_zoom=2)
    tylertoo.convert(source, archive, min_zoom=1, max_zoom=2)
    return source, levels, archive


def test_a_run_never_writes_over_its_input(tmp_path: Path) -> None:
    """However the path is spelled, for each function that writes a file."""
    q, levels, archive = _levels(tmp_path)
    link, hard = tmp_path / "link", tmp_path / "hard"
    out = str(tmp_path / "out")
    calls: list[tuple[str, Callable[[str], Any]]] = [
        (q, lambda p: tylertoo.convert(q, p)),
        (q, lambda p: tylertoo.convert(q, p, shards=2)),
        (q, lambda p: tylertoo.convert(q, out, keep_overview=p)),
        (q, lambda p: tylertoo.convert(q, out, save_plan=p)),
        (q, lambda p: tylertoo.convert(q, out, bake=p)),
        (archive, lambda p: tylertoo.bake(q, archive, p)),
        (q, lambda p: tylertoo.overview(q, p)),
        (q, lambda p: tylertoo.overview([q], p)),
        (q, lambda p: tylertoo.overview(q, out, save_plan=p)),
        (levels, lambda p: tylertoo.export_pmtiles(levels, p)),
        (archive, lambda p: tylertoo.decode(archive, p)),
        (archive, lambda p: tylertoo.pyramid([f"1-2:{archive}"], p)),
        (q, lambda p: tylertoo.pyramid([f"1-2:{q}"], p)),
    ]
    for source, call in calls:
        for spelling in (link, hard):
            spelling.unlink(missing_ok=True)
        link.symlink_to(source)
        hard.hardlink_to(source)
        before = Path(source).read_bytes()
        for path in (source, f"{tmp_path}/./{Path(source).name}", str(link), str(hard)):
            with pytest.raises(tylertoo.ConfigError, match="is the same file as"):
                call(path)
            assert Path(source).read_bytes() == before
    assert not Path(out).exists()


@pytest.mark.parametrize(
    ("options", "named"),
    [
        ({"ladder_step": 2}, "--ladder-step"),
        ({"ladder_step": 2, "entry_zoom": "v:1=2"}, "--ladder-step"),
        ({"class_rank_unknown": 1.0}, "class_rank_unknown"),
        ({"gsds": [5000.0, 1000.0], "entry_zoom": "v:1=2"}, "--gsd"),
        ({"exclude_properties": ["v"], "sort_key": "v"}, "--sort-key"),
    ],
)
@pytest.mark.parametrize("function", [tylertoo.convert, tylertoo.overview])
def test_an_option_that_could_do_nothing_is_refused(
    function: Callable[..., Any], options: dict[str, Any], named: str
) -> None:
    """The CLI refuses each one too, and neither reads the input."""
    with (
        tempfile.TemporaryDirectory() as tmp,
        pytest.raises(tylertoo.ConfigError, match=named),
    ):
        function(MISSING, str(Path(tmp) / "out"), **options)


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
