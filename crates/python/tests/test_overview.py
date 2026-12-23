"""Tests for the tylertoo overview pipeline bindings.

Covers overview(), export_pmtiles(), and validate(): API surface, knob
plumbing (one happy-path test per knob group), error propagation, and
output-file validity via the validate() checklist.
"""

import gzip
import inspect
import json
import struct
import tempfile
import types
from pathlib import Path
from typing import Any

import pytest

import tylertoo

FIXTURES_DIR = Path(__file__).parent.parent.parent.parent / "tests" / "fixtures"
REALDATA_DIR = FIXTURES_DIR / "realdata"

BUILDINGS = REALDATA_DIR / "open-buildings.parquet"
ROADS = REALDATA_DIR / "road-detections.parquet"

# A triangle over the western half of the buildings (#826).
MASK_RING = ((1.6, 42.48), (1.79, 42.48), (1.6, 42.63), (1.6, 42.48))

needs_buildings = pytest.mark.skipif(
    not BUILDINGS.exists(), reason="open-buildings.parquet fixture not available"
)
needs_roads = pytest.mark.skipif(
    not ROADS.exists(), reason="road-detections.parquet fixture not available"
)


class TestRemoteInput:
    """Remote-URL input handling (#210) — no network needed."""

    def test_unsupported_scheme_is_helpful_error(self):
        with tempfile.TemporaryDirectory() as tmpdir:
            out = Path(tmpdir) / "o.parquet"
            with pytest.raises(RuntimeError, match="s3://"):
                tylertoo.overview("ftp://example.com/x.parquet", str(out))

    def test_docstring_mentions_remote_urls(self):
        doc = tylertoo.overview.__doc__
        assert doc is not None
        assert "s3://" in doc


STREAMING_SMALL = FIXTURES_DIR / "streaming" / "multi-rowgroup-small.parquet"
DATELINE = FIXTURES_DIR / "streaming" / "out-of-range-dateline.parquet"
# DATELINE with row 7's longitude moved to 600.25, past the one-world wrap
# the export applies (#342), and the stale `geo` bbox dropped.
BEYOND_WRAP = FIXTURES_DIR / "streaming" / "out-of-range-beyond-wrap.parquet"


class TestOutOfRangeExemplars:
    """#553: the report names where out-of-range features are, not only how many."""

    def test_dateline_overhang_is_not_out_of_range(self):
        # #342: a longitude past +180° wraps at export, as in tippecanoe, so
        # row 7's lon 190.25 is drawn at -169.75 rather than lost.
        with tempfile.TemporaryDirectory() as tmpdir:
            out = Path(tmpdir) / "o.parquet"
            report = tylertoo.overview(str(DATELINE), str(out), max_zoom=4)
            assert report["out_of_range_features"] == 0
            assert report["out_of_range_exemplars"] == []
            # #644: reported as wrapped instead.
            assert report["wrapped_features"] == 1

    def test_report_names_the_row_and_coordinate(self):
        with tempfile.TemporaryDirectory() as tmpdir:
            out = Path(tmpdir) / "o.parquet"
            report = tylertoo.overview(str(BEYOND_WRAP), str(out), max_zoom=4)
            assert report["out_of_range_features"] == 1
            # Lost, so not also counted as wrapped (#644).
            assert report["wrapped_features"] == 0
            assert report["out_of_range_exemplars"] == [
                {"part": None, "row": 7, "axis": "lon", "value": 600.25}
            ]


needs_streaming_small = pytest.mark.skipif(
    not STREAMING_SMALL.exists(),
    reason="multi-rowgroup-small.parquet fixture not available",
)


class TestMultiPartitionInput:
    """list[str] input (v0.7 multi-partition): explicit ordered part list."""

    @needs_streaming_small
    def test_list_input_concatenates_parts(self):
        with tempfile.TemporaryDirectory() as tmpdir:
            single = Path(tmpdir) / "single.parquet"
            double = Path(tmpdir) / "double.parquet"
            r1 = tylertoo.overview(str(STREAMING_SMALL), str(single), max_zoom=4)
            r2 = tylertoo.overview(
                [str(STREAMING_SMALL), str(STREAMING_SMALL)],
                str(double),
                max_zoom=4,
            )
            assert r2["input_features"] == 2 * r1["input_features"]

    @needs_streaming_small
    def test_list_input_missing_entry_names_it(self):
        with tempfile.TemporaryDirectory() as tmpdir:
            out = Path(tmpdir) / "o.parquet"
            missing = Path(tmpdir) / "nope.parquet"
            with pytest.raises((RuntimeError, ValueError), match=r"nope\.parquet"):
                tylertoo.overview(
                    [str(STREAMING_SMALL), str(missing)], str(out), max_zoom=4
                )

    def test_input_wrong_type_is_type_error(self):
        with pytest.raises(TypeError, match=r"list\[str\]"):
            tylertoo.overview(123, "/tmp/o.parquet")  # type: ignore[arg-type]

    def test_empty_list_is_an_error(self):
        with pytest.raises((RuntimeError, ValueError)):
            tylertoo.overview([], "/tmp/o.parquet")


