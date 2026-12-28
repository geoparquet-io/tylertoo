"""`convert(shards=...)`, read back with independent readers (#548)."""

import gzip
import json
import subprocess
import sys
from pathlib import Path
from typing import Any

import mapbox_vector_tile  # type: ignore[import-untyped]
import pytest
from pmtiles.reader import MmapSource, Reader, all_tiles

import tylertoo

GRID = Path(__file__).parents[3] / "tests/fixtures/streaming/sharding-grid.parquet"


def _features(path: Path) -> dict[tuple[int, int, int], dict[str, Any]]:
    with path.open("rb") as f:
        return {
            zxy: mapbox_vector_tile.decode(gzip.decompress(data))
            for zxy, data in all_tiles(Reader(MmapSource(f)).get_bytes)
        }


def _assert_keys(report: Any, declared: type) -> None:
    assert set(report) == set(declared.__annotations__)


def test_shards_build_the_same_tiles(tmp_path: Path) -> None:
    whole, sharded = tmp_path / "whole.pmtiles", tmp_path / "sharded.pmtiles"
    tylertoo.convert(str(GRID), str(whole), max_zoom=5)
    report = tylertoo.convert(str(GRID), str(sharded), max_zoom=5, shards=3, pivot=3)

    tiles = _features(whole)
    assert tiles == _features(sharded)
    names = ["coarse", "shard-0000", "shard-0001", "shard-0002"]
    assert [job["job"] for job in report["jobs"]] == names
    assert sum(job["tiles"] for job in report["jobs"]) == len(tiles)
    assert report["merge"]["tiles_total"] == len(tiles)
    assert set(report["merge"]["per_zoom_tile_counts"]) == set(range(6))
    _assert_keys(report, tylertoo.ShardedConvertReport)
    _assert_keys(report["merge"], tylertoo.ShardMergeReport)
    _assert_keys(report["jobs"][0], tylertoo.ShardJobReport)
    assert sorted(p.name for p in tmp_path.iterdir()) == [
        "sharded.pmtiles",
        "whole.pmtiles",
    ]


def test_jobs_run_one_by_one(tmp_path: Path) -> None:
    whole, sharded = tmp_path / "whole.pmtiles", tmp_path / "sharded.pmtiles"
    tylertoo.convert(str(GRID), str(whole), max_zoom=5)
    build = tylertoo.convert(
        str(GRID), str(sharded), max_zoom=5, shards=2, pivot=3, shard_prepare=True
    )
    _assert_keys(build, tylertoo.PreparedShards)
    assert build["jobs"] == ["coarse", "shard-0000", "shard-0001", "merge"]
    assert json.loads(json.dumps(build)) == build
    reports = [
        tylertoo.shard_job(build["dir"], job, workers=2) for job in build["jobs"]
    ]
    _assert_keys(reports[0], tylertoo.ShardJobReport)
    _assert_keys(reports[-1], tylertoo.ShardMergeReport)
    assert _features(whole) == _features(sharded)


def test_shard_job_refusals(tmp_path: Path) -> None:
    out = str(tmp_path / "out")
    build = tylertoo.convert(
        str(GRID), out, max_zoom=5, shards=2, pivot=3, shard_prepare=True
    )
    for early in ("merge", "0"):
        with pytest.raises(RuntimeError, match="too early: coarse"):
            tylertoo.shard_job(build["dir"], early)
    with pytest.raises(tylertoo.ConfigError, match="middle"):
        tylertoo.shard_job(build["dir"], "middle")
    with pytest.raises(tylertoo.ConfigError, match="worker"):
        tylertoo.shard_job(build["dir"], "coarse", worker=1)  # type: ignore[call-arg]


@pytest.mark.parametrize(
    ("options", "named"),
    [
        ({"pivot": 3}, "pivot"),
        ({"shard_dir": "x"}, "shard_dir"),
        ({"shard_prepare": True}, "shard_prepare"),
        ({"shards": 0}, "shard"),
        ({"shards": 2, "pivot": 3, "keep_overview": "o.parquet"}, "--keep-overview"),
    ],
)
def test_refusals(tmp_path: Path, options: dict[str, Any], named: str) -> None:
    with pytest.raises((tylertoo.ConfigError, RuntimeError), match=named):
        tylertoo.convert(str(GRID), str(tmp_path / "o"), max_zoom=5, **options)
    assert not list(tmp_path.iterdir())


@pytest.mark.parametrize("executable", [None, "/bin/true"])
def test_a_python_that_cannot_run_shards(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, executable: str | None
) -> None:
    monkeypatch.setattr("sys.executable", executable)
    with pytest.raises(tylertoo.ConfigError, match="cannot start the shards"):
        tylertoo.convert(
            str(GRID), str(tmp_path / "out"), max_zoom=5, shards=2, pivot=3
        )


def test_the_installed_command_runs_shards(tmp_path: Path) -> None:
    out = tmp_path / "out.pmtiles"
    options = ["--max-zoom", "5", "--shards", "2", "--pivot", "3"]
    command = [sys.executable, "-m", "tylertoo", "tiles", str(GRID), str(out), *options]
    subprocess.run(command, check=True)
    whole = tmp_path / "whole.pmtiles"
    tylertoo.convert(str(GRID), str(whole), max_zoom=5)
    assert _features(whole) == _features(out)


def test_a_module_in_the_current_directory_is_not_run(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    grid = GRID.resolve()
    monkeypatch.chdir(tmp_path)
    Path("tylertoo.py").write_text("raise SystemExit('not me')")
    tylertoo.convert(str(grid), "out", max_zoom=5, shards=2, pivot=3)
    assert Path("out").exists()
