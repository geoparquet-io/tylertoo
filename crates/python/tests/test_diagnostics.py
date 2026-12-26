"""Diagnostics belong to one conversion, including its warnings."""

import json
import logging
import os
import struct
import sys
import warnings
from collections.abc import Callable
from pathlib import Path
from typing import Any

import pyarrow as pa  # type: ignore[import-untyped]
import pyarrow.parquet as pq  # type: ignore[import-untyped]
import pytest

import tylertoo

FIXTURES = (
    Path(__file__).resolve().parents[2] / "core" / "tests" / "fixtures" / "invariants"
)


def test_second_conversion_warns_again_with_its_own_counts(tmp_path, caplog):
    """A repeated conversion must neither inherit counts nor suppress warnings."""
    caplog.set_level(logging.WARNING)
    for index in range(2):
        caplog.clear()
        report = tylertoo.overview(
            str(FIXTURES / "nonfinite-vertex.parquet"),
            str(tmp_path / f"overview-{index}.parquet"),
            max_zoom=4,
        )
        assert (
            report["diagnostics"].count({"kind": "non_finite_geometry", "count": 2})
            == 1
        )
        assert len(report["source_losses"]) == 2
        assert "NaN or infinite" in caplog.text


ROWS = 4096
POINT = struct.pack("<BIdd", 1, 1, 0.0, 0.0)
# A ring 1e-6 degrees across: it collapses at the tile extent on export.
SLIVER = struct.pack("<BIII8d", 1, 3, 1, 4, 0, 0, 1e-6, 0, 1e-6, 1e-6, 0, 0)


@pytest.fixture(params=[False, True], ids=["utf8", "non-utf8"])
def spill(request, tmp_path, monkeypatch):
    """A spill directory, also TMPDIR; ``(path, spill_dir argument)``.

    The non-UTF-8 case passes no ``spill_dir``, so the ledger lands in TMPDIR.
    """
    path = tmp_path / "spill"
    if request.param:
        if sys.platform != "linux":
            pytest.skip("non-UTF-8 paths are tested on Linux")
        path = Path(os.fsdecode(os.fsencode(path) + b"-\xff"))
    path.mkdir()
    monkeypatch.setenv("TMPDIR", str(path))
    monkeypatch.setenv("TYLERTOO_AUTO_MEM_LIMIT_BYTES", str(1 << 20))
    return path, None if request.param else str(path)


def _write_source(path: Path, slivers: bool = False) -> Path:
    """ROWS rows: one point (id 0), then points or slivers."""
    types = ["Point", "Polygon"] if slivers else ["Point"]
    metadata: dict[str, Any] = {
        "version": "1.1.0",
        "primary_column": "geometry",
        "columns": {"geometry": {"encoding": "WKB", "geometry_types": types}},
    }
    rest = SLIVER if slivers else POINT
    table = pa.table(
        {"geometry": [POINT] + [rest] * (ROWS - 1), "id": range(ROWS)}
    ).replace_schema_metadata({b"geo": json.dumps(metadata).encode()})
    pq.write_table(table, path, row_group_size=ROWS)
    return path


def _with_bad_ids(path: Path) -> Path:
    """Add a `bad` column no feature id can come from: only the export, which
    reads its values, can tell."""
    table = pq.read_table(path)
    pq.write_table(table.append_column("bad", pa.array([-1] * len(table))), path)
    return path


def _take_spilled(losses: Any, spill_path: Path) -> list[dict[str, Any]]:
    """Read and delete a spilled loss report the caller now owns."""
    assert losses["count"] == ROWS - 1
    path = Path(losses["path"])
    assert path.parent == spill_path
    with path.open() as stream:
        rows = [json.loads(line) for line in stream]
    path.unlink()
    return rows


@pytest.mark.parametrize("command", ["overview", "convert"])
def test_large_losses_are_exact_caller_owned_jsonl(tmp_path, spill, command):
    """The Python dict stays bounded and its spilled rows outlive the call."""
    spill_path, spill_dir = spill
    source = _write_source(tmp_path / "losses.parquet")
    suffix = "pmtiles" if command == "convert" else "parquet"
    report = getattr(tylertoo, command)(
        str(source),
        str(tmp_path / f"{command}.{suffix}"),
        min_zoom=0,
        max_zoom=0,
        filter="id = 0",
        spill_dir=spill_dir,
    )
    if command == "convert":
        report = report["convert"]
    losses = report["source_losses"]
    del report
    rows = _take_spilled(losses, spill_path)
    assert [(r["id"], r["cause"]) for r in rows] == [
        (row, "filtered") for row in range(1, ROWS)
    ]