class TestOverviewApi:
    """API-surface tests for overview() (no fixture needed)."""

    def test_overview_exists(self):
        assert hasattr(tylertoo, "overview")
        assert callable(tylertoo.overview)

    def test_overview_has_docstring(self):
        doc = tylertoo.overview.__doc__
        assert doc is not None
        assert "overview" in doc.lower()
        assert "GeoParquet" in doc

    def test_overview_requires_input_output(self):
        with pytest.raises(TypeError):
            tylertoo.overview()  # type: ignore[call-arg]

    def test_overview_invalid_mode(self):
        with pytest.raises(tylertoo.ConfigError, match=r"mode.*bogus"):
            tylertoo.overview(
                "/nonexistent.parquet",
                "/tmp/out.parquet",
                mode="bogus",  # type: ignore[arg-type]
            )

    def test_overview_invalid_sort_direction(self):
        with pytest.raises(ValueError, match="sort_direction"):
            tylertoo.overview(
                "/nonexistent.parquet",
                "/tmp/out.parquet",
                sort_direction="sideways",  # type: ignore[arg-type]
            )

    def test_overview_sort_key_and_class_rank_conflict(self):
        with pytest.raises(ValueError, match="mutually exclusive"):
            tylertoo.overview(
                "/nonexistent.parquet",
                "/tmp/out.parquet",
                sort_key="population",
                class_rank_column="road_class",
                class_ranks={"motorway": 5.0},
            )

    def test_overview_class_ranks_without_column(self):
        with pytest.raises(ValueError, match="class_rank"):
            tylertoo.overview(
                "/nonexistent.parquet",
                "/tmp/out.parquet",
                class_ranks={"motorway": 5.0},
            )

    def test_overview_class_rank_column_without_ranks(self):
        with pytest.raises(ValueError, match="class_rank"):
            tylertoo.overview(
                "/nonexistent.parquet",
                "/tmp/out.parquet",
                class_rank_column="road_class",
            )

    def test_overview_empty_class_ranks(self):
        # One message for every spelling of a class ranking (#779).
        with pytest.raises(tylertoo.ConfigError, match="at least one class rank"):
            tylertoo.overview(
                "/nonexistent.parquet",
                "/tmp/out.parquet",
                class_rank_column="road_class",
                class_ranks={},
            )

    def test_overview_accumulate_requires_cluster(self):
        with pytest.raises(ValueError, match="cluster"):
            tylertoo.overview(
                "/nonexistent.parquet",
                "/tmp/out.parquet",
                accumulate_attributes={"population": "sum"},
            )

    def test_overview_invalid_accumulate_op(self):
        with pytest.raises(ValueError, match="op"):
            tylertoo.overview(
                "/nonexistent.parquet",
                "/tmp/out.parquet",
                cluster=True,
                accumulate_attributes={"population": "median"},  # type: ignore[dict-item]
            )

    def test_overview_cluster_requires_duplicating(self):
        with pytest.raises(ValueError, match="duplicating"):
            tylertoo.overview(
                "/nonexistent.parquet",
                "/tmp/out.parquet",
                mode="partitioning",
                cluster=True,
            )

    @needs_buildings
    def test_overview_invalid_gsds(self):
        """Non-decreasing GSD lists are rejected by core (ValueError)."""
        with tempfile.TemporaryDirectory() as tmpdir:
            out = Path(tmpdir) / "out.parquet"
            with pytest.raises(ValueError, match="level"):
                tylertoo.overview(str(BUILDINGS), str(out), gsds=[100.0, 200.0])

    @needs_buildings
    def test_overview_invalid_zoom_range(self):
        with tempfile.TemporaryDirectory() as tmpdir:
            out = Path(tmpdir) / "out.parquet"
            with pytest.raises(ValueError, match="level"):
                tylertoo.overview(str(BUILDINGS), str(out), min_zoom=8, max_zoom=2)

    def test_overview_nonexistent_input(self):
        with pytest.raises(RuntimeError):
            tylertoo.overview("/nonexistent/input.parquet", "/tmp/out.parquet")


class TestExportPmtilesApi:
    def test_export_pmtiles_exists(self):
        assert hasattr(tylertoo, "export_pmtiles")
        assert callable(tylertoo.export_pmtiles)

    def test_export_pmtiles_has_docstring(self):
        doc = tylertoo.export_pmtiles.__doc__
        assert doc is not None
        assert "PMTiles" in doc

    def test_export_pmtiles_nonexistent_input(self):
        with pytest.raises(RuntimeError):
            tylertoo.export_pmtiles("/nonexistent.parquet", "/tmp/out.pmtiles")

    def test_export_pmtiles_rejects_missing_spill_dir(self):
        """#427: spill_dir is validated before any work, naming the flag."""
        with tempfile.TemporaryDirectory() as tmpdir:
            missing = Path(tmpdir) / "no-such-dir"
            pattern = r"spill-dir .* not an existing directory"
            with pytest.raises(tylertoo.ConfigError, match=pattern):
                tylertoo.export_pmtiles(
                    "/nonexistent.parquet",
                    str(Path(tmpdir) / "out.pmtiles"),
                    spill_dir=missing,
                )


class TestValidateApi:
    def test_validate_exists(self):
        assert hasattr(tylertoo, "validate")
        assert callable(tylertoo.validate)

    def test_validate_has_docstring(self):
        doc = tylertoo.validate.__doc__
        assert doc is not None
        assert "check" in doc.lower()

    def test_validate_nonexistent_file(self):
        with pytest.raises(RuntimeError):
            tylertoo.validate("/nonexistent.parquet")


