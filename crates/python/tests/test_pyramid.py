"""Tests for `tylertoo.pyramid()`: per-band layers in one archive (#445)."""

import tempfile
from collections.abc import Sequence
from pathlib import Path
from typing import Any

import pyarrow as pa  # type: ignore[import-untyped]
import pyarrow.compute as pc  # type: ignore[import-untyped]
import pyarrow.parquet as pq  # type: ignore[import-untyped]
import pytest
from hypothesis import given, settings
from hypothesis import strategies as st

import tylertoo

FIXTURES_DIR = Path(__file__).parent.parent.parent.parent / "tests" / "fixtures"
STREAMING_SMALL = FIXTURES_DIR / "streaming" / "multi-rowgroup-small.parquet"
ROADS_PMTILES = FIXTURES_DIR / "golden" / "road-detections.pmtiles"
PMTILES_MAGIC = b"PMTiles\x03"


class TestPyramidApi:
    """Band-spec and argument errors, raised before any conversion."""

    def test_pyramid_is_exported(self) -> None:
        assert "pyramid" in tylertoo.__all__
        assert callable(tylertoo.pyramid)

    def test_a_plain_string_is_not_a_band_list(self) -> None:
        with pytest.raises(TypeError):
            tylertoo.pyramid(f"0-5:{STREAMING_SMALL}", "/tmp/out.pmtiles")

    def test_empty_band_list_raises_value_error(self) -> None:
        with pytest.raises(ValueError, match="at least one"):
            tylertoo.pyramid([], "/tmp/out.pmtiles")

    def test_malformed_band_raises_value_error(self) -> None:
        with pytest.raises(ValueError, match="zoom"):
            tylertoo.pyramid(["9-2:" + str(STREAMING_SMALL)], "/tmp/out.pmtiles")

    def test_overlapping_bands_raise_value_error(self) -> None:
        with pytest.raises(ValueError, match="overlap"):
            tylertoo.pyramid(
                [f"0-5:{STREAMING_SMALL}:l", f"5-8:{STREAMING_SMALL}:l"],
                "/tmp/out.pmtiles",
            )

    def test_missing_band_input_is_named(self) -> None:
        with tempfile.TemporaryDirectory() as tmpdir:
            missing = Path(tmpdir) / "nope.parquet"
            with pytest.raises(ValueError, match="band input not found"):
                tylertoo.pyramid([f"0-5:{missing}"], str(Path(tmpdir) / "o.pmtiles"))

    def test_options_are_keyword_only(self) -> None:
        with pytest.raises(TypeError):
            tylertoo.pyramid(
                [f"0-5:{STREAMING_SMALL}"],
                "/tmp/out.pmtiles",
                True,  # type: ignore[misc, arg-type]
            )


