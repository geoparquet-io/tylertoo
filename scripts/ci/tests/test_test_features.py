"""`test_features.sh` keeps only the named packages' features (#950)."""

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