@needs_buildings
class TestOverviewIntegration:
    """End-to-end knob-group coverage against the open-buildings fixture."""

    def _overview(self, tmpdir, **kwargs):
        out = Path(tmpdir) / "overview.parquet"
        report = tylertoo.overview(str(BUILDINGS), str(out), **kwargs)
        assert out.exists()
        return out, report

    def test_mask_path_and_geometry_keep_the_same_features(self):
        # Shapely's duck type: an object with `wkb` bytes.
        geometry = types.SimpleNamespace(
            wkb=struct.pack("<BIII", 1, 3, 1, len(MASK_RING))
            + b"".join(struct.pack("<dd", x, y) for x, y in MASK_RING)
        )

        with tempfile.TemporaryDirectory() as tmpdir:
            mask = Path(tmpdir) / "mask.geojson"
            mask.write_text(json.dumps({"type": "Polygon", "coordinates": [MASK_RING]}))
            _, by_path = self._overview(tmpdir, mask=mask)
            _, by_geometry = self._overview(tmpdir, mask=geometry)
            assert 0 < by_path["input_features"] < 1000
            assert by_geometry["input_features"] == by_path["input_features"]

    def test_mask_that_is_not_polygonal_is_a_config_error(self):
        with tempfile.TemporaryDirectory() as tmpdir:
            mask = Path(tmpdir) / "mask.geojson"
            mask.write_text('{"type": "Point", "coordinates": [1.7, 42.5]}')
            with pytest.raises(tylertoo.ConfigError, match="--mask"):
                self._overview(tmpdir, mask=str(mask))

    def test_overview_defaults_and_report(self):
        with tempfile.TemporaryDirectory() as tmpdir:
            out, report = self._overview(tmpdir)

            assert report["mode"] == "duplicating"
            assert report["input_features"] > 0
            assert report["total_rows"] >= report["input_features"]
            assert report["duration_secs"] > 0
            # Local inputs carry no remote fetch counters (#210).
            assert report["remote_fetch"] is None
            # #451: this fixture declares its CRS, so the assume-WGS84
            # fallback must not be flagged (the field is always present).
            assert report["crs_assumed_wgs84"] is False
            # #708: the version verdict is on the report too.
            assert report["geo_version"] == {"status": "known", "version": "1.0.0"}
            # #644: in-range input, but the key is always present.
            assert report["wrapped_features"] == 0
            # z0..z6 requested; coarse levels where every (tiny) building falls
            # below the visibility gate are omitted, so <= 7 levels survive and
            # the canonical (finest) one is always z6 with every input feature.
            assert 1 <= len(report["levels"]) <= 7
            for i, lvl in enumerate(report["levels"]):
                assert lvl["level"] == i
                assert lvl["gsd"] > 0
                assert lvl["feature_count"] >= 0
                assert lvl["vertex_count"] >= 0
            assert report["levels"][-1]["zoom"] == 6
            assert report["levels"][-1]["feature_count"] == report["input_features"]

            # Output must pass the spec conformance checklist.
            result = tylertoo.validate(str(out))
            assert result["valid"] is True
            assert len(result["checks"]) > 0
            assert all(c["passed"] for c in result["checks"])

    def test_overview_report_keys_match_the_typed_dict(self):
        with tempfile.TemporaryDirectory() as tmpdir:
            _, report = self._overview(tmpdir)
            # The dict is the Rust report's serde shape: exactly the keys the
            # TypedDict declares.
            assert set(report) == set(tylertoo.OverviewReport.__annotations__)
            # The requested row-group cap was used as is.
            assert report["effective_max_row_group_size"] is None

    def test_overview_report_clamp_accounting(self):
        """Auto-clamp accounting (#211): written + skipped == planned (z0..z6),
        and every skipped entry names its planned level, GSD, and zoom."""
        with tempfile.TemporaryDirectory() as tmpdir:
            _, report = self._overview(tmpdir)
            skipped = report["skipped_empty_levels"]
            assert len(report["levels"]) + len(skipped) == 7
            assert all(0 <= s["planned_level"] < 7 for s in skipped)
            assert all(s["gsd"] > 0 for s in skipped)
            assert all(s["zoom"] == s["planned_level"] for s in skipped)

    def test_overview_zoom_range(self):
        """Fine zooms suit the small building footprints: all levels survive."""
        with tempfile.TemporaryDirectory() as tmpdir:
            _, report = self._overview(tmpdir, min_zoom=11, max_zoom=14)
            assert len(report["levels"]) == 4
            assert report["levels"][0]["zoom"] == 11
            assert report["levels"][-1]["zoom"] == 14

    def test_overview_max_zoom_auto(self):
        """#444: max_zoom="auto" estimates a zoom from the input instead of
        taking a literal, and the resulting plan still resolves and writes."""
        with tempfile.TemporaryDirectory() as tmpdir:
            _, report = self._overview(tmpdir, min_zoom=0, max_zoom="auto")
            # open-buildings (~30m buildings ~23m apart) pins to z14, the
            # same value the core characterization test asserts.
            assert report["levels"][-1]["zoom"] == 14

    def test_overview_max_zoom_auto_checks_the_output_before_reading(self):
        """#452: "auto" reads the input to estimate, so an output in a
        missing directory is refused first, naming the directory."""
        with tempfile.TemporaryDirectory() as tmpdir:
            missing = Path(tmpdir) / "no-such-dir"
            with pytest.raises(RuntimeError, match="does not exist") as exc:
                tylertoo.overview(
                    str(Path(tmpdir) / "missing-input.parquet"),
                    str(missing / "out.parquet"),
                    max_zoom="auto",
                )
            assert str(missing) in str(exc.value)
            assert "missing-input" not in str(exc.value)

    def test_overview_max_zoom_auto_min_zoom_above_ceiling_raises(self):
        with (
            tempfile.TemporaryDirectory() as tmpdir,
            pytest.raises(ValueError, match="min-zoom 17"),
        ):
            self._overview(tmpdir, min_zoom=17, max_zoom="auto")

    def test_overview_max_zoom_out_of_range_int_raises_value_error(self):
        with (
            tempfile.TemporaryDirectory() as tmpdir,
            pytest.raises(ValueError, match="between 0 and 255"),
        ):
            self._overview(tmpdir, max_zoom=300)

    def test_overview_max_zoom_garbled_string_raises_value_error(self):
        with (
            tempfile.TemporaryDirectory() as tmpdir,
            pytest.raises(ValueError, match="auto"),
        ):
            self._overview(tmpdir, max_zoom="not-a-zoom")

    def test_overview_explicit_gsds(self):
        with tempfile.TemporaryDirectory() as tmpdir:
            _, report = self._overview(tmpdir, gsds=[8.0, 2.0], polygon_visibility=0.0)
            assert len(report["levels"]) == 2
            assert report["levels"][0]["gsd"] == pytest.approx(8.0)
            # Explicit-GSD levels carry no zoom.
            assert report["levels"][0]["zoom"] is None

    def test_overview_gsd_base(self):
        with tempfile.TemporaryDirectory() as tmpdir:
            _, report = self._overview(tmpdir, max_zoom=3, gsd_base=512.0)
            # gsd(z) = C / base / 2^z; the canonical level is always present.
            assert report["levels"][-1]["gsd"] == pytest.approx(
                40075016.685578488 / 512.0 / 2**3
            )

    def test_overview_partitioning_mode(self):
        with tempfile.TemporaryDirectory() as tmpdir:
            out, report = self._overview(tmpdir, mode="partitioning", max_zoom=4)
            assert report["mode"] == "partitioning"
            # Partitioning: each feature appears exactly once.
            assert report["total_rows"] == report["input_features"]
            assert tylertoo.validate(str(out))["valid"] is True

    def test_overview_thinning_and_visibility_knobs(self):
        with tempfile.TemporaryDirectory() as tmpdir:
            _, dense = self._overview(
                tmpdir,
                min_zoom=10,
                max_zoom=14,
                point_thinning=1.0,
                line_thinning=0.5,
                polygon_thinning=0.5,
                line_visibility=0.5,
                polygon_visibility=0.0,
            )
        with tempfile.TemporaryDirectory() as tmpdir:
            _, sparse = self._overview(
                tmpdir,
                min_zoom=10,
                max_zoom=14,
                polygon_thinning=8.0,
                polygon_visibility=16.0,
            )
        assert sparse["total_rows"] < dense["total_rows"]

    def test_overview_simplify_factor_and_collapse(self):
        with tempfile.TemporaryDirectory() as tmpdir:
            _, crude = self._overview(
                tmpdir, max_zoom=4, simplify_factor=8.0, collapse=True
            )
        with tempfile.TemporaryDirectory() as tmpdir:
            _, fine = self._overview(tmpdir, max_zoom=4, simplify_factor=0.1)
        assert crude["total_vertices"] <= fine["total_vertices"]

    def test_overview_collapse_square_and_representation(self):
        # #279: type-preserving placeholder squares as the global disposition.
        with tempfile.TemporaryDirectory() as tmpdir:
            out, _ = self._overview(
                tmpdir, max_zoom=4, collapse_square=True, polygon_visibility=0.0
            )
            assert tylertoo.validate(str(out))["valid"] is True
        # #317: zoom-band representation selector (points coarse, geom fine).
        with tempfile.TemporaryDirectory() as tmpdir:
            out, report = self._overview(
                tmpdir, min_zoom=0, max_zoom=4, representation="0-2:point"
            )
            assert tylertoo.validate(str(out))["valid"] is True
            assert report["input_features"] > 0

    def test_overview_collapse_square_conflicts_with_collapse(self):
        with (
            tempfile.TemporaryDirectory() as tmpdir,
            pytest.raises(ValueError, match="mutually exclusive"),
        ):
            self._overview(tmpdir, max_zoom=4, collapse=True, collapse_square=True)

    def test_overview_representation_rejects_bad_spec(self):
        with (
            tempfile.TemporaryDirectory() as tmpdir,
            pytest.raises(ValueError, match="representation"),
        ):
            self._overview(tmpdir, max_zoom=4, representation="0-2:blob")

    def test_overview_sort_key(self):
        with tempfile.TemporaryDirectory() as tmpdir:
            out, _ = self._overview(tmpdir, max_zoom=4, sort_key="area_in_meters")
            assert tylertoo.validate(str(out))["valid"] is True

    def test_overview_sort_key_ascending(self):
        with tempfile.TemporaryDirectory() as tmpdir:
            out, _ = self._overview(
                tmpdir,
                max_zoom=4,
                sort_key="area_in_meters",
                sort_direction="asc",
            )
            assert tylertoo.validate(str(out))["valid"] is True

    def test_overview_sort_key_missing_column(self):
        with tempfile.TemporaryDirectory() as tmpdir:
            out = Path(tmpdir) / "overview.parquet"
            with pytest.raises(ValueError, match="not found"):
                tylertoo.overview(str(BUILDINGS), str(out), sort_key="no_such_column")

    def test_overview_no_auto_rank(self):
        with tempfile.TemporaryDirectory() as tmpdir:
            out, _ = self._overview(tmpdir, max_zoom=4, no_auto_rank=True)
            assert tylertoo.validate(str(out))["valid"] is True

    def test_overview_density_budget_knobs(self):
        with tempfile.TemporaryDirectory() as tmpdir:
            _, budget_off = self._overview(tmpdir, max_zoom=4, density_drop=False)
        with tempfile.TemporaryDirectory() as tmpdir:
            _, hard = self._overview(tmpdir, max_zoom=4, drop_rate=4.0, drop_gamma=2.0)
        assert hard["total_rows"] <= budget_off["total_rows"]

    def test_overview_cluster_and_accumulate(self):
        with tempfile.TemporaryDirectory() as tmpdir:
            out, _ = self._overview(
                tmpdir,
                max_zoom=4,
                cluster=True,
                accumulate_attributes={"area_in_meters": "sum"},
            )
            assert tylertoo.validate(str(out))["valid"] is True

    def test_overview_accumulate_missing_column(self):
        with tempfile.TemporaryDirectory() as tmpdir:
            out = Path(tmpdir) / "overview.parquet"
            with pytest.raises(ValueError, match="not found"):
                tylertoo.overview(
                    str(BUILDINGS),
                    str(out),
                    cluster=True,
                    accumulate_attributes={"no_such_column": "sum"},
                )

    def test_overview_coalesce_knobs(self):
        with tempfile.TemporaryDirectory() as tmpdir:
            out, _ = self._overview(
                tmpdir,
                max_zoom=4,
                coalesce_lines=True,
                coalesce_snap=2.0,
                coalesce_junction_angle=30.0,
                coalesce_max_level_rows=100_000,
            )
            assert tylertoo.validate(str(out))["valid"] is True

    def test_overview_no_coalesce(self):
        with tempfile.TemporaryDirectory() as tmpdir:
            out, _ = self._overview(tmpdir, max_zoom=4, coalesce_lines=False)
            assert tylertoo.validate(str(out))["valid"] is True

    def test_overview_streaming_keyword_is_gone(self):
        # #440: the in-memory engine switch was removed.
        with (
            tempfile.TemporaryDirectory() as tmpdir,
            pytest.raises(tylertoo.ConfigError, match="streaming"),
        ):
            self._overview(tmpdir, max_zoom=4, streaming=False)

    def test_overview_read_batch_size(self):
        with tempfile.TemporaryDirectory() as tmpdir:
            _, small = self._overview(tmpdir, max_zoom=4, read_batch_size=512)
        with tempfile.TemporaryDirectory() as tmpdir:
            _, default = self._overview(tmpdir, max_zoom=4)
        assert small["total_rows"] == default["total_rows"]

    def test_overview_writer_options(self):
        with tempfile.TemporaryDirectory() as tmpdir:
            out, _ = self._overview(
                tmpdir, max_zoom=4, row_group_size=500, full_column_stats=True
            )
            assert tylertoo.validate(str(out))["valid"] is True

    def test_overview_cogp_compat(self):
        with tempfile.TemporaryDirectory() as tmpdir:
            out, _ = self._overview(
                tmpdir, mode="partitioning", max_zoom=4, cogp_compat=True
            )
            assert tylertoo.validate(str(out))["valid"] is True


