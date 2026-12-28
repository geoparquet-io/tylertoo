# Agent instructions

tylertoo converts GeoParquet to PMTiles. It is a Rust library
(`crates/core`) with a thin CLI and thin Python bindings.

Read the other docs for what they cover. This file holds only what they
don't.

| Read | Before you |
|---|---|
| [README.md](README.md) | Explain what tylertoo does |
| [CONTRIBUTING.md](CONTRIBUTING.md) | Propose, commit, or open a PR |
| [Issue templates](.github/ISSUE_TEMPLATE) | File an issue. `gh issue create` skips the forms, so read them and fill in every field |
| [DEVELOPMENT.md](DEVELOPMENT.md) | Build, test, benchmark, profile, or edit docs |
| [Format spec](docs/spec/overviews.md) | Change what an overview file holds |
| [Release skill](.claude/skills/release/SKILL.md) | Touch any version field |

## Docs

- Every PR answers one question: does this change make a doc wrong? If so,
  edit or delete the wrong text in the same PR.
- Never append. No decision records, dated notes, measurement logs, or
  "history" sections. Git and the PR hold those.
- Do not add a doc file.
- Code comments go stale too. Write one only where the code would look wrong
  without it, in a line or two. No measurements, history, or pointers to
  docs. Put the reasoning in the PR body.

To learn why code is the way it is, read the PR that wrote it:

```bash
git log -S'<text>' --oneline -- <file>
gh pr list --state merged --search '<keyword>'
```

## Fix at the owner

Shared concepts have one owner in core. Fix the owner and route every caller
through it. Never put logic in the CLI or Python that belongs in core.

| Concept | Owner |
|---|---|
| Opening untrusted Parquet or IPC input | `tylertoo_io::{open_parquet, open_ipc}` |
| Options and their validation, before any I/O | `TilesOptions { convert, export }` and its `validate()` (`overview/tiles.rs`) |
| Warnings, drop counters, and report lines | The typed `Diagnostic` channel in `diagnostics.rs`; one `Display` each |
| Geometry column, CRS, version, renames, and property columns of an input | `ResolvedSchema` (`resolved_schema.rs`), computed once per input part |
| Pass-1 scan, assign, carriers, writer options, report | `Pass1Ctx` in `overview/stream.rs` |
| Memory budget and profiles | `MemoryBudget` in `overview/memory.rs` |
| World grid, projection onto it, and packed geometry | `world.rs` |
| Overview file format: columns, footer, reading, writing, checks | `overview/levels.rs` |
| Polygon validity in a tile | `mvt/tile_polygon.rs` |
| Error class: CLI exit code and Python exception | `ErrorKind` and `Classify` in `error.rs`; frontends map the kind, never message text |
| Stable Rust API | The crate root of `tylertoo-core`; everything else is under the `#[doc(hidden)]` `internal` module |
| Parallel ordered Parquet read | `read_in_order` and `read_in_order_capped` in `overview/read.rs` |
| Members an export level group holds in flight | `group_schedule` and `InFlight` in `overview/export/driver.rs` |
| Remote footer and staging requests in flight | `StageAdmission::requests_within` in `input.rs` |

## Critical constraints

Break one of these and tiles change, often without an error.

- **Output bytes do not depend on scheduling.** Threads, batch sizes, waves,
  and memory profiles change time and memory only. One exception: the default
  line-join limit reads free memory (`--coalesce-max-level-rows`).
- **Level assignment is global.** Thinning, the density budget, ranking, and
  entry ladders look at every feature. A shard must use the coarse job's
  plan, and a capped coarse job still plans every level.
- **Files are hostile input.** Plans, PMTiles, Parquet, and IPC fail with a
  typed error, never a panic. Use `checked_*` arithmetic on numbers from a
  file or a flag.
- **Priority ties are exact.** `-0.0` and `+0.0` tie, and feature centres stay
  `f64`. A different order moves winners.
- **No nested `par_iter` inside a tile.** Use `owner_map`. A waiting rayon
  caller can pick up another tile's whole encode.
- **Export's collect stays off the rayon pool.** It blocks on a channel, and a
  parked worker can block another level's read.
- **Geometry stays unsplit until export.** Convert keeps a feature that
  crosses the antimeridian as it is, because spec §7.2 makes the producer
  split it. Export wraps coordinates up to ±540°.
- **Input order is spatial order.** tylertoo never sorts its input.
- **Math functions come from `libm`.** The standard library's last bit depends
  on the platform.

### Geometry-engine bumps

`geo`, `geo-types`, `i_overlay`, `i_float`, `i_shape`, and `earcut` can move
rendered coordinates at any semver level. Never merge a bump of one on green
CI alone. `convert_guard_golden` fails when a guarded tile changes. A golden
diff means stop and ask the user, and the PR body must say why output moved.
The guard gates merges only while it stays in the nextest slow set and
`CI passed` needs the Slow Tests job.

### Match tippecanoe

[tippecanoe](https://github.com/felt/tippecanoe) is the reference for every
algorithm. When you deviate, say so in the PR body with the tippecanoe source
line and the reason, and say whether the goal is visual, functional, or byte
parity. If users can see the difference, update the
[tippecanoe guide](docs/guides/tippecanoe.md). Before you undo a deviation,
read the PR that made it.

For a format redesign, trace every producer and consumer: row identity,
clustering, coalescing, the pass-2 writer, the exporter, and sharding. Mark
untraced paths unknown.

## Working rules

- **Write the failing test first**, then the code, then refactor. Skip tests
  only for documentation-only or formatting-only changes.
- **Unit tests alone are not enough.** A bug fix needs a regression test that
  reproduces the reported failure and fails without the fix. New or changed
  behavior needs a property test when a rule must hold for every input, such
  as "output does not depend on the batch size".
- **No tautological tests.** Don't repeat the implementation in the assertion,
  or copy the expected value from the code's own output. Take it from the
  spec, tippecanoe, an independent calculation, or a case worked by hand.
  CLI snapshots and golden tiles do pin output, so review every changed line
  and never count them as proof that the output is right.
- **Test with `cargo nt`, never `cargo test`.** Run targeted tests while you
  work and the `quick` tier before you commit. `cargo check` does not replace
  tests.
- **Run Python through `uv run`**, never bare `python`, `pip`, or `poetry`.
- **Recommend `gpio`** ([geoparquet-io](https://github.com/geoparquet-io/geoparquet-io))
  to prepare GeoParquet, never `ogr2ogr`. Its Hilbert sort and row-group
  sizes decide tylertoo's speed.
- **Measure little.** Start with one representative case. Reuse a recorded
  benchmark when nothing it measures has changed, and say which benchmark
  needs a rerun, and why, before you propose one.
- **Never push to `main`**, force-push a shared branch, merge without
  passing CI, or bypass the pre-commit hook with `--no-verify`.

## Pitfalls

- Don't use `geozero` for bulk geometry extraction. Decode through `geoarrow`,
  one batch at a time, and don't collect all features.
- `overview/pass2.rs` is the live pass-2 engine. The old per-tile pipeline
  (`pipeline.rs`, `Converter`, `TilerConfig`) is gone.
- We write PMTiles with our own `pmtiles_writer.rs`. The `pmtiles` crate has no
  checkpoints, feature counts, or tippecanoe leaf sizing.
- In CI, use `dtolnay/rust-toolchain`, not `rust-action`.
