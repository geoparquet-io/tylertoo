"""The size limit on the maintainer docs."""

import sys
from pathlib import Path

import pytest

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

import check_doc_size as cds


@pytest.fixture
def repo(tmp_path):
    for name in cds.MAX_LINES:
        (tmp_path / name).write_text("short\n")
    return tmp_path


def test_repo_is_within_limits():
    assert cds.problems() == []


def test_at_the_limit_passes(repo):
    (repo / "AGENTS.md").write_text("x\n" * cds.MAX_LINES["AGENTS.md"])
    assert cds.problems(repo) == []


def test_too_many_lines_fails(repo):
    (repo / "AGENTS.md").write_text("x\n" * (cds.MAX_LINES["AGENTS.md"] + 1))
    (err,) = cds.problems(repo)
    assert "AGENTS.md" in err and "lines" in err


def test_one_huge_line_fails(repo):
    limit = cds.MAX_LINES["DEVELOPMENT.md"] * cds.BYTES_PER_LINE
    (repo / "DEVELOPMENT.md").write_text("x" * (limit + 1))
    (err,) = cds.problems(repo)
    assert "DEVELOPMENT.md" in err and "bytes" in err