@needs_roads
class TestOverviewClassRankIntegration:
    """road-detections.parquet carries a string `geometry_type` column."""

    def test_overview_class_rank(self):
        with tempfile.TemporaryDirectory() as tmpdir:
            out = Path(tmpdir) / "overview.parquet"
            tylertoo.overview(
                str(ROADS),
                str(out),
                max_zoom=4,
                class_rank_column="geometry_type",
                class_ranks={"LineString": 3.0, "MultiLineString": 2.0},
            )
            assert tylertoo.validate(str(out))["valid"] is True

    def test_overview_class_rank_unknown_override(self):
        with tempfile.TemporaryDirectory() as tmpdir:
            out = Path(tmpdir) / "overview.parquet"
            tylertoo.overview(
                str(ROADS),
                str(out),
                max_zoom=4,
                class_rank_column="geometry_type",
                class_ranks={"LineString": 3.0},
                class_rank_unknown=-5.0,
            )
            assert out.exists()

    def test_overview_class_rank_rejects_non_finite(self):
        """#428: NaN/inf ranks cannot be ordered against other classes.

        A NaN rank is not comparable at all (the cell incumbent would
        silently keep every cell it contests), and the ``unknown_rank``
        derivation uses ``min()``, which ignores NaN — one would leave
        unlisted values outranking every listed class.
        """
        with tempfile.TemporaryDirectory() as tmpdir:
            out = Path(tmpdir) / "overview.parquet"
            for bad in (float("nan"), float("inf"), float("-inf")):
                with pytest.raises(ValueError, match="finite"):
                    tylertoo.overview(
                        str(ROADS),
                        str(out),
                        max_zoom=4,
                        class_rank_column="geometry_type",
                        class_ranks={"LineString": bad, "MultiLineString": 2.0},
                    )
                with pytest.raises(ValueError, match="finite"):
                    tylertoo.overview(
                        str(ROADS),
                        str(out),
                        max_zoom=4,
                        class_rank_column="geometry_type",
                        class_ranks={"LineString": 3.0},
                        class_rank_unknown=bad,
                    )

    def test_overview_class_rank_missing_column(self):
        with tempfile.TemporaryDirectory() as tmpdir:
            out = Path(tmpdir) / "overview.parquet"
            with pytest.raises(ValueError, match="not found"):
                tylertoo.overview(
                    str(ROADS),
                    str(out),
                    class_rank_column="no_such_column",
                    class_ranks={"LineString": 3.0},
                )


