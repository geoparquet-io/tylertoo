# Contributing to tylertoo

Contributors agree to follow the
[Code of Conduct](https://github.com/geoparquet-io/tylertoo/blob/main/CODE_OF_CONDUCT.md).
Report security issues privately through
[SECURITY.md](https://github.com/geoparquet-io/tylertoo/blob/main/SECURITY.md).

[DEVELOPMENT.md](https://github.com/geoparquet-io/tylertoo/blob/main/DEVELOPMENT.md)
covers setup, tests, and local CI checks.

## Commit convention

Commit messages follow
[Conventional Commits](https://www.conventionalcommits.org/):

| Type | Use for |
|------|---------|
| `feat` | A new feature (bumps minor) |
| `fix` | A bug fix (bumps patch) |
| `docs` | Documentation only |
| `perf` | A performance improvement |
| `refactor` | A code change that is neither a feature nor a fix |
| `test` | Tests only |
| `chore` | Maintenance |

## Pull request process

1. Branch from `main`. Branch protection rejects direct pushes.
2. Run the checks that cover your change. At minimum, run
   `cargo fmt --all --check`, `cargo clippy`, `cargo shear`, and targeted
   tests, plus the `uv run` suite for Python changes.
   [DEVELOPMENT.md](https://github.com/geoparquet-io/tylertoo/blob/main/DEVELOPMENT.md#ci-checks)
   lists every check with its command.
3. Check the docs. If your change makes one wrong, edit or delete the wrong
   text in the same PR. Never append notes or history.
4. Open the PR with the
   [PR template](https://github.com/geoparquet-io/tylertoo/blob/main/.github/PULL_REQUEST_TEMPLATE.md).
   Say why the change is right, because the PR is the record. Never bypass
   the pre-commit hook with `--no-verify`.

## Docstrings and help text

For public docstrings, CLI help, and `///` docs:

- Open with a one-line summary that ends with a period.
- Describe what each parameter does for the user in at most two sentences.
- Leave out issue numbers, restated defaults, internal crate names, memory
  formulas, and tuning history.
- Give a performance-only knob one sentence and a link to the
  [tuning reference](https://geoparquet-io.github.io/tylertoo/reference/tuning/).
  Put tippecanoe comparisons in the
  [tippecanoe guide](https://geoparquet-io.github.io/tylertoo/guides/tippecanoe/),
  and benchmark numbers on the
  [benchmarks page](https://geoparquet-io.github.io/tylertoo/benchmarks/).
- Keep one short runnable example per function.

## Filing issues

Use the
[issue templates](https://github.com/geoparquet-io/tylertoo/issues/new/choose)
and fill in the Impact and Workaround fields. A maintainer assigns the labels
of an issue you report. Maintainers and agents label their own.

### Before you file

- Search open and closed issues. If one covers the problem, comment there.
- Confirm that `main` still has the problem. Read the code, and search merged
  PRs with `gh pr list --state merged --search "<keyword>"`.
- Put small findings from the same module, review, or fix in one issue, with
  the priority of the worst. A `P0` or `P1` gets its own issue.
- Fix a nit in the PR you are working on instead of filing it.

### Labels and the impact line

Give every issue one priority label and one kind label:

- `bug`: the tool does the wrong thing.
- `optimization`: the tool is right, but too slow or too large in memory.
- `enhancement`: new behavior, API changes, docs, and roadmap work.

Start the body with an `Impact:` line: the priority, who hits the problem, how
often, what breaks, and the workaround.

```text
Impact: P1. Python callers on hosts that set TMPDIR.
convert() writes its intermediate file to TMPDIR; on a
tmpfs /tmp the run is OOM-killed. Workaround: pass
spill_dir. No error or doc tells the user so.
```

### Priority scale

| Label | Meaning |
|-------|---------|
| `P0` | Ordinary data fails or comes out wrong, with no documented workaround |
| `P1` | Ordinary data fails or comes out wrong, with a documented workaround |
| `P2` | Performance problems, failures with a narrow trigger, weak diagnostics |
| `P3` | Crafted or hostile input, nits, and cleanup |

Three rules adjust the rating:

1. **Silent harm moves an issue up one level.** Wrong output with no error is
   worse than a loud failure. Apply this only to harm you confirmed.
2. **A workaround counts only when the user can find it** in the error
   message, the CLI help, or the docs.
3. **A run that can't finish is a failure, not a slowdown.** An out-of-memory
   kill on ordinary data rates `P0` or `P1`.

Change the label and the `Impact:` line when the facts change.

When a PR fixes part of an issue and moves the rest to a new one, close the
original with a comment that links both. Write `Fixes #n` in a PR body only
when the PR fixes all of #n.

## Releasing (maintainers)

The
[release skill](https://github.com/geoparquet-io/tylertoo/blob/main/.claude/skills/release/SKILL.md)
is the release runbook, for people and agents. Never edit a version field by
hand.
