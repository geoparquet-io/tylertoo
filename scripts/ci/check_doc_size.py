#!/usr/bin/env python3
"""Fail when a maintainer doc is over its size limit.

    scripts/ci/check_doc_size.py

These docs are edited in place, never appended to. At the limit, cut text.
The byte limit stops long table rows from getting around the line limit.
"""

import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
MAX_LINES = {"AGENTS.md": 175, "CONTRIBUTING.md": 175, "DEVELOPMENT.md": 400}
BYTES_PER_LINE = 60


def problems(root: Path = ROOT) -> list[str]:
    errs = []
    for name, max_lines in MAX_LINES.items():
        data = (root / name).read_bytes()
        for size, limit, unit in (
            (len(data.splitlines()), max_lines, "lines"),
            (len(data), max_lines * BYTES_PER_LINE, "bytes"),
        ):
            if size > limit:
                errs.append(
                    f"{name} has {size} {unit}, over its limit of {limit}. Cut text."
                )
    return errs


if __name__ == "__main__":
    errs = problems()
    for err in errs:
        print(f"error: {err}", file=sys.stderr)
    sys.exit(bool(errs))