@needs_buildings
class TestExportPmtilesIntegration:
    def _make_overview(self, tmpdir, **kwargs):
        out = Path(tmpdir) / "overview.parquet"
        # polygon_visibility=0 keeps every level populated for the tiny
        # building footprints, so the export covers the full zoom range.
        kwargs.setdefault("polygon_visibility", 0.0)
        tylertoo.overview(str(BUILDINGS), str(out), min_zoom=11, max_zoom=14, **kwargs)
        return out

    def test_export_defaults_and_report(self):
        with tempfile.TemporaryDirectory() as tmpdir:
            ovr = self._make_overview(tmpdir)
            pm = Path(tmpdir) / "out.pmtiles"
            report = tylertoo.export_pmtiles(str(ovr), str(pm))

            assert pm.exists()
            assert pm.stat().st_size > 0
            assert set(report) == set(tylertoo.ExportReport.__annotations__)
            assert report["mode"] == "duplicating"
            assert report["min_zoom"] == 11
            assert report["max_zoom"] == 14
            assert report["total_tiles"] > 0
            assert report["oversized_tiles"] == 0
            assert len(report["zooms"]) == 4
            for z in report["zooms"]:
                assert z["zoom"] == z["level"] + report["min_zoom"]
                assert z["tile_count"] > 0

    def test_export_spill_dir_is_accepted(self):
        """#427: an existing spill_dir is accepted (and left clean)."""
        with tempfile.TemporaryDirectory() as tmpdir:
            ovr = self._make_overview(tmpdir)
            pm = Path(tmpdir) / "out.pmtiles"
            spill = Path(tmpdir) / "spill"
            spill.mkdir()
            report = tylertoo.export_pmtiles(str(ovr), str(pm), spill_dir=spill)
            assert pm.exists()
            assert report["total_tiles"] > 0
            assert list(spill.iterdir()) == [], "spill files must be removed"

    def test_export_knobs(self):
        with tempfile.TemporaryDirectory() as tmpdir:
            ovr = self._make_overview(tmpdir)
            pm = Path(tmpdir) / "out.pmtiles"
            report = tylertoo.export_pmtiles(
                str(ovr),
                str(pm),
                layer_name="buildings",
                tile_buffer=16,
                extent=8192,
                tile_size_limit=200_000,
            )
            assert pm.exists()
            assert report["total_tiles"] > 0

    @pytest.mark.parametrize(
        ("kwargs", "needle"),
        [
            ({"extent": 0}, "extent 0"),
            ({"tile_buffer": 257}, "--tile-buffer 257"),
            ({"tile_buffer": 100_000}, "--tile-buffer 100000"),
        ],
    )
    def test_export_rejects_bad_extent_and_tile_buffer(self, kwargs, needle):
        """#433: ``extent=0`` and a ``tile_buffer`` past the 256px cap are
        refused before any tile is written, naming the value."""
        with tempfile.TemporaryDirectory() as tmpdir:
            ovr = self._make_overview(tmpdir)
            pm = Path(tmpdir) / "out.pmtiles"
            with pytest.raises(Exception, match=needle):
                tylertoo.export_pmtiles(str(ovr), str(pm), **kwargs)
            assert not pm.exists() or pm.stat().st_size == 0

    def test_export_feature_id(self):
        """#443: ``feature_id=`` reaches the export: an integer column works,
        an unknown or non-integer one is rejected before any tile."""
        with tempfile.TemporaryDirectory() as tmpdir:
            ovr = self._make_overview(tmpdir)
            pm = Path(tmpdir) / "out.pmtiles"
            report = tylertoo.export_pmtiles(str(ovr), str(pm), feature_id="s2_id")
            assert report["total_tiles"] > 0
            with pytest.raises(ValueError, match='--feature-id column "nope"'):
                tylertoo.export_pmtiles(str(ovr), str(pm), feature_id="nope")
            with pytest.raises(ValueError, match="cast a string or float id"):
                tylertoo.export_pmtiles(str(ovr), str(pm), feature_id="bf_source")

    def test_export_rejects_non_overview_input(self):
        with tempfile.TemporaryDirectory() as tmpdir:
            pm = Path(tmpdir) / "out.pmtiles"
            with pytest.raises(RuntimeError):
                tylertoo.export_pmtiles(str(BUILDINGS), str(pm))


