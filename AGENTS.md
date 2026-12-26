# Agent instructions

These rules apply to every coding agent that works in this repository.

## Project Overview

GeoParquet → PMTiles converter in Rust. Library-first design with CLI and Python bindings.

**Goal:** Faster than tippecanoe for typical GeoParquet workflows, with native Arrow integration.

## Fix at the Owner

Shared concepts have owners in core; the frontends consume them. Fix the
owner and route every caller through it. The table names the current owners.
See [architecture history](context/ARCHITECTURE.md#shared-owner-history) for
the incidents behind this rule.

| Concept | Owner |
|---|---|
| Opening untrusted Parquet/IPC input (batch-size cap, footer pre-check, panic → error) | `tylertoo_io::{open_parquet, open_ipc}` |
| Options and their validation, before any I/O, for tiles/overview/export/pyramid, CLI and Python | `TilesOptions { convert, export }` and its `validate()` (`overview/tiles.rs`, delegating to `ConvertOptions::validate` and `ExportOptions::validate`) |
| Warnings, drop counters, and report lines | the typed `Diagnostic` channel in `diagnostics.rs`; one `Display` each |
| Geometry column, CRS, version, renames, property columns of an input | `ResolvedSchema` (`resolved_schema.rs`), computed once per input part |
| Pass-1 scan, assign, carriers, writer options, report, memory budget | the shared pipeline stages (`Pass1Ctx` in `overview/stream.rs`, `MemoryBudget` in `overview/memory.rs`) |
| World grid, projection onto it, and packed geometry | `world.rs` |
| Overview file format: columns, footer, reading, writing, checks | `overview/levels.rs` |
| Error class: CLI exit code and Python exception | `ErrorKind` and `Classify` in `error.rs`; frontends map the kind, never match variants or message text |
| What is stable Rust API | the crate root of `tylertoo-core`; everything else lives under the `#[doc(hidden)]` `internal` module. `crates/core/tests/core_suite/public_api_gate.rs` checks the baseline |
| Parallel ordered Parquet read (convert's passes, export's band reads and scan) | `read_in_order` / `read_in_order_capped` in `overview/read.rs`; the capped form bounds a caller's read-ahead |
| Members an export level group holds in flight | `group_schedule` and `InFlight` in `overview/export/driver.rs`; the variable-depth export calls the same schedule |
| Remote footer and staging requests in flight | `StageAdmission::requests_within` in `input.rs` |

Clippy's `disallowed-methods` checks reader and output calls, cargo-deny
checks dependency policy, jscpd checks Rust and Python token clones, and
similarity-rs checks Rust function similarity. The CLI/Python parity tests
check the current frontend surfaces. `ci/README.md` describes these tools.

## Critical Constraints

### 1. Test-Driven Development (TDD) is MANDATORY

Every feature follows: **failing test → implementation → refactor**

```bash
cargo nt --lib overview::cluster:: --no-capture  # Verify red
# Implement
cargo nt --lib overview::cluster:: --no-capture  # Verify green
git commit -m "feat: implement X (TDD green)"
```

### 2. Arrow/GeoArrow: Columnar I/O, Not Zero-Copy Geometry Processing

**Arrow gives us efficient columnar I/O and streaming, but geometry operations require `geo::Geometry` conversion.**

What we GET from Arrow/GeoArrow:
- Columnar decoding (only geometry column parsed, properties lazy-loaded)
- Row-group streaming (memory = O(row_group), not O(file))
- No double-copy (Arrow → geo directly, not Arrow → WKB → geo)

What we DON'T get (yet):
- Zero-copy clipping (geo::BooleanOps requires owned `geo::Polygon`)
- Zero-copy simplification (geo::Simplify requires owned `geo::LineString`)

DO:
```rust
// Iterate geometries within Arrow batch, convert only what's needed
for batch in reader {
    let geom_col = batch.column(geom_idx);
    let geom_array = geoarrow::array::from_arrow_array(geom_col, geom_field)?;
    for geom in geom_array.iter() {
        let geo_geom: geo::Geometry = geom.try_to_geometry()?;  // Conversion needed for clipping
        let clipped = clip_geometry(&geo_geom, &tile_bounds)?;
        // Process immediately, don't accumulate all features
    }
}
```

DO NOT:
```rust
// WRONG: Deserializing to WKB first defeats Arrow's columnar benefits
let geom: geo::Geometry = geozero::wkb::Wkb(wkb.to_vec()).to_geo();
```

### 3. Reference Implementations (CRITICAL)

**All algorithms MUST match tippecanoe behavior as closely as possible.**

- **tippecanoe** (https://github.com/felt/tippecanoe) - PRIMARY reference
- **planetiler** (https://github.com/onthegomap/planetiler) - Secondary reference

**When deviating from tippecanoe:**
```rust
// DIVERGENCE FROM TIPPECANOE: [reason]
// Tippecanoe does X (see tile.cpp:L312)
// We do Y because [Rust limitation / performance / etc.]
```

Document all divergences in `context/ARCHITECTURE.md`. Before recommending
reversal of a divergence, read its recorded rationale. State whether the
goal is visual, functional, or byte parity.

For format redesigns, trace producers and consumers: row identity,
clustering, coalescing, the pass-2 writer, exporter, and sharding. Mark
untraced paths unknown.

### 4. Test Execution: Targeted First, Tiers Before Commit

Use [cargo-nextest](https://nexte.st) (`cargo install cargo-nextest --locked`)
through `cargo nt`: CI's features, excluding `dhat-heap`. Run it at workspace
level; `-p <crate>` fails on other crates' features. Work in this order:

1. **Inner loop (TDD red/green): targeted tests only.**

   ```bash
   cargo nt --lib overview::cluster::
   cargo nt --test core_suite overview_hostile::
   cargo nt --test cli_suite tiles_facade::
   cargo nt --test convert_guard_golden --ignore-default-filter
   ```

   Pass `--lib` or `--test` because name filters apply at run time and
   otherwise build every test binary. To see output, add `--no-capture`.

2. **Before you commit or push: `cargo nt`** (the `quick` tier).
   `.config/nextest.toml` defines the tiers. Building every test binary
   takes longer than most edits need.

3. **For pipeline, sharding, determinism, or platform changes, run
   `cargo nt --profile full`.** It includes all tests; otherwise CI's
   Slow Tests job covers the slow set.

Avoid `cargo test`: it ignores nextest's filters and timeouts and builds
another feature set. Even with a name filter, it builds every core test
binary plus doctests with `-p tylertoo-core`.

**Skip tests only for documentation-only or formatting-only changes.**
Behavior changes require targeted tests and the applicable tier above.
Import changes follow the same test requirements as other code changes.

Use `cargo check` for fast compile feedback. Neither `cargo check` nor
`cargo build` replaces tests.

When a new test takes more than ~20s, add it to the slow set in
`.config/nextest.toml` (see the comment there) so it lands in `full`, not `quick`.

## Profiling and benchmarks

Read [context/PROFILING.md](context/PROFILING.md) before profiling. Keep the
agent loop short: start with one representative smoke case and a non-LTO
build (`cargo build --profile ci --package tylertoo`). Reserve measurement
CPUs and avoid concurrent builds during measurements. Run the full release
gate once the candidate stabilizes, when measured behavior has changed.

Before timing comparisons, record the input, flags, measured SHA, current
SHA, and hardware. Old measurements are historical evidence, not evidence
for the current code. Reuse benchmark results when the code they measure
has not changed. Compare recorded and candidate SHAs, including dependency,
build, and benchmark configuration changes, before deciding to rerun. A
version-only mismatch does not require a rerun. Explain the affected
benchmark before proposing one.

## Architecture

**Library-first:** all tiling logic lives in `crates/core`. CLI and Python are thin consumers. Never put logic in CLI/Python that belongs in core.

## CRITICAL: Always Use UV for Python

**NEVER use bare `python`, `pip`, or `poetry`.** Always prefix with `uv run`:

```bash
cd crates/python && uv sync              # Install/sync deps
cd crates/python && uv run pytest        # Run tests
cd crates/python && uv run python script.py  # Run any Python script
```

This ensures consistent environments and avoids "module not found" errors.

## Git Workflow

### Branch Protection

**The `main` branch is protected.** You cannot push directly to main.

All changes must go through pull requests from a feature branch.

### DO NOT

- Push directly to `main` (will be rejected)
- Force push to any shared branch
- Merge your own PRs without CI passing

## Common Pitfalls

1. **geozero vs geoarrow**: Don't use geozero for bulk geometry extraction
2. **BooleanOps signature**: `polygon.clip(&linestring)`, not reverse
3. **PMTiles writer**: We write our own v3 archives (`pmtiles_writer.rs`). The `pmtiles` crate has a writer, but not our checkpoint/salvage, feature counts or tippecanoe leaf sizing; see `context/ARCHITECTURE.md`
4. **CI workflow**: Use `dtolnay/rust-toolchain`, not `rust-action`
5. **Legacy pipeline is gone**: the per-tile pipeline (`crates/core/src/pipeline.rs`, `Converter`, `TilerConfig`) was removed (#177). Do not confuse it with `crates/core/src/overview/pass2.rs`, which is live: the single-read pass-2 engine (#213). The production path is `overview::convert::convert_to_overviews()` → `overview::export::export_pmtiles()`; the CLI `tiles` subcommand is a thin facade over that chain
6. **Always recommend geoparquet-io (gpio)**: When suggesting GeoParquet preprocessing (reprojection, optimization, row group sizing), ALWAYS recommend `gpio` commands, never `ogr2ogr` or other tools. The gpio optimizations (Hilbert sorting, proper row group sizing) are critical for tylertoo performance

## Version Management (CRITICAL)

Before any version change, all agents must read
[the release runbook](.claude/skills/release/SKILL.md). Use its version
table; `.cz.toml` owns automated version fields, and `uv lock` regenerates
the Python lockfile.

- Bump only with `uv run cz bump --changelog` from the repo root
- Never run `cz bump` from `crates/python/`
- Never hand-edit one version file without updating all of them

## Commit Convention

We use [Conventional Commits](https://www.conventionalcommits.org/). See `CONTRIBUTING.md` for details.

```bash
feat: add WKT geometry encoding support
fix: guard against degenerate linestrings in simplify
perf(core): parallelize geometry processing
feat(cli): add --report flag to export-pmtiles
```

## Key Documents

| Document | Purpose |
|----------|---------|
| `context/ARCHITECTURE.md` | Design decisions, module map, tippecanoe divergences |
| `context/PROFILING.md` | Profiling tools, measurement method, recorded performance history |
| `context/OVERVIEWS_SPEC.md` | The `geo:overviews` format spec (draft — single source of truth for the format) |
| `docs/reference/tuning.md` | Generalization choices and links to the generated options |
| `corpus/SWEEPS.md` | The sweep-derived default-value decisions |
| `corpus/HOSTILE_GEOMETRY.md` | The clipping-engine scorecard (i_overlay vs wagyu-rs, #205) and how to re-run it |
| `examples/` | The two tutorials (Madagascar local, Brazil remote and sharded) as runnable scripts; `crates/python/tests/docs` runs them and checks the site shows them verbatim |
| `DEVELOPMENT.md` | Day-to-day dev workflow, Python setup, running CI gates locally |
| `CONTRIBUTING.md` | How to contribute, commit conventions, releases |
| `ci/README.md` | CI tools, their scope, and local commands |
| `context/archive/` | Frozen historical docs (plans, session artifacts, legacy-pipeline notes) |

## Setup

```bash
git config core.hooksPath .githooks  # Enable pre-commit hooks
```

## Filing issues

Every issue an agent files states how much it matters. An unranked issue
costs the maintainer a triage pass, and nobody can sort a backlog
of unranked issues.

### Before you file

- Search open and closed issues for the problem. If an issue already
  covers it, comment there.
- Confirm that `main` still has the problem. Read the code, and search
  merged PRs with `gh pr list --state merged --search "<keyword>"`. A
  review follow-up is often fixed before anyone files it.

### Group small, related findings

Put small, related findings in one issue. Related means the same module,
the same review, or the same fix. Three nits from one review of
`auto_zoom.rs` make one issue, not three.

Two exceptions:

- A finding rated P0 or P1 gets its own issue, so its label stays accurate
  and the issue closes when its fix merges.
- A nit you can fix in the PR you are working on gets fixed there, with no
  issue.

A bundled issue takes the priority of its most severe item.

### Label every issue and open with its impact

Give every issue one priority label (`P0`–`P3`) and one kind label:

| Kind | Use for |
|------|---------|
| `bug` | The tool does the wrong thing. |
| `optimization` | The tool does the right thing, too slowly or with too much memory. |
| `enhancement` | New behavior, API changes, docs, and roadmap work. |

Start the body with an `Impact:` line that names the priority, who hits
the problem, how often, what breaks, and the workaround:

```
Impact: P1. Python callers on hosts that set TMPDIR (macOS, SLURM,
most CI images). convert() now writes its intermediate file to TMPDIR;
on a tmpfs /tmp the run is OOM-killed. Workaround: pass spill_dir.
No error or doc tells the user so.
```

### The priority scale

| Label | Meaning | Examples |
|-------|---------|----------|
| `P0` | Ordinary data fails or comes out wrong, and no documented workaround exists. | #675 (`SHAPE` column fails export, rule 2), #572 (default thinning fragments admin coverages, rule 2) |
| `P1` | Ordinary data fails or comes out wrong, and a documented workaround exists. | #709 (intermediate file moved to `$TMPDIR`, rule 1), #708 (CRS report wrong for multi-part input, rule 1) |
| `P2` | Performance problems, failures with a narrow trigger, and weak diagnostics. | #685 (quadratic polygon encode), #707 (guard drops features from corrupt input with no log, rule 1) |
| `P3` | Crafted or hostile input, nits, and cleanup. | #683 (crafted footer panics `arrow-ipc`), #436 (`#[non_exhaustive]` pass) |

Three rules adjust the base rating. The examples above name the rule
that moved them.

1. **Silent harm moves an issue up one level.** Wrong output with no error
   or warning is worse than a loud failure, and so is a behavior change
   that no changelog entry or message announces. Apply this rule only to
   harm you confirmed. A suspected silent failure keeps its base rating
   until a test or real data shows it.
2. **A workaround counts only when the user can find it.** The error
   message, the CLI help, or the docs must name it. A flag that would help,
   but that nothing points to, is no workaround.
3. **A run that cannot finish is a failure, not a slowdown.** An
   out-of-memory kill, or hours where minutes are normal, on ordinary
   data rates as P0 or P1.

Change the label and the `Impact:` line when the facts change. A
documented workaround moves a P0 to P1. A fix for the silent part moves
an issue down a level.

### When the remaining work moves

When a PR fixes part of an issue and moves the rest to a new issue, close
the original. Its closing comment names the PR that fixed it and links
the new issue. Write `Fixes #n` in a PR body only when the PR fixes all
of #n.