class TestPyramidIntegration:
    """Building archives from the committed fixtures.

    The fixture's buildings are smaller than an MVT pixel below about
    z8, so the bands start there.
    """

    def test_two_bands_become_two_layers(self) -> None:
        with tempfile.TemporaryDirectory() as tmpdir:
            out = Path(tmpdir) / "pyramid.pmtiles"
            decoded = Path(tmpdir) / "decoded.parquet"
            report = tylertoo.pyramid(
                [f"8-9:{STREAMING_SMALL}:coarse", f"10-12:{STREAMING_SMALL}:fine"],
                str(out),
            )
            assert out.read_bytes()[:8] == PMTILES_MAGIC
            back = tylertoo.decode(str(out), str(decoded))
        assert [b["layer"] for b in report["bands"]] == ["coarse", "fine"]
        assert [(b["min_zoom"], b["max_zoom"]) for b in report["bands"]] == [
            (8, 9),
            (10, 12),
        ]
        assert all(b["tiles"] > 0 for b in report["bands"])
        assert report["total_tiles"] == sum(b["tiles"] for b in report["bands"])
        assert report["skipped_tiles"] == 0
        assert report["bands_without_bounds"] == []
        assert back["layers"] == ["coarse", "fine"]
        assert back["zoom_range"] == (8, 12)

    def test_generalize_thins_the_coarse_zooms_of_a_band(self) -> None:
        # A band's finest zoom keeps every feature either way; its
        # coarser zooms are where generalization drops them.
        with tempfile.TemporaryDirectory() as tmpdir:
            verbatim = Path(tmpdir) / "verbatim.pmtiles"
            generalized = Path(tmpdir) / "generalized.pmtiles"
            band = [f"6-8:{STREAMING_SMALL}:b"]
            tylertoo.pyramid(band, str(verbatim))
            tylertoo.pyramid(band, str(generalized), generalize=True)
            kept = tylertoo.decode(
                str(verbatim), str(Path(tmpdir) / "v.parquet"), min_zoom=6, max_zoom=6
            )
            thinned = tylertoo.decode(
                str(generalized),
                str(Path(tmpdir) / "g.parquet"),
                min_zoom=6,
                max_zoom=6,
            )
        assert kept["features_written"] > 0
        assert thinned["features_written"] < kept["features_written"]

    def test_a_pretiled_archive_band_passes_through(self) -> None:
        # The archive holds z0-10; declaring z0-7 drops its finer tiles.
        with tempfile.TemporaryDirectory() as tmpdir:
            out = Path(tmpdir) / "pyramid.pmtiles"
            report = tylertoo.pyramid(
                [f"8-9:{STREAMING_SMALL}:coarse", f"0-7:{ROADS_PMTILES}"],
                str(out),
            )
        # Reported by zoom range, coarsest first, not in the order given.
        assert [b["layer"] for b in report["bands"]] == ["road-detections", "coarse"]
        assert all(b["tiles"] > 0 for b in report["bands"])
        assert report["skipped_tiles"] > 0


class TestPyramidTileFormat:
    """#823 `tile_format=` and #801 `profile=`."""

    def test_mlt_bands_profile_and_readers(self) -> None:
        bands = [f"8-9:{STREAMING_SMALL}:coarse", f"10-12:{STREAMING_SMALL}:fine"]
        with tempfile.TemporaryDirectory() as tmpdir:
            mvt, mlt, bounded = (
                Path(tmpdir) / f"{n}.pmtiles" for n in ("mvt", "mlt", "bounded")
            )
            tylertoo.pyramid(bands, str(mvt))
            tylertoo.pyramid(bands, str(mlt), tile_format="mlt")
            tylertoo.pyramid(bands, str(bounded), profile="bounded")
            assert mlt.read_bytes()[99] == 6
            assert bounded.read_bytes() == mvt.read_bytes()
            per_layer = [
                tylertoo.stats(str(p), layers=True)["per_layer"] for p in (mvt, mlt)
            ]
            decoded = [
                tylertoo.decode(str(p), str(Path(tmpdir) / f"{p.stem}.parquet"))
                for p in (mvt, mlt)
            ]
        counts = [
            [(r["z"], r["layer"], r["feature_count"]) for r in s] for s in per_layer
        ]
        assert counts[0] == counts[1]
        assert decoded[0]["features_written"] == decoded[1]["features_written"] > 0

    def test_mlt_profile_needs_mlt(self) -> None:
        with pytest.raises(tylertoo.ConfigError, match="mlt_profile"):
            tylertoo.pyramid(
                [f"8-9:{STREAMING_SMALL}"], "/tmp/out.pmtiles", mlt_profile="native"
            )


class TestPyramidErrorClasses:
    """#438: the exception class comes from core's error kind."""

    def test_a_band_outside_its_archive_is_a_value_error(self) -> None:
        # The archive holds z0-10; a z12-14 band has nothing to write. That
        # is the input's problem, not a failed run.
        with tempfile.TemporaryDirectory() as tmpdir:
            out = Path(tmpdir) / "out.pmtiles"
            with pytest.raises(ValueError, match="entirely outside") as raised:
                tylertoo.pyramid([f"12-14:{ROADS_PMTILES}:roads"], str(out))
            assert raised.type is ValueError
            assert not out.exists()


