"""Markdown helpers for the documentation tests.

Parses fenced code blocks out of the site's Markdown and compares the
expected-output blocks a tutorial shows against what a command printed.
"""

from __future__ import annotations

import re
import shutil
from dataclasses import dataclass
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[4]
EXAMPLES_DIR = REPO_ROOT / "examples"
MADAGASCAR = "fieldmaps-madagascar-adm4-hilbert.parquet"

# Pages written from source by the reference generators; they hold usage
# strings, not runnable examples.
GENERATED_PAGES = frozenset(
    {
        REPO_ROOT / "docs" / "reference" / "cli.md",
        REPO_ROOT / "docs" / "reference" / "python.md",
    }
)

NOTEST = "# notest"

_FENCE = re.compile(
    r"^(?P<indent>[ \t]*)(?P<fence>`{3,})(?P<info>[^`\n]*)\n"
    r"(?P<body>.*?)^(?P=indent)(?P=fence)[ \t]*$",
    re.MULTILINE | re.DOTALL,
)
_ANSI = re.compile(r"\x1b\[[0-9;]*m")
# Wall-clock durations ("in 0.46s", "12ms") vary run to run; everything
# else tylertoo prints for a fixed input is deterministic.
_DURATION = re.compile(r"\b\d+(?:\.\d+)?(?:ms|s)\b")


@dataclass(frozen=True)
class Block:
    """One fenced code block."""

    lang: str
    body: str


def fenced_blocks(markdown: str) -> list[Block]:
    """Return every fenced code block in document order."""
    blocks = []
    for m in _FENCE.finditer(markdown):
        indent = m.group("indent")
        lines = m.group("body").splitlines()
        body = "\n".join(line.removeprefix(indent) for line in lines)
        lang = m.group("info").strip().split(" ")[0]
        blocks.append(Block(lang=lang, body=body))
    return blocks


def site_pages() -> list[Path]:
    """Hand-written Markdown that the docs site renders or includes."""
    pages = [REPO_ROOT / "README.md"]
    pages += sorted((REPO_ROOT / "docs").rglob("*.md"))
    pages += sorted(EXAMPLES_DIR.glob("*/README.md"))
    return [p for p in pages if p.resolve() not in GENERATED_PAGES]


def example_steps(example: Path) -> list[Path]:
    """The numbered step scripts of one example, in run order."""
    return sorted(p for p in example.glob("0*") if p.suffix in {".sh", ".py"})


def fence_for(source: Path) -> str:
    """The exact fence a tutorial must contain to show `source` verbatim."""
    lang = {".sh": "bash", ".py": "python"}[source.suffix]
    text = source.read_text(encoding="utf-8").rstrip("\n")
    return f"```{lang}\n{text}\n```"


def rendered_source(example: Path) -> str:
    """Expand the example's README includes in its tutorial or guide page."""
    readme = example / "README.md"
    relative = readme.relative_to(REPO_ROOT).as_posix()
    include = re.compile(
        rf'^[ \t]*--8<-- "{re.escape(relative)}(?::(?P<section>[^"\n]+))?"[ \t]*$',
        re.MULTILINE,
    )
    pages = [
        page.read_text(encoding="utf-8")
        for section in ("tutorials", "guides")
        for page in sorted((REPO_ROOT / "docs" / section).glob("*.md"))
    ]
    matching = [page for page in pages if include.search(page)]
    if len(matching) != 1:
        raise ValueError(f"Expected one tutorial or guide page including {relative}")
    source = readme.read_text(encoding="utf-8")

    def expand(match: re.Match[str]) -> str:
        section = match.group("section")
        if section is None:
            return source
        snippet = re.search(
            rf"<!-- --8<-- \[start:{re.escape(section)}\] -->\n?"
            rf"(?P<body>.*?)<!-- --8<-- \[end:{re.escape(section)}\] -->",
            source,
            re.DOTALL,
        )
        if snippet is None:
            raise ValueError(f"Missing snippet section {section!r} in {relative}")
        return snippet.group("body")

    return include.sub(expand, matching[0])


def expected_output(tutorial: str, source: Path) -> str | None:
    """The `text` block shown right after `source`'s fence, if any."""
    blocks = fenced_blocks(tutorial)
    text = source.read_text(encoding="utf-8").rstrip("\n")
    for i, block in enumerate(blocks):
        if block.body == text and i + 1 < len(blocks):
            nxt = blocks[i + 1]
            return nxt.body if nxt.lang == "text" else None
    return None


def normalize(text: str) -> str:
    """Strip colour codes and durations, and trailing spaces per line."""
    text = _DURATION.sub("<t>", _ANSI.sub("", text))
    return "\n".join(line.rstrip() for line in text.splitlines())


def missing_lines(expected: str, actual: str) -> list[str]:
    """Lines of `expected` that `actual` does not contain.

    A tutorial may show a subset of the output; `...` marks the elisions.
    """
    haystack = normalize(actual)
    missing = []
    for line in normalize(expected).splitlines():
        needle = line.strip()
        if needle and needle != "..." and needle not in haystack:
            missing.append(line)
    return missing


# A row of the `stats` table: zoom, tiles, then five byte columns.
_ZOOM_ROW = re.compile(r"^ *(\d+) +([\d,]+)((?: +[\d,]+){5})$", re.MULTILINE)
# Lines whose numbers come from encoded bytes.
_BYTE_LINE = re.compile(r"^.*(?:\bGiB\b|drawn on a coarser grid).*\n?", re.MULTILINE)


def without_bytes(text: str) -> str:
    """`text` with zooms and counts, but nothing that an encoder change moves."""
    rows = _ZOOM_ROW.sub(r"z\1: \2 tiles", normalize(text))
    return _BYTE_LINE.sub("", rows)


def zoom_table(text: str) -> list[str]:
    """Every row of the `stats` table in `text`, byte columns included."""
    return [
        " ".join(row.group().split()) for row in _ZOOM_ROW.finditer(normalize(text))
    ]


def stage_input(madagascar: Path, workdir: Path) -> None:
    """Put the input where a reader's `curl -LO` would have left it."""
    shutil.copyfile(madagascar, workdir / MADAGASCAR)
    shutil.copyfile(
        REPO_ROOT / "tests/fixtures/realdata/open-buildings.parquet",
        workdir / "open-buildings.parquet",
    )