def test_export_losses_spill_as_caller_owned_jsonl(tmp_path, spill):
    """Export-stage losses take the same spilled shape as convert's."""
    spill_path, spill_dir = spill
    source = _write_source(tmp_path / "slivers.parquet", slivers=True)
    overview = tmp_path / "quantized.parquet"
    tylertoo.overview(str(source), str(overview), min_zoom=0, max_zoom=0)
    report = tylertoo.export_pmtiles(
        str(overview),
        str(tmp_path / "quantized.pmtiles"),
        feature_id="id",
        spill_dir=spill_dir,
    )
    losses = report["source_losses"]
    assert not isinstance(losses, list)
    causes = {row["cause"] for row in _take_spilled(losses, spill_path)}
    assert causes == {"quantized"}
    assert list(spill_path.iterdir()) == []


def test_failed_conversion_leaves_no_spilled_files(tmp_path, spill):
    """Export fails after convert recorded thousands of losses; nothing leaks."""
    spill_path, spill_dir = spill
    source = _with_bad_ids(_write_source(tmp_path / "losses.parquet"))
    with pytest.raises(ValueError, match="--feature-id"):
        tylertoo.convert(
            str(source),
            str(tmp_path / "failed.pmtiles"),
            min_zoom=0,
            max_zoom=0,
            filter="id = 0",
            feature_id="bad",
            spill_dir=spill_dir,
        )
    assert list(spill_path.iterdir()) == []


def test_report_carries_the_crs_assumption_and_geo_version(tmp_path):
    """#708: the CRS assumption and the geo.version verdict reach the report."""
    field = pa.field(
        "geometry", pa.binary(), metadata={"ARROW:extension:name": "geoarrow.wkb"}
    )
    cases = {
        "none": (None, True, {"status": "missing"}),
        "future": ("3.0.0", False, {"status": "unknown", "version": "3.0.0"}),
        "known": ("1.1.0", False, {"status": "known", "version": "1.1.0"}),
    }
    for name, (version, assumed, expected) in cases.items():
        schema = pa.schema([field, pa.field("id", pa.int64())])
        if version:
            geo = {
                "version": version,
                "primary_column": "geometry",
                "columns": {
                    "geometry": {"encoding": "WKB", "geometry_types": ["Point"]}
                },
            }
            schema = schema.with_metadata({b"geo": json.dumps(geo).encode()})
        table = pa.table({"geometry": [POINT] * 8, "id": range(8)}, schema=schema)
        source = tmp_path / f"{name}.parquet"
        pq.write_table(table, source)
        report = tylertoo.overview(
            str(source), str(tmp_path / f"{name}-out.parquet"), max_zoom=2
        )
        assert report["crs_assumed_wgs84"] is assumed, name
        assert report["geo_version"] == expected, name


def test_layered_losses_spill_per_layer_as_caller_owned_jsonl(tmp_path, spill):
    """Each layer's spilled export losses reach the caller under its layer."""
    spill_path, spill_dir = spill
    metadata = {
        "version": "1.1.0",
        "primary_column": "geometry",
        "columns": {
            "geometry": {"encoding": "WKB", "geometry_types": ["Point", "Polygon"]}
        },
    }
    source = tmp_path / "layered.parquet"
    table = pa.table(
        {
            "geometry": [POINT] + [SLIVER] * (ROWS - 1),
            "id": range(ROWS),
            "kind": ["a"] * ROWS,
        }
    ).replace_schema_metadata({b"geo": json.dumps(metadata).encode()})
    pq.write_table(table, source, row_group_size=ROWS)
    report = tylertoo.convert(
        str(source),
        str(tmp_path / "layered.pmtiles"),
        min_zoom=0,
        max_zoom=0,
        feature_id="id",
        layer_column="kind",
        spill_dir=spill_dir,
    )
    (layer,) = report["layers"]
    losses = layer["export"]["source_losses"]
    assert not isinstance(losses, list)
    causes = {row["cause"] for row in _take_spilled(losses, spill_path)}
    assert causes == {"quantized"}