class TestPyramidMetadata:
    """`name=`, `description=` and `attribution=`, and what the report says."""

    def test_keywords_and_inherited_credit_are_reported(self) -> None:
        with tempfile.TemporaryDirectory() as tmpdir:
            credited = Path(tmpdir) / "credited.pmtiles"
            first = tylertoo.pyramid(
                [f"8-9:{STREAMING_SMALL}:b"],
                str(credited),
                attribution="<b>Survey</b>",
            )
            out = Path(tmpdir) / "out.pmtiles"
            report = tylertoo.pyramid(
                [f"8-9:{credited}:b", f"10-11:{STREAMING_SMALL}:c"],
                str(out),
                name="Buildings",
            )
        assert first["metadata"] == {
            "name": None,
            "description": None,
            "attribution": "<b>Survey</b>",
        }
        # The PMTiles band passes its credit on; the keyword sets the name.
        assert report["metadata"] == {
            "name": "Buildings",
            "description": None,
            "attribution": "<b>Survey</b>",
        }
        assert report["metadata_conflicts"] == []
        assert report["bands_without_metadata"] == []

    def test_defaults_write_and_report_nothing(self) -> None:
        with tempfile.TemporaryDirectory() as tmpdir:
            report = tylertoo.pyramid(
                [f"8-9:{STREAMING_SMALL}:b"], str(Path(tmpdir) / "o.pmtiles")
            )
        assert report["metadata"] == {
            "name": None,
            "description": None,
            "attribution": None,
        }


BUILDINGS = FIXTURES_DIR / "realdata" / "open-buildings.parquet"


class TestCellBands:
    """`LO-HI:SYSTEM:INPUT[:LAYER]` cell bands and their rollups (#332)."""

    @pytest.mark.parametrize("system", ["grid", "h3", "s2", "a5"])
    def test_every_zoom_counts_every_feature_once(self, system: str) -> None:
        with tempfile.TemporaryDirectory() as tmpdir:
            out = Path(tmpdir) / "cells.pmtiles"
            decoded = Path(tmpdir) / "cells.parquet"
            report = tylertoo.pyramid(
                [f"3-6:{system}:{BUILDINGS}:density"],
                str(out),
                accumulate_attributes={"area_in_meters": "sum"},
                cluster_categories="bf_source",
            )
            tylertoo.decode(str(out), str(decoded))
            table = pq.read_table(decoded)
        assert [b["layer"] for b in report["bands"]] == ["density"]
        rows = pq.read_metadata(BUILDINGS).num_rows
        area = pc.sum(pq.read_table(BUILDINGS, columns=["area_in_meters"])[0]).as_py()
        for zoom in range(3, 7):
            at = table.filter(pc.equal(table["zoom"], zoom))
            # A cell crossing a tile edge is in several tiles: count it once.
            cells = {c: i for i, c in enumerate(at["cell"].to_pylist())}
            counts = at["point_count"].to_pylist()
            sums = at["area_in_meters"].to_pylist()
            assert sum(counts[i] for i in cells.values()) == rows
            assert sum(sums[i] for i in cells.values()) == pytest.approx(area)
            by_source = [
                at[name].to_pylist()
                for name in at.column_names
                if name.startswith("bf_source:")
            ]
            for i in cells.values():
                assert sum(col[i] or 0 for col in by_source) == counts[i]

    def test_rollups_need_a_cell_band(self) -> None:
        with (
            tempfile.TemporaryDirectory() as tmpdir,
            pytest.raises(ValueError, match="cell bands"),
        ):
            tylertoo.pyramid(
                [f"3-6:{BUILDINGS}:b"],
                str(Path(tmpdir) / "x.pmtiles"),
                cluster_categories="bf_source",
            )


H3_PENTAGONS = {4, 14, 24, 38, 49, 58, 63, 72, 83, 97, 107, 117}


def h3_cell(base: int, digits: Sequence[int]) -> int:
    """The H3 id of a base cell and one 0-6 digit per resolution."""
    index = 1 << 59 | len(digits) << 52 | base << 45
    for res in range(1, 16):
        digit = digits[res - 1] if res <= len(digits) else 7
        index |= digit << (3 * (15 - res))
    return index


