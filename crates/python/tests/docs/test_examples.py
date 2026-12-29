"""The tutorials: every step script is shown verbatim and runs as shown.

Each directory under ``examples/`` is one tutorial. Its ``README.md`` is the
page the docs site includes; its numbered ``0*.sh`` / ``0*.py`` files are
the steps. The tests run the steps in order in one scratch directory, then
check that the README shows each step verbatim, followed by output the
run reproduces.
"""

from __future__ import annotations

import os
import subprocess
import sys
from pathlib import Path

import pytest
from doc_blocks import (
    EXAMPLES_DIR,
    example_steps,
    expected_output,
    fence_for,
    missing_lines,
    rendered_source,
    stage_input,
    without_bytes,
    zoom_table,
)

EXAMPLES = sorted(p for p in EXAMPLES_DIR.glob("*/") if p.is_dir())
STEPS = [(ex, step) for ex in EXAMPLES for step in example_steps(ex)]

# Tutorials that tile a whole country from the network run nightly
# (.github/workflows/tutorials.yml), not on every pull request. Their
# scripts are still checked verbatim on every run.
NIGHTLY = {"brazil-fields"}


def _runs(example: Path) -> bool:
    return example.name not in NIGHTLY or os.environ.get("TYLERTOO_DOCS_NIGHTLY") == "1"


def _step_id(param: tuple[Path, Path]) -> str:
    example, step = param
    return f"{example.name}/{step.name}"


def test_examples_exist() -> None:
    """Both tutorials ship, and each has steps to run."""
    assert {p.name for p in EXAMPLES} >= {"madagascar-boundaries", "brazil-fields"}
    for example in EXAMPLES:
        assert (example / "README.md").is_file(), f"{example.name} has no README"
        assert example_steps(example), f"{example.name} has no steps"


@pytest.mark.parametrize("param", STEPS, ids=_step_id)
def test_tutorial_shows_step_verbatim(param: tuple[Path, Path]) -> None:
    """The prose cannot drift from the code CI runs."""
    example, step = param
    tutorial = rendered_source(example)
    assert fence_for(step) in tutorial, (
        f"The rendered {example.name} tutorial does not show {step.name} verbatim"
    )


@pytest.fixture(scope="module")
def step_outputs(
    tmp_path_factory: pytest.TempPathFactory,
    madagascar: Path,
    doc_env: dict[str, str],
) -> dict[Path, str]:
    """Run every example's steps in order; map each step to its output."""
    outputs: dict[Path, str] = {}
    for example in filter(_runs, EXAMPLES):
        workdir = tmp_path_factory.mktemp(example.name)
        stage_input(madagascar, workdir)
        for step in example_steps(example):
            runner = "bash" if step.suffix == ".sh" else sys.executable
            proc = subprocess.run(
                [runner, str(step)],
                cwd=workdir,
                env=doc_env,
                stdout=subprocess.PIPE,
                stderr=subprocess.STDOUT,
                text=True,
                check=False,
            )
            assert proc.returncode == 0, (
                f"{example.name}/{step.name} exited {proc.returncode}:\n{proc.stdout}"
            )
            outputs[step] = proc.stdout
    return outputs


@pytest.mark.parametrize("param", STEPS, ids=_step_id)
def test_step_output_matches_tutorial(
    param: tuple[Path, Path], step_outputs: dict[Path, str]
) -> None:
    """The output a tutorial shows is the output the step prints."""
    example, step = param
    if not _runs(example):
        pytest.skip(f"{example.name} runs nightly; set TYLERTOO_DOCS_NIGHTLY=1")
    tutorial = (example / "README.md").read_text(encoding="utf-8")
    shown = expected_output(tutorial, step)
    if shown is None:
        pytest.skip(f"{step.name} shows no output block")
    printed = step_outputs[step]
    if example.name in NIGHTLY:
        # A country's tile sizes move with any change to the encoder or valve.
        shown, printed = without_bytes(shown), without_bytes(printed)
    missing = missing_lines(shown, printed)
    assert not missing, (
        f"{example.name}/README.md shows output that {step.name} did not "
        f"print:\n" + "\n".join(missing) + f"\n\nActual output:\n{step_outputs[step]}"
    )


def test_brazil_shards_make_the_archive_one_build_makes(
    step_outputs: dict[Path, str],
) -> None:
    """The sharded archive has the single archive's tiles and sizes at every zoom."""
    example = EXAMPLES_DIR / "brazil-fields"
    if not _runs(example):
        pytest.skip("brazil-fields runs nightly; set TYLERTOO_DOCS_NIGHTLY=1")
    single, sharded = (
        zoom_table(step_outputs[step]) for step in example_steps(example)
    )
    assert [row.split()[0] for row in single] == [str(z) for z in range(15)]
    assert sharded == single
