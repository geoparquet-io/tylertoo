"""Tests for `tylertoo.bake()`, `tylertoo.strip()` and `convert(bake=...)`."""

import tempfile
from pathlib import Path
from typing import Any

import pyarrow as pa  # type: ignore[import-untyped]
import pyarrow.parquet as pq  # type: ignore[import-untyped]
import pytest
from hypothesis import given, settings
from hypothesis import strategies as st

import tylertoo

FIXTURES_DIR = Path(__file__).parent.parent.parent.parent / "tests" / "fixtures"
STREAMING_SMALL = FIXTURES_DIR / "streaming" / "multi-rowgroup-small.parquet"


@pytest.fixture(scope="module")
def archive(tmp_path_factory: pytest.TempPathFactory) -> Path:
    out = tmp_path_factory.mktemp("bake") / "small.pmtiles"
    tylertoo.convert(str(STREAMING_SMALL), str(out), max_zoom=8)
    return out


def test_bake_and_strip_are_exported() -> None:
    for name in ("bake", "strip", "BakeReport", "BakedArchive"):
        assert name in tylertoo.__all__


def test_bake_then_strip_round_trips(archive: Path, tmp_path: Path) -> None:
    baked = tmp_path / "baked.parquet"
    report = tylertoo.bake(str(STREAMING_SMALL), str(archive), str(baked))
    assert report["archive"]["length"] == archive.stat().st_size
    assert report["output_bytes"] == baked.stat().st_size

    original = pq.read_table(STREAMING_SMALL)
    assert pq.read_table(baked).equals(original)
    keys = pq.read_metadata(baked).metadata
    assert b"geo:pmtiles" in keys
    assert b"geo" in keys

    # The archive reads from the baked file as from the archive itself.
    assert tylertoo.stats(str(baked)) == tylertoo.stats(str(archive))

    plain = tmp_path / "plain.parquet"
    tylertoo.strip(str(baked), str(plain))
    assert plain.read_bytes() == STREAMING_SMALL.read_bytes()


@settings(max_examples=60, deadline=None)
@given(
    rows=st.integers(min_value=0, max_value=50),
    metadata=st.dictionaries(
        st.text(min_size=1, max_size=8).filter(lambda k: not k.startswith("geo")),
        st.text(max_size=200),
        max_size=20,
    ),
    options=st.fixed_dictionaries(
        {
            "row_group_size": st.integers(min_value=1, max_value=20),
            "write_page_index": st.booleans(),
            "compression": st.sampled_from(["none", "snappy", "zstd"]),
        }
    ),
)
def test_any_pyarrow_file_round_trips(
    archive: Path,
    rows: int,
    metadata: dict[str, str],
    options: dict[str, Any],
) -> None:
    """The writer and the reader here are pyarrow's, not tylertoo's."""
    geo = pq.read_metadata(STREAMING_SMALL).metadata[b"geo"].decode()
    table = pa.table({"id": range(rows), "name": [f"n{i}" for i in range(rows)]})
    table = table.replace_schema_metadata({**metadata, "geo": geo})
    with tempfile.TemporaryDirectory() as tmp:
        source, baked, plain = (Path(tmp) / n for n in ("s", "b", "p"))
        pq.write_table(table, source, **options)
        at = tylertoo.bake(str(source), str(archive), str(baked))["archive"]

        assert pq.read_table(baked).equals(table)
        kept = dict(pq.read_metadata(baked).metadata)
        kept.pop(b"geo:pmtiles")
        assert kept == pq.read_metadata(source).metadata
        inside = baked.read_bytes()[at["offset"] : at["offset"] + at["length"]]
        assert inside == archive.read_bytes()

        tylertoo.strip(str(baked), str(plain))
        assert plain.read_bytes() == source.read_bytes()


def test_a_rewrite_that_keeps_the_metadata_leaves_a_stale_entry(
    archive: Path, tmp_path: Path
) -> None:
    baked, rewritten = tmp_path / "baked.parquet", tmp_path / "rewritten.parquet"
    tylertoo.bake(str(STREAMING_SMALL), str(archive), str(baked))
    metadata = dict(pq.read_metadata(baked).metadata)
    del metadata[b"ARROW:schema"]
    table = pq.read_table(baked).replace_schema_metadata(metadata)
    pq.write_table(table, rewritten)
    assert b"geo:pmtiles" in pq.read_metadata(rewritten).metadata
    with pytest.raises(RuntimeError, match="geo:pmtiles"):
        tylertoo.stats(str(rewritten))
    with pytest.raises(ValueError, match="does not point at a PMTiles"):
        tylertoo.strip(str(rewritten), str(tmp_path / "x.parquet"))

    again = tmp_path / "again.parquet"
    tylertoo.bake(str(rewritten), str(archive), str(again))
    assert tylertoo.stats(str(again)) == tylertoo.stats(str(archive))


def test_convert_bakes_a_copy_of_the_input(tmp_path: Path) -> None:
    out, baked = tmp_path / "out.pmtiles", tmp_path / "baked.parquet"
    tylertoo.convert(str(STREAMING_SMALL), str(out), max_zoom=8, bake=str(baked))
    assert out.is_file()
    assert tylertoo.stats(str(baked)) == tylertoo.stats(str(out))
    assert pq.read_table(baked).num_rows == pq.read_table(STREAMING_SMALL).num_rows


def test_convert_bake_refuses_to_overwrite_the_input(tmp_path: Path) -> None:
    with pytest.raises(tylertoo.ConfigError, match="would overwrite"):
        tylertoo.convert(
            str(STREAMING_SMALL),
            str(tmp_path / "out.pmtiles"),
            max_zoom=8,
            bake=str(STREAMING_SMALL),
        )


def test_errors_are_classified(archive: Path, tmp_path: Path) -> None:
    baked = tmp_path / "baked.parquet"
    tylertoo.bake(str(STREAMING_SMALL), str(archive), str(baked))
    with pytest.raises(ValueError, match="already holds a baked"):
        tylertoo.bake(str(baked), str(archive), str(tmp_path / "again.parquet"))
    with pytest.raises(ValueError, match="holds no baked"):
        tylertoo.strip(str(STREAMING_SMALL), str(tmp_path / "x.parquet"))
    with pytest.raises(RuntimeError):
        tylertoo.bake(
            str(STREAMING_SMALL), str(STREAMING_SMALL), str(tmp_path / "y.parquet")
        )