# A few parents with many children each, away from the poles, which tiles cut.
cells = st.builds(
    h3_cell,
    st.sampled_from(sorted(set(range(40, 44)) - H3_PENTAGONS)),
    st.tuples(*[st.integers(0, 1)] * 2, *[st.integers(0, 6)] * 3),
)
rows = st.lists(
    st.tuples(
        cells,
        st.none() | st.integers(0, 1000),
        st.none() | st.integers(-1000, 1000),
    ),
    min_size=1,
    max_size=30,
)


class TestTablesOfCells:
    """`cell_column` and `weight_column`: input that is already cells (#945)."""

    @settings(max_examples=20, deadline=None)
    @given(rows=rows, as_text=st.booleans())
    def test_tiles_hold_the_group_by_on_lineage_parents(
        self, rows: list[tuple[int, int | None, int | None]], as_text: bool
    ) -> None:
        ids = [cell for cell, _, _ in rows]
        table = pa.table(
            {
                "h3_cell": [f"{i:x}" for i in ids] if as_text else ids,
                "count": pa.array([n for _, n, _ in rows], pa.int64()),
                "avg_x": pa.array([v for _, _, v in rows], pa.float64()),
            }
        )
        with tempfile.TemporaryDirectory() as tmpdir:
            source = Path(tmpdir) / "cells.parquet"
            out = Path(tmpdir) / "cells.pmtiles"
            decoded = Path(tmpdir) / "decoded.parquet"
            pq.write_table(table, source)
            tylertoo.pyramid(
                [f"0-6:h3:{source}:density"],
                str(out),
                cell_column="h3_cell",
                weight_column="count",
                accumulate_attributes={"avg_x": "mean"},
            )
            tylertoo.decode(str(out), str(decoded))
            tiles = pq.read_table(decoded).to_pylist()
        # The H3 resolution of each zoom, no finer than the input's 5.
        for zoom, res in enumerate([1, 2, 3, 3, 4, 5, 5]):
            groups: dict[str, list[tuple[int, int | None]]] = {}
            for cell, n, v in rows:
                digits = [cell >> 3 * (15 - r) & 7 for r in range(1, res + 1)]
                parent = h3_cell(cell >> 45 & 0x7F, digits)
                groups.setdefault(f"{parent:x}", []).append((n or 0, v))
            want = {}
            for parent_id, members in groups.items():
                weight = sum(n for n, v in members if v is not None)
                total = sum(n * v for n, v in members if v is not None)
                mean = total / weight if weight else None
                want[parent_id] = (sum(n for n, _ in members), mean)
            got = {
                t["h3_cell"]: (t["count"], t.get("avg_x"))
                for t in tiles
                if t["zoom"] == zoom
            }
            assert got == want, f"z{zoom}"

    def test_a_cell_of_another_system_is_refused(self, tmp_path: Path) -> None:
        source = tmp_path / "cells.parquet"
        pq.write_table(pa.table({"cell": [h3_cell(40, [0, 1])]}), source)
        with pytest.raises(ValueError, match="not a cell of a5"):
            tylertoo.pyramid(
                [f"0-1:a5:{source}"], str(tmp_path / "o.pmtiles"), cell_column="cell"
            )
        with pytest.raises(ValueError, match='"n" is not in the input schema'):
            tylertoo.pyramid(
                [f"0-1:h3:{source}"],
                str(tmp_path / "o.pmtiles"),
                cell_column="cell",
                weight_column="n",
            )

    def test_rows_without_an_id_add_up_over_the_bands(self, tmp_path: Path) -> None:
        bands = []
        for name, zooms, nulls in (("a", "0-1", 1), ("b", "2-3", 2)):
            ids = pa.array([h3_cell(40, [0, 1]), *[None] * nulls], pa.uint64())
            pq.write_table(pa.table({"cell": ids}), tmp_path / f"{name}.parquet")
            bands.append(f"{zooms}:h3:{tmp_path}/{name}.parquet")
        report = tylertoo.pyramid(
            bands, str(tmp_path / "o.pmtiles"), cell_column="cell"
        )
        skipped = [d for d in report["diagnostics"] if "cell_id" in str(d).lower()]
        assert len(skipped) == 1, report["diagnostics"]
        numbers = {v for v in skipped[0].values() if isinstance(v, int)}
        assert numbers == {3, 5}, skipped

    def test_rows_without_an_id_are_named_when_none_is_left(
        self, tmp_path: Path, caplog: pytest.LogCaptureFixture
    ) -> None:
        source = tmp_path / "cells.parquet"
        pq.write_table(pa.table({"cell": pa.array([None] * 2, pa.uint64())}), source)
        with pytest.raises(RuntimeError, match="no output rows"):
            tylertoo.pyramid(
                [f"0-1:h3:{source}"], str(tmp_path / "o.pmtiles"), cell_column="cell"
            )
        assert "skipping 2 of 2 input rows with a null cell id" in caplog.text

    def test_pct_cell_is_the_covered_share_of_the_parent(self, tmp_path: Path) -> None:
        # A5 cells of one resolution have one area, and four make a parent.
        source, out = tmp_path / "cells.parquet", tmp_path / "o.pmtiles"
        ids = ["2652000000000000"]
        pq.write_table(pa.table({"cell": ids, "pct_x": [60.0]}), source)
        tylertoo.pyramid(
            [f"0-1:a5@4:{source}"],
            str(out),
            cell_column="cell",
            accumulate_attributes={"pct_x": "pct_cell"},
        )
        tylertoo.decode(str(out), str(tmp_path / "d.parquet"))
        tiles = pq.read_table(tmp_path / "d.parquet").to_pylist()
        assert [t["pct_x"] for t in tiles] == pytest.approx([15.0] * len(tiles))

        for band, cell_column in (
            (f"0-1:s2:{source}", "cell"),
            (f"0-1:a5:{source}", None),
        ):
            with pytest.raises(ValueError, match="pct_x:pct_cell needs"):
                tylertoo.pyramid(
                    [band],
                    str(out),
                    cell_column=cell_column,
                    accumulate_attributes={"pct_x": "pct_cell"},
                )

    @pytest.mark.parametrize("band", ["0-4:h3@3", "2-4:h3@3"])
    def test_a_fixed_resolution_is_drawn_at_every_zoom(
        self, tmp_path: Path, band: str
    ) -> None:
        ids = [
            h3_cell(40, [a, b, c, 0]) for a in (0, 1) for b in (2, 3) for c in (4, 5)
        ]
        source, out = tmp_path / "cells.parquet", tmp_path / "o.pmtiles"
        pq.write_table(pa.table({"cell": ids}), source)
        tylertoo.pyramid([f"{band}:{source}"], str(out), cell_column="cell")
        tylertoo.decode(str(out), str(tmp_path / "d.parquet"))
        tiles = pq.read_table(tmp_path / "d.parquet").to_pylist()
        want = {
            f"{h3_cell(40, [a, b, c]):x}"
            for a in (0, 1)
            for b in (2, 3)
            for c in (4, 5)
        }
        for zoom in range(int(band[0]), 5):
            assert {t["cell"] for t in tiles if t["zoom"] == zoom} == want

    def test_a_missing_column_is_refused_before_any_band_is_tiled(
        self, tmp_path: Path, caplog: pytest.LogCaptureFixture
    ) -> None:
        # The first band's null id is reported when it is read.
        good, bad = tmp_path / "good.parquet", tmp_path / "bad.parquet"
        ids = pa.array([h3_cell(40, [0, 1]), None], pa.uint64())
        pq.write_table(pa.table({"cell": ids}), good)
        pq.write_table(pa.table({"other": ids}), bad)
        with pytest.raises(ValueError, match='"cell" is not in the input schema'):
            tylertoo.pyramid(
                [f"0-1:h3:{good}:a", f"0-1:h3:{bad}:b"],
                str(tmp_path / "o.pmtiles"),
                cell_column="cell",
            )
        assert "null cell id" not in caplog.text

    def test_the_columns_need_a_cell_band(self, tmp_path: Path) -> None:
        for option in ("cell_column", "weight_column"):
            options: Any = {option: "n"}
            with pytest.raises(ValueError, match="apply to cell bands"):
                tylertoo.pyramid(
                    [f"3-6:{BUILDINGS}:b"], str(tmp_path / "x.pmtiles"), **options
                )