@needs_buildings
class TestValidateIntegration:
    def test_validate_structure(self):
        with tempfile.TemporaryDirectory() as tmpdir:
            ovr = Path(tmpdir) / "overview.parquet"
            tylertoo.overview(str(BUILDINGS), str(ovr), max_zoom=3)

            result = tylertoo.validate(str(ovr))
            assert set(result.keys()) == {"valid", "checks"}
            assert isinstance(result["valid"], bool)
            for check in result["checks"]:
                assert isinstance(check["name"], str)
                assert isinstance(check["passed"], bool)
                assert isinstance(check["message"], str)

    def test_validate_rejects_plain_geoparquet(self):
        """A plain (non-overview) GeoParquet file must fail validation."""
        result = tylertoo.validate(str(BUILDINGS))
        assert result["valid"] is False
        assert any(not c["passed"] for c in result["checks"])


@needs_buildings
class TestFeatureOrder:
    """#361: the `feature_order` kwarg is parsed in Python, not just in Rust.

    A bad spelling must be rejected at the binding rather than silently
    falling back to input order, which is what "sort by a column that does
    not exist" would look like to a caller.
    """

    def test_rejects_an_unknown_sort_direction(self):
        with tempfile.TemporaryDirectory() as tmpdir:
            out = Path(tmpdir) / "out.pmtiles"
            with pytest.raises((ValueError, RuntimeError), match="asc"):
                tylertoo.export_pmtiles(
                    str(BUILDINGS), str(out), feature_order="level:dsc"
                )

    def test_rejects_an_empty_column_name(self):
        with tempfile.TemporaryDirectory() as tmpdir:
            out = Path(tmpdir) / "out.pmtiles"
            with pytest.raises((ValueError, RuntimeError)):
                tylertoo.export_pmtiles(str(BUILDINGS), str(out), feature_order=":asc")

    @pytest.mark.parametrize("spec", ["input", "s2_id", "s2_id:asc", "s2_id:desc"])
    def test_accepts_the_documented_spellings(self, spec):
        """Every spelling the docstring advertises must run to completion."""
        with tempfile.TemporaryDirectory() as tmpdir:
            out = Path(tmpdir) / "out.pmtiles"
            tylertoo.convert(str(BUILDINGS), str(out), max_zoom=1, feature_order=spec)
            assert out.stat().st_size > 0


