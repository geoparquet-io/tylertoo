# Development guide

How to build, test, measure, and document tylertoo. For the contribution
process, see [CONTRIBUTING.md](CONTRIBUTING.md).

## Setup

```bash
# protoc 3 or later, and libpython for the Python crate
brew install protobuf            # macOS
sudo apt-get install \
  protobuf-compiler python3-dev  # Ubuntu or Debian

git config core.hooksPath .githooks
git submodule update --init
cargo install cargo-nextest --locked

# Real-data fixtures; a clone holds only git-lfs pointers
gh release download fixtures-v1 \
  --dir tests/fixtures/realdata/ --clobber
```

[Install Rust](https://rustup.rs) first. Tests that need a missing
fixture skip locally and fail in CI. Run the submodule command again when its
pointer moves.

The pre-commit hook checks only what you staged: Rust formatting and clippy,
prose, versions, and lock files. It also copies `README.md` and
`NOTICE` into the crates.

## How it works

The product is an *overview file*: a GeoParquet file with one row per source
feature and the geometry each row draws at every level. The
[format spec](docs/spec/overviews.md) defines it. PMTiles is an export of that
file, and `tiles` runs both steps.

**Convert** (`overview/convert.rs`):

1. Pass 0 stages a remote input's selected row groups to disk
   (`input.rs`).
2. Pass 1 reads bounding boxes and ranking keys, then assigns features to
   levels (`overview/stream.rs`, `overview/assign.rs`).
3. Pass 2 reads the input again in order, simplifies each row from the finest
   level to the coarsest, and writes it (`overview/pass2.rs`,
   `overview/levels/writer.rs`).

**Export** (`overview/export.rs`, `overview/export/`):

1. Count each level's features per tile, and cut the tiles into waves that
   fit in memory (`scan.rs`, `plan.rs`).
2. Read each wave, and clip its features to their tiles (`collect.rs`,
   `store.rs`).
3. Encode each tile and shrink the ones over the size limit (`encode.rs`,
   `valve.rs`).
4. Write tiles in tile-id order (`driver.rs`, `pmtiles_writer.rs`).

All geometry work is in Web Mercator on one integer grid (`world.rs`).
Polygons clip with Sutherland-Hodgman, and with `i_overlay` where that fails
(`clip.rs`). [HOSTILE_GEOMETRY.md](corpus/HOSTILE_GEOMETRY.md) compares the
engines.

**Sharded builds** (`shard.rs`, `merge.rs`): one coarse job reads the whole
input and writes the plan and the coarse zooms. Each shard uses that plan to
write its own range of tiles, and `merge` joins the archives. `tiles --shards`
runs all of these jobs, and resumes a build that stopped
(`overview/tiles/sharded.rs`).

## Tests

Use `cargo nt`, the alias for
[cargo-nextest](https://nexte.st) with CI's features. Run it at the workspace
root, in this order:

1. While you work, run targeted tests. Pass `--lib` or `--test`, because a
   name filter alone builds every test binary:

   ```bash
   cargo nt --lib overview::cluster::
   cargo nt --test core_suite overview_hostile::
   cargo nt --test cli_suite tiles_facade::
   ```

2. Before you commit, run the `quick` tier: `cargo nt`.
3. For pipeline, sharding, determinism, or platform changes, run
   `cargo nt --profile full`.

Add `--no-capture` to see output, and `--ignore-default-filter` to run a slow
test by name. Avoid `cargo test`: it ignores the tiers and builds another
feature set.

Write property tests with [proptest](https://docs.rs/proptest) in Rust and
[Hypothesis](https://hypothesis.readthedocs.io) in Python. When one finds a
failure, add the shrunk input as a regression test.

Put integration tests in `crates/core/tests/core_suite/` or
`crates/cli/tests/cli_suite/`, with a `mod` line in the suite's `main.rs`. A
test that changes process-global state needs its own file in `tests/`. When a
test takes more than about 20 seconds, add it to the slow set in
`.config/nextest.toml`.

### CLI snapshots

[trycmd](https://docs.rs/trycmd) cases in `crates/cli/tests/cmd/*.md` pin what
the CLI prints. Rewrite them after an intended change, then review every
block, because a wrong capture pins a bug:

```bash
TRYCMD=overwrite cargo test -p tylertoo \
  --test cli_snapshots
git diff crates/cli/tests/cmd
```

Put wildcards back on rewritten lines: `[..]` matches within a line, and `...`
matches lines. A case that writes files needs a `<case>.in/` and a
`<case>.out/` directory.

### Golden tiles

`convert_guard_golden` pins tile digests of a full build. When you change
output on purpose, regenerate them in the same PR and say why in the PR body.
The command rewrites the file and then fails on purpose:

```bash
TYLERTOO_UPDATE_GOLDEN=1 cargo test \
  -p tylertoo-core --test convert_guard_golden
```

Never regenerate them to pass a dependency bump. See
[AGENTS.md](AGENTS.md#geometry-engine-bumps).

## CI checks

Branch protection requires `CI passed`, which covers every job in `ci.yml`,
and `Archive e2e (independent readers)`. A docs-only PR skips the Rust and
Python jobs. macOS runs nightly; to run everything on a branch, use
`gh workflow run ci.yml --ref <branch>`.

`ci.yml` pins each tool's version. When a command here disagrees with it,
`ci.yml` is right.

| Check | Command |
|---|---|
| Format | `cargo fmt --all --check` |
| Lints | `cargo clippy --workspace --all-targets --all-features -- -D warnings` |
| Unused dependencies | `cargo shear` |
| Licenses and advisories | `cargo deny check` and `cargo audit` |
| Token clones | `npx --yes jscpd@4.0.5 --config .jscpd.json` |
| Similar functions | `similarity-rs --threshold 0.938 --min-lines 10 --skip-test --fail-on-duplicates crates/{io,core,cli,python}/src` |
| Doctests | `cargo test --all-features --doc` |
| Gate scripts | The `gate-scripts` job in `ci.yml` |
| Workflows | `uvx zizmor==1.26.1 --min-severity low .github/workflows .github/actions` |

Configuration sits beside each tool: `clippy.toml`, `deny.toml`,
`.jscpd.json`, and `codecov.yml`. `ci/exemptions.toml` lists every exemption
with its reason. To silence a Rust lint, use
`#[expect(..., reason = "#issue: why")]`.

The public API check compares `cargo public-api` with the baselines in
`crates/{core,io}/api/`. When you change the API on purpose, regenerate them
as `crates/core/api/README.md` describes.

### Python

```bash
cd crates/python
uv sync --group dev
uv run ruff check .
uv run ruff format --check .
uv run mypy
uv run ty check python
uv run vulture
uv run python -m mypy.stubtest tylertoo \
  --allowlist stubtest-allowlist.txt
uv run pytest tests/ -v
uv run pytest --doctest-modules python
```

After a Rust edit, the next `uv run` rebuilds the extension. `--no-sync`
skips that. When you change a `#[pyo3(signature = ...)]`, update
`_tylertoo.pyi` and the matching function in `__init__.py`.

### Archives and tippecanoe parity

The e2e job builds archives from the fixtures, checks their structure, and
opens them with two readers that share no code with ours. It also compares
tylertoo with a pinned tippecanoe. Every ratio must stay inside the bands in
`benchmarks/e2e/tippecanoe_tolerances.toml`; a change that moves one updates
the band in the same PR.

```bash
cargo build --release --package tylertoo
python3 benchmarks/overview/ci_guard.py --check

benchmarks/e2e/setup_tippecanoe.sh
uv run benchmarks/e2e/compare_tippecanoe.py
```

After an intended output change, run the guard with `--update` and commit
`ci_baseline.json`. [The e2e README](benchmarks/e2e/README.md) has the method.

Counts miss a moved border. After a change to generalization, the size valve,
or the preset, run `uv run benchmarks/visual/gate.py` too. CI does not.
[Its README](benchmarks/visual/README.md) explains how to read a breach.

### Scheduled jobs

Fuzzing runs nightly ([fuzz/README.md](fuzz/README.md)), and a security audit
runs weekly. A failure opens an issue.

Renovate opens one PR a month with every minor and patch update, and it merges
on green CI. Majors and [geometry-engine
bumps](AGENTS.md#geometry-engine-bumps) wait for a person.

## Benchmarks

`crates/core/benches/benches.toml` lists the Criterion benchmarks and what
each covers.

```bash
cargo bench -p tylertoo-core --bench clipping
```

Two PR labels compare a branch with its base. Later pushes rerun them while
the label stays:

- `codspeed` counts instructions, for CPU changes.
- `benchmark` measures wall time, for threading, I/O, or memory changes. It
  fails when a bench is at least 10% slower at the low end of its confidence
  interval, or 50% for a bench under `[noisy]` in `ci/exemptions.toml`.

To run the wall-time comparison locally:

```bash
scripts/criterion_compare.sh origin/main
mapfile -t globs < <(scripts/bench_list.py noisy)
uv run python scripts/criterion_gate.py --check \
  --criterion-dir target/criterion-compare \
  --baseline base --warn 10 --fail 10 \
  "${globs[@]/#/--noisy=}" --noisy-fail 50
```

`benchmarks/valve_guard.py` runs nightly on the 64-core host. It fails when
wall time, memory, or busy cores regress. `benchmarks/release.sh` reproduces
the [published numbers](docs/benchmarks.md) and takes hours.

Before you compare timings, record the input, flags, both commits, and the
hardware. Don't build anything while you measure.

## Profiling

Start with one representative input. Build with symbols, without waiting for
fat LTO where you don't need it:

```bash
cargo build --profile profiling -p tylertoo
```

| Question | Tool |
|---|---|
| Which phase is slow? | `RUST_LOG=tylertoo_core::overview=debug` |
| Peak memory and total time? | `/usr/bin/time -v` on a release build |
| Phase times, cores, and memory, as JSON? | `TYLERTOO_PROFILE_JSON=<path>` |
| Which tiles hold up the export? | `TYLERTOO_TILE_TRACE=<path>`, then `uv run python -I benchmarks/tile_trace.py <path>` |
| Which functions? | `samply record target/profiling/tylertoo ...` |
| What allocates? | `cargo build --release --features dhat-heap`, then open `dhat-heap.json` in [its viewer](https://nnethercote.github.io/dh_view/dh_view.html) |
| Did the total move? | `hyperfine --warmup 1 --runs 5 '<old>' '<new>'` on release builds |

On Linux, samply and `perf` need `kernel.perf_event_paranoid` at 1 or lower.

How to read the JSON:

- A `tiles` run appends two lines, `convert` and `export`, with the same
  `run_id`.
- `phase_walls` are wall seconds. `stage_secs` add up across threads and
  overlap, so compare `phase_walls` between two versions.
- Size a job from `true_anon_peak_mib`. `peak_rss_mib` samples only between
  phases and can miss a peak.
- `effective_cores` near 1 means the phase is serial. Threads that spin count
  as busy.

What holds memory, and what to change:

| Phase | Grows with | To shrink it |
|---|---|---|
| Pass 1 | Input rows, when assignment needs a table | Shard the build |
| Line joining | Lines and their vertices | `--no-coalesce-lines` |
| Pass 2 | Batches in flight | `--profile bounded` |
| Export | Features in the waves in flight | `--profile bounded` |
| One dense tile | Features in that tile | More thinning, or a higher `--min-zoom` |
| PMTiles directory | Tiles written | Fewer zooms |

## Hotspots

`uv run --script scripts/hotspots.py` ranks functions by complexity times
commits. Split the ones at the top. A complex function that never changes can
stay.

## Docs

| Doc | Holds |
|---|---|
| `README.md` | What tylertoo is. Written by hand; the hook copies it to the crates |
| `CONTRIBUTING.md` | How to propose changes, and the AI policy |
| `DEVELOPMENT.md` | How to build, test, measure, and document |
| `AGENTS.md` | Rules for agents that the other three don't cover |
| `docs/` | The site, for people who use tylertoo |

Edit these in place, and don't add another.

CLI help and public docstrings are docs too. Open with a one-line summary, and
describe what each parameter does for the user in at most two sentences. Leave
out issue numbers, defaults, internals, and tuning history. Link a performance
option to the [tuning reference](docs/reference/tuning.md).

A test runs whatever a page shows. Tutorials are scripts in `examples/*/`, and
their READMEs show each script and its output verbatim. The CLI and Python
reference pages are generated from the help text and docstrings:

```bash
cargo run -p tylertoo --features gen-docs -- \
  gen-reference-docs > docs/reference/cli.md
cargo run -p tylertoo --features gen-docs -- \
  gen-reference-docs tippecanoe \
  > crates/cli/docs/tippecanoe-tables.md
cd crates/python
uv run --no-sync --with docstring-parser==0.18.0 \
  python scripts/gen_reference.py \
  > ../../docs/reference/python.md
```

To test the site, or preview it at <http://localhost:8000/tylertoo/>:

```bash
cargo build --release -p tylertoo
cd crates/python
uv sync --group docs
uv run pytest -m docs tests/docs -v
cd ../..
uv run --project crates/python --only-group docs \
  zensical serve
```

`scripts/lint-prose.sh` checks prose with [Vale](https://vale.sh/docs/install)
3.24 or later and proselint. Run `vale sync` once first. Add a real project
term to `.vale/styles/config/vocabularies/Tylertoo/accept.txt` instead of
turning a rule off.
