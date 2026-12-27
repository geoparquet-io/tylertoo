"""The feature lists CI builds with: `test_features.sh` and its callers (#950)."""

import json
import os
import subprocess
import tomllib
from pathlib import Path

ROOT = Path(__file__).resolve().parents[3]
ALIAS = tomllib.loads((ROOT / ".cargo/config.toml").read_text())["alias"]["nt"][-1]


def _run(tmp_path, *packages):
    # A stand-in cargo: `cargo tree` would download every dependency.
    features = {}
    for feature in ALIAS.split(","):
        package, name = feature.split("/")
        features.setdefault(package, {"default": [], "dhat-heap": []})[name] = []
    metadata = {"packages": [{"name": p, "features": f} for p, f in features.items()]}
    (tmp_path / "metadata.json").write_text(json.dumps(metadata))
    cargo = tmp_path / "cargo"
    cargo.write_text(f'#!/bin/sh\n[ "$1" != metadata ] || cat "{tmp_path}/metadata.json"\n')
    cargo.chmod(0o755)
    return subprocess.run(
        [ROOT / "scripts/ci/test_features.sh", *packages],
        env={**os.environ, "PATH": f"{tmp_path}:{os.environ['PATH']}"},
        capture_output=True,
        text=True,
    )


def test_without_arguments_prints_every_feature(tmp_path):
    assert _run(tmp_path).stdout.strip() == ALIAS


def test_named_packages_only(tmp_path):
    out = _run(tmp_path, "tylertoo-io", "tylertoo").stdout.strip().split(",")
    assert out == [f for f in ALIAS.split(",") if f.split("/")[0] in ("tylertoo-io", "tylertoo")]


def test_misspelled_package_fails(tmp_path):
    assert _run(tmp_path, "tylertoo-cor").returncode != 0


def test_criterion_compare_builds_both_sides_alike(tmp_path):
    def metadata(*features):
        return json.dumps(
            {"packages": [{"name": "tylertoo-core", "features": dict.fromkeys(features, [])}]}
        )

    # The base revision (read by --manifest-path) lacks `mlt`.
    (tmp_path / "base.json").write_text(metadata("cli", "dhat-heap"))
    features = tmp_path / "features"
    features.mkdir()
    head = _run(features, "tylertoo-core").stdout.strip()
    assert "tylertoo-core/mlt" in head
    cargo = tmp_path / "cargo"
    cargo.write_text(f"""#!/bin/sh
case "$*" in
  bench*) echo "$*" >> "{tmp_path}/benches" ;;
  *--manifest-path*) cat "{tmp_path}/base.json" ;;
  metadata*) cat "{features}/metadata.json" ;;
esac
""")
    cargo.chmod(0o755)
    subprocess.run(
        [ROOT / "scripts/criterion_compare.sh", "HEAD"],
        env={
            **os.environ,
            "PATH": f"{tmp_path}:{os.environ['PATH']}",
            "CARGO_TARGET_DIR": str(tmp_path / "target"),
            "CRITERION_HOME": str(tmp_path / "criterion"),
            "CRITERION_BENCHES": "algorithmic",
            "GIT_LFS_SKIP_SMUDGE": "1",
        },
        cwd=ROOT,
        check=True,
    )
    build = "bench -p tylertoo-core --features tylertoo-core/cli --bench algorithmic -- "
    assert (tmp_path / "benches").read_text().splitlines() == [
        build + "--save-baseline base",
        build + "--baseline-lenient base",
    ]