@needs_buildings
class TestMistypedExportColumns:
    """#949: the name is checked against the input, before the convert."""

    @pytest.mark.parametrize(
        "kwargs",
        [
            {"feature_id": "s2id"},
            {"string_properties": ["s2id"]},
            {"feature_order": "s2id"},
        ],
    )
    def test_convert_raises_value_error_and_writes_nothing(self, tmp_path, kwargs):
        out = tmp_path / "out.pmtiles"
        overview = tmp_path / "overview.parquet"
        with pytest.raises(ValueError, match=r'"s2id".*"s2_id"'):
            tylertoo.convert(
                str(BUILDINGS),
                str(out),
                max_zoom=1,
                keep_overview=str(overview),
                **kwargs,
            )
        assert not out.exists()
        assert not overview.exists(), "the convert ran first"

    def test_export_warns_about_an_absent_order_column(self, tmp_path):
        overview = tmp_path / "overview.parquet"
        tylertoo.overview(str(BUILDINGS), str(overview), max_zoom=1)
        with pytest.warns(UserWarning, match='--feature-order names "s2id"'):
            tylertoo.export_pmtiles(
                str(overview), str(tmp_path / "out.pmtiles"), feature_order="s2id"
            )

    def test_an_id_another_option_reads_is_a_config_error(self, tmp_path):
        with pytest.raises(tylertoo.ConfigError, match="--string-property"):
            tylertoo.convert(
                "never-read.parquet",
                str(tmp_path / "out.pmtiles"),
                feature_id="s2_id",
                string_properties=["s2_id"],
            )


OVERTURE_NAMES = FIXTURES_DIR / "properties" / "overture-names.parquet"

needs_overture_names = pytest.mark.skipif(
    not OVERTURE_NAMES.exists(), reason="overture-names.parquet fixture not available"
)


def _archive_metadata(path):
    """The PMTiles v3 JSON metadata block (offset/length at header bytes 24..40)."""
    buf = Path(path).read_bytes()
    off, length = struct.unpack_from("<QQ", buf, 24)
    return json.loads(gzip.decompress(buf[off : off + length]))


class TestNestedProperties:
    """#434: an Overture-shaped input (`names` struct, `sources` list, a
    binary column) keeps its nested columns as JSON strings and reports the
    binary column it had to drop.
    """

    @needs_overture_names
    def test_names_struct_survives_as_a_json_string_and_binary_is_reported(self):
        with tempfile.TemporaryDirectory() as tmpdir:
            ovr = Path(tmpdir) / "overview.parquet"
            pm = Path(tmpdir) / "out.pmtiles"
            tylertoo.overview(str(OVERTURE_NAMES), str(ovr), max_zoom=8)
            report = tylertoo.export_pmtiles(str(ovr), str(pm))

            assert report["skipped_property_columns"] == [
                {"name": "raw", "data_type": "Binary"}
            ]

            fields = {}
            for layer in _archive_metadata(pm)["vector_layers"]:
                fields.update(layer["fields"])
            assert fields["names"] == "String"
            assert fields["sources"] == "String"
            assert fields["id"] == "Number"
            assert "raw" not in fields
            assert "bbox" not in fields

    @needs_buildings
    def test_a_scalar_only_export_reports_no_skipped_columns(self):
        with tempfile.TemporaryDirectory() as tmpdir:
            ovr = Path(tmpdir) / "overview.parquet"
            pm = Path(tmpdir) / "out.pmtiles"
            tylertoo.overview(str(BUILDINGS), str(ovr), min_zoom=11, max_zoom=12)
            report = tylertoo.export_pmtiles(str(ovr), str(pm))
            assert report["skipped_property_columns"] == []