def _write_unsorted(path: Path) -> Path:
    """A grid of points in a scrambled order: no two consecutive rows are near."""
    metadata = {
        "version": "1.1.0",
        "primary_column": "geometry",
        "columns": {"geometry": {"encoding": "WKB", "geometry_types": ["Point"]}},
    }
    side = 64
    cells = [((i * 2654435761) % (side * side)) for i in range(side * side)]
    points = [
        struct.pack("<BIdd", 1, 1, (c % side) * 0.5, (c // side) * 0.5) for c in cells
    ]
    pq.write_table(
        pa.table(
            {"geometry": points, "id": range(len(points))}
        ).replace_schema_metadata({b"geo": json.dumps(metadata).encode()}),
        path,
    )
    return path


@pytest.mark.parametrize("command", ["overview", "convert"])
def test_unsorted_input_warns_once(tmp_path, caplog, command):
    """#768: unsorted input is one ``UserWarning``, not also a log record."""
    caplog.set_level(logging.WARNING, logger="tylertoo_core")
    source = _write_unsorted(tmp_path / "unsorted.parquet")
    suffix = "pmtiles" if command == "convert" else "parquet"
    with pytest.warns(UserWarning, match="not sorted by location") as raised:
        getattr(tylertoo, command)(
            str(source), str(tmp_path / f"out.{suffix}"), min_zoom=0, max_zoom=4
        )
    assert len([w for w in raised if "not sorted" in str(w.message)]) == 1
    logged = [r for r in caplog.records if "not sorted" in r.getMessage()]
    assert logged == [], [r.getMessage() for r in logged]


@pytest.mark.parametrize("command", ["export_pmtiles", "pyramid"])
def test_a_shed_valve_prediction_warns_from_every_export(
    tmp_path, monkeypatch, command
):
    """#768: the export's shed valve floors reach Python as one ``UserWarning``."""
    metadata = {
        "version": "1.1.0",
        "primary_column": "geometry",
        "columns": {"geometry": {"encoding": "WKB", "geometry_types": ["Point"]}},
    }
    side = 160
    points = [
        struct.pack("<BIdd", 1, 1, (i % side) * 1e-4, (i // side) * 1e-4)
        for i in range(side * side)
    ]
    source = tmp_path / "dense.parquet"
    pq.write_table(
        pa.table(
            {"geometry": points, "id": range(len(points))}
        ).replace_schema_metadata({b"geo": json.dumps(metadata).encode()}),
        source,
    )
    overview = tmp_path / "dense-ov.parquet"
    tylertoo.overview(str(source), str(overview), min_zoom=0, max_zoom=6)
    monkeypatch.setenv("TYLERTOO_AUTO_MEM_LIMIT_BYTES", str(1 << 10))
    out = str(tmp_path / "dense.pmtiles")
    run: Callable[[], object]
    if command == "pyramid":
        run = lambda: tylertoo.pyramid(  # noqa: E731
            [f"0-6:{overview}"], out, max_compressed_tile_size=20000
        )
    else:
        run = lambda: tylertoo.export_pmtiles(  # noqa: E731
            str(overview), out, max_compressed_tile_size=20000
        )
    with pytest.warns(UserWarning, match="outgrew") as raised:
        run()
    assert len([w for w in raised if "outgrew" in str(w.message)]) == 1


def test_a_failed_run_still_warns_about_unsorted_input(tmp_path):
    """#768: the warning is raised when pass 1 finds it, so a run that then
    fails still tells its caller to sort the input."""
    source = _with_bad_ids(_write_unsorted(tmp_path / "unsorted.parquet"))
    with (
        pytest.warns(UserWarning, match="not sorted by location"),
        pytest.raises(ValueError, match="--feature-id"),
    ):
        tylertoo.convert(
            str(source),
            str(tmp_path / "failed.pmtiles"),
            min_zoom=0,
            max_zoom=4,
            feature_id="bad",
        )


def test_an_unsorted_input_warning_escalated_to_an_error_raises_it(tmp_path):
    """#768: under ``-W error`` the warning is the exception the call raises."""
    source = _write_unsorted(tmp_path / "unsorted.parquet")
    with warnings.catch_warnings():
        warnings.simplefilter("error")
        with pytest.raises(UserWarning, match="not sorted by location"):
            tylertoo.overview(
                str(source), str(tmp_path / "out.parquet"), min_zoom=0, max_zoom=4
            )


def test_an_unsorted_input_warning_ignores_the_log_level(tmp_path):
    """#768: quieting ``tylertoo_core``'s log does not drop the advice."""
    source = _write_unsorted(tmp_path / "unsorted.parquet")
    logger = logging.getLogger("tylertoo_core")
    level = logger.level
    logger.setLevel(logging.ERROR)
    try:
        with pytest.warns(UserWarning, match="not sorted by location") as raised:
            tylertoo.overview(
                str(source), str(tmp_path / "out.parquet"), min_zoom=0, max_zoom=4
            )
    finally:
        logger.setLevel(level)
    assert raised[0].filename == __file__


def _write_wide_ids(path: Path) -> Path:
    """A row of points whose ``id`` is past 2^53, as quadbin ids are (#942)."""
    metadata = {
        "version": "1.1.0",
        "primary_column": "geometry",
        "columns": {"geometry": {"encoding": "WKB", "geometry_types": ["Point"]}},
    }
    points = [struct.pack("<BIdd", 1, 1, i * 0.01, 0.0) for i in range(8)]
    ids = pa.array([(1 << 62) + i for i in range(8)], type=pa.int64())
    pq.write_table(
        pa.table(
            {"geometry": points, "id": ids, "kind": ["a", "b"] * 4}
        ).replace_schema_metadata({b"geo": json.dumps(metadata).encode()}),
        path,
    )
    return path


def _wide_warnings(caught: list[warnings.WarningMessage]) -> list[str]:
    return [str(w.message) for w in caught if "2^53" in str(w.message)]


@pytest.mark.parametrize("command", ["export_pmtiles", "pyramid"])
def test_a_wide_integer_property_warns_once(tmp_path, command):
    """#942: an integer id past 2^53 is one ``UserWarning`` naming the flag."""
    source = _write_wide_ids(tmp_path / "wide.parquet")
    overview = tmp_path / "wide-ov.parquet"
    tylertoo.overview(str(source), str(overview), min_zoom=0, max_zoom=4)
    out = str(tmp_path / "wide.pmtiles")
    run: Callable[[], object]
    if command == "pyramid":
        run = lambda: tylertoo.pyramid([f"0-4:{overview}"], out)  # noqa: E731
    else:
        run = lambda: tylertoo.export_pmtiles(str(overview), out)  # noqa: E731
    with pytest.warns(UserWarning, match="--string-property id") as raised:
        run()
    assert len(_wide_warnings(list(raised))) == 1


def test_a_wide_feature_id_warns(tmp_path):
    """#953: a feature id past 2^53 names the ``promoteId`` route."""
    source = _write_wide_ids(tmp_path / "wide.parquet")
    with pytest.warns(UserWarning, match="promoteId") as raised:
        tylertoo.convert(
            str(source), str(tmp_path / "wide.pmtiles"), max_zoom=4, feature_id="id"
        )
    assert len(_wide_warnings(list(raised))) == 1


@pytest.mark.parametrize("command", ["pyramid", "layer_column"])
def test_child_runs_share_one_wide_integer_warning(tmp_path, command):
    """#953: a warning every band or layer has in common is raised once."""
    source = str(_write_wide_ids(tmp_path / "wide.parquet"))
    out = str(tmp_path / "o.pmtiles")
    with warnings.catch_warnings(record=True) as caught:
        warnings.simplefilter("always")
        if command == "pyramid":
            tylertoo.pyramid([f"{z}-{z}:{source}:pts" for z in range(3)], out)
        else:
            tylertoo.convert(source, out, max_zoom=4, layer_column="kind")
    assert len(_wide_warnings(caught)) == 1


def test_text_ids_do_not_warn(tmp_path):
    """#942: no warning once the id is text."""
    source = _write_wide_ids(tmp_path / "wide.parquet")
    overview = tmp_path / "wide-ov.parquet"
    tylertoo.overview(str(source), str(overview), min_zoom=0, max_zoom=4)
    with warnings.catch_warnings(record=True) as caught:
        warnings.simplefilter("always")
        tylertoo.export_pmtiles(
            str(overview), str(tmp_path / "wide.pmtiles"), string_properties=["id"]
        )
    assert _wide_warnings(caught) == []
