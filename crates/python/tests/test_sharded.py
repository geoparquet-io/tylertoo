"""`convert(shards=...)`, read back with independent readers (#548)."""

import gzip
import json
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
    assert set(report) == set(tylertoo.ShardedConvertReport.__annotations__)
    assert set(report["merge"]) == set(tylertoo.ShardMergeReport.__annotations__)
    assert set(report["jobs"][0]) == set(tylertoo.ShardJobReport.__annotations__)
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
    assert set(build) == set(tylertoo.PreparedShards.__annotations__)
    assert build["jobs"] == ["coarse", "shard-0000", "shard-0001", "merge"]
    assert json.loads(json.dumps(build)) == build
    for early in ("merge", "0"):
        with pytest.raises(RuntimeError, match="too early: coarse"):
            tylertoo.shard_job(build["dir"], early)
    with pytest.raises(tylertoo.ConfigError, match="middle"):
        tylertoo.shard_job(build["dir"], "middle")
    with pytest.raises(tylertoo.ConfigError, match="worker"):
        tylertoo.shard_job(build["dir"], "coarse", worker=1)  # type: ignore[call-arg]
    reports = [
        tylertoo.shard_job(build["dir"], job, workers=2) for job in build["jobs"]
    ]
    assert set(reports[0]) == set(tylertoo.ShardJobReport.__annotations__)
    assert set(reports[-1]) == set(tylertoo.ShardMergeReport.__annotations__)
    assert _features(whole) == _features(sharded)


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