class TestPublicationMetadata:
    """`export_pmtiles(name=, description=, attribution=)` writes the three
    top-level metadata strings, exactly as given, and nothing else changes.
    """

    KEYS = ("name", "description", "attribution")
    HTML = '<a href="https://www.nps.gov/">© NPS</a> & "friends"\n☃'

    @staticmethod
    def _tiles(path):
        """Every tile blob in the archive, keyed by file offset order."""
        buf = Path(path).read_bytes()
        data_off, data_len = struct.unpack_from("<QQ", buf, 56)
        return buf[data_off : data_off + data_len]

    @pytest.fixture
    def overview_file(self, tmp_path):
        ovr = tmp_path / "overview.parquet"
        tylertoo.overview(str(BUILDINGS), str(ovr), min_zoom=11, max_zoom=12)
        return ovr

    @needs_buildings
    def test_all_three_keywords_write_exact_values(self, overview_file, tmp_path):
        plain, pm = tmp_path / "plain.pmtiles", tmp_path / "pm.pmtiles"
        base = tylertoo.export_pmtiles(str(overview_file), str(plain))
        report = tylertoo.export_pmtiles(
            str(overview_file),
            str(pm),
            name="Buildings",
            description="",
            attribution=self.HTML,
        )
        meta = _archive_metadata(pm)
        assert meta["name"] == "Buildings"
        assert meta["description"] == ""
        assert meta["attribution"] == self.HTML

        # Two runs differ in their time and, under a cgroup memory limit, in
        # the memory headroom the `memory_budget` diagnostic reports.
        def run_independent(r):
            out = {k: v for k, v in r.items() if k != "duration_secs"}
            out["diagnostics"] = [
                {k: v for k, v in d.items() if k not in ("machine", "limit")}
                if d["kind"] == "memory_budget"
                else d
                for d in r["diagnostics"]
            ]
            return out

        assert run_independent(report) == run_independent(base)
        assert self._tiles(pm) == self._tiles(plain)

    @needs_buildings
    def test_defaults_omit_all_three_keys(self, overview_file, tmp_path):
        pm = tmp_path / "pm.pmtiles"
        tylertoo.export_pmtiles(str(overview_file), str(pm))
        assert not set(self.KEYS) & _archive_metadata(pm).keys()

    @needs_buildings
    @pytest.mark.parametrize("key", KEYS)
    def test_each_keyword_alone(self, overview_file, tmp_path, key):
        pm = tmp_path / "pm.pmtiles"
        kwargs: dict[str, Any] = {key: "x"}
        tylertoo.export_pmtiles(str(overview_file), str(pm), **kwargs)
        meta = _archive_metadata(pm)
        assert meta[key] == "x"
        assert not (set(self.KEYS) - {key}) & meta.keys()

    @needs_buildings
    @pytest.mark.parametrize("key", KEYS)
    def test_wrong_type_is_refused(self, overview_file, tmp_path, key):
        kwargs: dict[str, Any] = {key: 1}
        with pytest.raises(tylertoo.ConfigError):
            tylertoo.export_pmtiles(
                str(overview_file), str(tmp_path / "pm.pmtiles"), **kwargs
            )

    @pytest.mark.parametrize("key", KEYS)
    def test_oversized_value_is_a_value_error(self, tmp_path, key):
        # Checked with the other option values, before the input is opened,
        # so the input need not exist.
        kwargs: dict[str, Any] = {key: "x" * (16 * 1024 * 1024)}
        out = tmp_path / "pm.pmtiles"
        with pytest.raises(ValueError, match=key):
            tylertoo.export_pmtiles(
                str(tmp_path / "missing.parquet"), str(out), **kwargs
            )
        assert not out.exists()

    @needs_buildings
    def test_keywords_are_keyword_only(self, overview_file, tmp_path):
        with pytest.raises(TypeError):
            tylertoo.export_pmtiles(  # type: ignore[misc]
                str(overview_file), str(tmp_path / "pm.pmtiles"), "x"
            )

    def test_convert_takes_them_keyword_only(self):
        # #779: convert() takes every `tiles` flag, these included; the
        # positional prefix it has always had stays unchanged.
        params = inspect.signature(tylertoo.convert).parameters
        for key in self.KEYS:
            assert params[key].kind is inspect.Parameter.KEYWORD_ONLY


@needs_buildings
def test_export_pmtiles_coverage_fill_reaches_the_export():
    """`coverage_fill=True` draws a fill under coarse tiles (#750); off by
    default, the report counts none."""
    with tempfile.TemporaryDirectory() as tmpdir:
        ov = Path(tmpdir) / "overview.parquet"
        tylertoo.overview(str(BUILDINGS), str(ov), min_zoom=0, max_zoom=12)
        off = tylertoo.export_pmtiles(str(ov), str(Path(tmpdir) / "off.pmtiles"))
        on = tylertoo.export_pmtiles(
            str(ov), str(Path(tmpdir) / "on.pmtiles"), coverage_fill=True
        )
        assert sum(z["fill_polygons"] for z in off["zooms"]) == 0
        assert sum(z["fill_polygons"] for z in on["zooms"]) > 0
        assert on["zooms"][-1]["fill_polygons"] == 0
