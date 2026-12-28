# tylertoo Architecture

Design decisions and tippecanoe divergences for the **current** system.
Historical material (the removed per-tile pipeline, execution plans,
session triage) lives in [`context/archive/`](https://github.com/geoparquet-io/tylertoo/blob/main/context/archive/README.md).

Related canonical documents:

- **Format**: [`context/OVERVIEWS_SPEC.md`](https://github.com/geoparquet-io/tylertoo/blob/main/context/OVERVIEWS_SPEC.md) — the
  `geo:overviews` draft spec (single source of truth for the file format).
  Published at <https://geoparquet-io.github.io/tylertoo/spec/overviews/>,
  rendered from this same file (#442).
- **Tuning**: [`docs/reference/tuning.md`](https://github.com/geoparquet-io/tylertoo/blob/main/docs/reference/tuning.md) explains
  generalization choices, with links to the generated option reference.
- **Benchmarks**: [`benchmarks/overview/RESULTS.md`](https://github.com/geoparquet-io/tylertoo/blob/139aa99/benchmarks/overview/RESULTS.md) (2026-07-03, before H3; removed in #810, kept in history)
  (storage/access numbers) and
  [archived pipeline performance history](archive/bench/overview-PROFILE.md)
  (performance methodology + history).

## Shared owner history

The ownership audit (#779) found fixes that reached only one implementation
of a shared concept. Of 23 fix PRs to `convert.rs`, 15 also edited
`stream.rs`. The 2 GiB reader fix reached two of four paths
(#577 → #606/#607), and the geometry column had four resolvers
(#518 → #676). The shared-owner refactors landed in #787, followed by the
parallelism owners in #818. `AGENTS.md` lists the current owners.

## Decision Record: Legacy Tiles Pipeline Removed (#177, 2026-07-03)

The legacy per-tile pipeline (`crates/core/src/pipeline.rs`, `Converter`, the streaming
external-sort/bucketed tiler and its quality features) was **removed**. The
overview pipeline (`overview convert` → `export-pmtiles`) supersedes it for
the project's core workflow: it is memory-bounded,
and carries the quality ladder (ranking, density budget, clustering,
coalescing) the tile path never got. See
`context/TILE_SIMPLIFY_POSTMORTEM.md` for why the tile-path quality
work had already been excised.

What survives:

- **The `tiles` CLI subcommand** (and the bare `tylertoo in.parquet
  out.pmtiles` form) as a ~90-line facade: overview convert into a temporary
  GeoParquet file → export-pmtiles to the requested output. One-shot
  "GeoParquet in, PMTiles out" UX is preserved; the legacy tuning flags are
  gone (use `overview` + `export-pmtiles` directly for knobs).
- **The Python `convert()` binding**, re-pointed at the same facade path with
  a deprecation note steering users to `overview()` / `export_pmtiles()`.
- **Shared infrastructure** the overview pipeline builds on (tile math,
  clipping, MVT encoding, the PMTiles v3 writer, GeoArrow batch decoding).

Consequences: #102 (row-group bbox filtering for the tiles pipeline) lost
its remaining scope; the legacy pipeline's architecture notes were moved to
[`context/archive/LEGACY_TILES_ARCHITECTURE.md`](https://github.com/geoparquet-io/tylertoo/blob/main/context/archive/LEGACY_TILES_ARCHITECTURE.md).

## Decision Record: Memory Profiles and the Run Budget (#788, 2026-10-30)

One `MemoryBudget` (`overview/memory.rs`) per operation probes memory once
(MemAvailable, `TYLERTOO_AUTO_MEM_LIMIT_BYTES`, or the cgroup limit) and sets
one allowance: 60% of the probed figure less hard reservations (such as the
rows waiting in the overview writer). Every
elastic phase asks `MemoryBudget::fit(profile, phase, price, want, floor)`
for units of a price, and each grant is
charged, so a phase sized later sees only what earlier ones left. Before
this, the read-ahead, the compute window and the encodes each took their own
slice of the same allowance and nothing summed them (#716). In convert the
elastic phases are the read-ahead, the pass-2 compute window and the row-group
encodes. Convert holds no output beyond the rows waiting for their row group,
so it has nothing to spill. Export has the one choice between RAM and disk:
the store of a level that takes several waves (`level_read_backing`).

"Once per operation", not once per process. A `tiles` run probes four
times, through three probes in `memory_limit.rs`, each for a reason:

- **convert:** `MemoryBudget::probe()` in `preflight()`, uncached, before
  pass 1 reads anything;
- **export:** `export_budget()`, from `available_memory_bytes()`. That
  figure is cached process-wide on its first call, which export makes
  before its work starts; convert never reads it, so in a `tiles` run it is
  the cgroup's headroom after the convert returned (#485). The widths of
  export's waves have used it since #303. On Linux that first call first
  returns the allocator's freed pages to the OS (`release_retained_memory`):
  one `mi_collect(true)` on the calling thread, which frees that thread's
  heap and purges the shared arenas' purgeable pages, and glibc's
  `malloc_trim`. Pages still owned by a live pool worker's heap can stay.
  mimalloc purges freed pages only after a delay, 1 s under `speed` and
  100 ms under `auto` (#922): on Mato Grosso under a 24 GiB cgroup the probe otherwise
  counted 1-1.8 GiB the convert had just freed, and the z13 level store
  spilled 2 GiB in 5 of 10 runs. The release costs every run ~50 ms, as the
  export re-faults the pages (#876);
- **export's dense-tile refusal** (`check_levels_fit`, #665): it uses
  `probe_oom_memory_limit()`, fresh and without `memory.high`, because that
  check measures what would kill the process, not what the run may hold;
- **export's diagnostics:** the cap on the Python loss list comes from its
  own `MemoryBudget::probe()`. It sizes a report, never the archive.

Every probe above reads one override first (`auto_mem_limit_override`):
the `memory_limit` option (`--memory-limit`), else
`TYLERTOO_AUTO_MEM_LIMIT_BYTES` (#876). The option reaches the probes as a
process-wide value that the top-level validations (`config::validate_*`
for convert, export, tiles and pyramid) set once the whole configuration
passed and before any I/O (`apply_run_resources`); the nested `check()`s
apply nothing, so a refused call leaves no limit or pool behind. A run has
one owner of these fields: `tiles` takes convert's and refuses export's,
and `pyramid` takes export's, refuses convert's and hands them to each
band's convert. Not
through the budgets: export's budget readers (the join's fits,
`resolve_partition_wave`) take no options. An unset option leaves the value
alone, so a run's internal default options cannot clear it, and in Python a
later call without `memory_limit` keeps an earlier call's.

The same validation builds the global Rayon pool on a library caller's
first run (#876): `workers` when set, else a positive `RAYON_NUM_THREADS`,
else every core under `auto` and `speed` and `min(cores, 40)` under
`bounded` (`resolve_worker_threads`). The CLI and Python reach it through
the same validation. A count the caller chose (`workers` or
`RAYON_NUM_THREADS`) also caps the cores every core-derived width is sized
from (`run_cores`: read workers, in-flight batches, the partition wave, the
read's decode plan); `bounded`'s own 40 caps only the pool, so default
widths are unchanged.

`--max-zoom auto` also stages its sample through a throwaway
`MemoryBudget::probe()` (`auto_zoom.rs`), before `preflight()` builds the
conversion's budget. That grant is released before the conversion starts.
Only the order of the calls ties them: `auto_max_zoom` resolves the zoom
that `preflight()` prices.

The profile decides the grant the same way for every phase. The user
confirmed this decision:

| Profile | Grant | Meaning |
| --- | --- | --- |
| `speed` | `want` | No limit: export's stores in RAM, every knob at its maximum |
| `bounded` | `auto`'s grant, cut to the phase's cap | Smallest footprint: at most 4 readers 4 batches deep, at most 4 batches in flight through pass 2 whatever `--in-flight-batches` asks for, 4 row-group encodes, export at its floors with one reader for the scan and at most 4 for a level, and export's member stores spilled |
| `auto` (default) | what the phase's share affords, within `[floor, want]` | Sized to the machine: every decision fits the allowance, and an export store spills what does not |

In one sentence: **`bounded` caps each phase at or below what the release
before #788 held; the allowance can only shrink the caps**
(`MemoryPhase::bounded_cap`, which also holds remote
staging to a 256 MiB in-flight budget through
`MemoryBudget::stage_requests`, plus the read shape's worker and depth caps
in `read.rs`). A cut that granted `bounded` only each phase's
floor (one reader, 4 deep) was reverted the same day. It cost wall time for no
memory that release had not already accepted.

Export takes the same profile (`ExportOptions::profile`; `tiles` passes
convert's). `level_read_backing` picks a level store's backing (`speed` RAM,
`bounded` spill, `auto` what the grant covers). The partition wave, the #311
per-level density guard and the #647 level-group cap ask
`affordable(profile, ExportCollect, ..)`: unlimited under `speed`, the
memory-safe cap under `bounded` and `auto`. With RAM unknown they price
against the budget's 4 GiB fallback allowance like every other phase. The one
check every profile keeps is #665's refusal of a tile that alone exceeds the
machine's memory: a refusal, not a cap, since no profile makes a tile smaller.

The release CLI and Python extension use mimalloc as their global allocator
by default (the `mimalloc` feature; a non-musl `--no-default-features` build
uses the system allocator), and on musl unconditionally; `dhat-heap` excludes
it. Under `bounded`, both frontends set mimalloc's purge delay to 0 before
work starts (#851), purging freed pages immediately at a speed cost; under `auto`
(#922) or a memory limit (#870), to 100 ms. The
shared setting function lives in `tylertoo-cli`, where Python can call it;
core does not configure the allocator. A guard holds the setting for the
duration of each such call and restores the one before when the last live call
ends; overlapping calls on other threads share the shortest meanwhile.
It lowers peak RSS and raises wall time.

`auto` is a third shape, not a router between the other two. Before #788 it
copied `speed` for the read-ahead depth cap and the encode count. A first
cut of #788 also sized `bounded` from the allowance, which on a 123 GiB box
doubled Moldova's pass-2 peak (2.0 to 3.9 GiB, measured pre-#851). That was
reverted: `bounded` promises the smallest footprint, and `auto` is the
profile that uses the machine.

DIVERGENCE FROM TIPPECANOE: tippecanoe has no memory profile. It always
writes its features to temporary files and sizes its in-memory sort from the
machine's physical memory. Its behavior is closest to `bounded` with an
`auto`-sized sort.

## Design Principles

1. **Overview-first**: the product is the `geo:overviews` GeoParquet format;
   PMTiles is an *export* of it, not a parallel pipeline.
2. **Arrow-first I/O**: geometries are decoded within Arrow batch scope;
   memory is bounded by read batch + per-feature tables, never by the dataset.
3. **Reference implementations**: generalization behavior is calibrated
   against tippecanoe output on the shared corpus; divergences are documented
   below and in the spec.
4. **PMTiles writer**: our own v3 writer (`pmtiles_writer.rs`, streaming,
   deduplicating). The `pmtiles` crate has had a writer since 0.14, but it
   lacks checkpoint/salvage (#459, #528), per-tile feature counts, and the
   #417 reader ceilings, and it sizes leaf directories the go-pmtiles way,
   not tippecanoe's, which would change the bytes of large archives.
5. **Defaults should look right**: default knob values are chosen from
   rendered sweeps on the corpus (see `corpus/SWEEPS.md`), not guessed.
6. **Integer overflow is a bug, never a wrap** (#432): `[profile.release]`
   sets `overflow-checks = true` for the workspace crates, so an unchecked
   expression in our code that overflows aborts in release exactly as it
   does in debug instead of writing wrong bytes. Dependencies are excluded
   (`[profile.release.package."*"] overflow-checks = false`): a third-party
   crate with a latent wrap that is benign for it would otherwise abort the
   binary and surface as a `PanicException` in the Python wheel, and those
   sites are not ours to fix or test. That is the backstop, not the policy: at untrusted-input
   boundaries (CLI values, PMTiles/plan/GeoParquet bytes) arithmetic on
   user-controlled numbers uses `checked_*` / `saturating_*` and returns a
   typed error, because a panic there is still a denial of service. Shifts
   are masked regardless of this setting, so a shift amount derived from
   input (zoom levels) needs its own range check.

## The Overview Pipeline

### Convert (`overview convert`, `crates/core/src/overview/`)

Turns a (gpio-optimized) GeoParquet file into an overview file
(`geo:overviews` 0.3): each source row once, with the geometry it draws at
every level. Per level coarser than the finest: line coalescing (on by default) → visibility gates →
cell-winner thinning (ranked) → density budget (Q2) → world-space RDP
simplification. The finest level draws the source geometry, snapped to the
grid (see [The geometry plane](#the-geometry-plane)).

**Streaming is the default** (`stream.rs`, two passes):

0. **Pass 0 (remote input only)** stages the selected row groups to the local
   disk spill up front (#286/#287). A row group's column chunks are a
   *contiguous* byte span, so each selected row group is fetched as **one**
   coalesced range request (several in flight per part, bounded by a
   memory budget) and sliced back into the per-column-chunk spill entries the
   reader already serves from. Both passes below then read entirely from local
   disk. This removes the two latency-bound patterns high-TTFB hosts exposed:
   the reader keeping ~1 range request in flight per column chunk per pass
   (#287), and pass 2 re-fetching, cold, the property columns pass 1's
   geometry+ranking projection skipped (#286). Only selected row groups are
   staged, so pruned groups are still never touched and total network traffic
   stays ≈1× the object (#219); local inputs skip pass 0 entirely. An
   optional coalescing window (off by default) merges *adjacent selected*
   row groups into one request up to the window; an unselected row group
   between two selected ones always splits
   the merge, so the ≈1× bound holds. The concurrency ceiling, memory budget,
   window and HTTP client options are env-overridable sweep knobs
   (see the `ENVIRONMENT` const in `crates/core/src/environment.rs` and
   [benchmarks/staging/RESULTS.md](https://github.com/geoparquet-io/tylertoo/blob/139aa99/benchmarks/staging/RESULTS.md), in git history since #810). They change request scheduling only, never
   staged bytes or batch order.
1. **Pass 1** streams the input once, keeping only a small per-feature record
   (bbox, kind, ranking key). Level assignment + density budget run over
   those records to produce per-level **winner tables** (~1 byte/feature).

   The levels are assigned **one after another, each across the whole pool**
   (#930). Threads classify disjoint feature ranges, bucket each placement by
   the shard owning its cell, then reduce the shards in parallel, one map per
   task (#534). No locks and no merge tail. A cell holds only its winner's row
   number: the cell key and the priority are read back from the feature table.
   So one level's grid is alive at a time, at about 8 bytes per occupied cell
   plus the table's slack, and the pending placements between shard reduces are
   about 2 MiB per pool thread. Until #930 a cell held 96 modelled bytes and a
   memory allowance packed several levels' grids into a wave (#306). Overlapping
   levels was no faster once each level used the whole pool, so the planner, its
   estimates and its allowance are gone.
   The density budget's candidate scan and super-cell partition go wide while
   its admission fold (which threads a running kept count coarse→fine) stays
   serial. It moves turned-away features to the next level in the one
   level byte per feature, and holds no other per-feature state. All of it is scheduling: the sharded reduce preserves position
   order per cell, so every cell resolves its contests exactly as the serial
   build does, and the budget's sorts are by a strict total order. The unit
   test `oracle_fixture_reproduces_main` holds a 150k-feature adversarial
   fixture — above the sharded-build and parallel-sort cutoffs — to golden
   digests produced by the pre-#534 serial code, at 1/2/7/16 threads, and
   `engine_matches_brute_force` compares small random jobs with a direct
   reading of the rules; `thread_count_determinism.rs` checks the
   end-to-end artifact across thread counts, though its fixtures are below the
   sharded-build size.
   When coalescing is on, pass 1 also runs the **chain stage** once per level
   and keeps what it built (#570). It has to run it regardless — a level's row
   count *is* its surviving chain count, and the level plan needs that count
   before pass 2 starts (an empty level is omitted, §7.3) — so pass 2
   consuming those tables replaces a
   second full run of the whole stage.
   Tables for levels a zoom ceiling will not materialize are
   dropped rather than carried, unless a plan is being saved: the plan
   carries every level's table, not the line scratch they came from (#546),
   so the line scratch is freed as soon as the chain stage ends. The `--plan`
   path skips pass 1 and the chain stage entirely and takes the plan's
   tables; a missing table is an error, never a rebuild. The levels run in parallel waves sized
   against the profile's pass-1 memory budget (`chain_stage_wave`), since
   each level's chain stage spans the whole line scratch and pass 1 runs
   levels that turn out empty. Wave size changes
   the peak and the wall time, never the result.

   Streamed assignment (#928) runs during pass 1 by default within its v1
   scope: footers declare only polygons and/or lines; no clustering, line
   coalescing, shared-node collection, or entry-zoom ladder; polygons have
   zero thinning and no point band; lines have footer bounds and no applicable
   sort key or auto-ranking. An applicable polygon/line density budget or
   rows beyond the `u32` carrier limit also selects the table path. The path
   is logged; output is byte-identical. `min_levels`, optional kinds, carriers,
   and working maps replace the whole-input table.
   `Pass1Price` uses `streamed_bytes_per_row` × 1.5 for preflight; the table
   path's is under "Coarse-job memory floor" below.

   The **pass-1 feature table is column-major** (#543 item 2). On the table
   path, it is the coarse job's irreducible floor — one row per input row,
   live from the scan
   through the whole assignment — and at 1.58B rows the old
   array-of-`AssignFeature` version was 64 B/row ≈ 94 GiB, which is what
   OOM-killed a 192 GiB coarse job. It is 25 B/row now, plus 8 with a sort key
   (an auto-detected ranking counts), 1 with an entry-zoom ladder, and 8 for
   the row numbers once a row is skipped (#930: until then a row's number is
   its position). Those columns are allocated only on first use. None of this
   changes an assignment. (1) Assignment never reads a bbox: it reads the bbox *center*
   (grid placement) and the *squared diagonal* (visibility gate, priority
   component 2). Both are now derived once at scan time — the same two
   expressions on the same `f64` inputs, so bit-identical — and the raw
   `[f64; 4]` is not retained. The #188/#429 bbox tallies consequently moved
   INTO the scan (`convert::BboxTally`), where the bbox still exists.
   (2) Sentinels replace both `Option` discriminants: a non-finite `f64` for
   "no sort key" (the state `Priority::new` already collapsed `Some(NaN)`,
   `Some(±inf)` and `None` into, #428) and `u8::MAX` for "no ladder opinion"
   (a real level index is ≤ 254, since the plan is capped at 255 levels).
   (3) Columns pay no per-row alignment padding, where the struct rounded
   42 B of fields up to 64. The four `f64` columns stay `f64` deliberately:
   `f32` centers have a ~2 m ulp at Web Mercator magnitudes, which is coarser
   than the finest levels' cells, and `f32` diagonals or sort keys manufacture
   ties in a strict total order — both would move winners, which is a
   different assignment, not a rounding difference.

   The density budget holds **no priority table** (#565). It used to build a
   `Vec<Priority>` parallel to the feature slice and keep it live across the
   whole coarse→fine admission fold: 40 B/feature, the largest single
   allocation in the phase, 2.1 GiB on that 55.5M-row job and ~59 GiB at the
   1.58B-row global scale — all of it on top of the pass-1 feature
   table, which is still live throughout.
   Every component of a priority (direction-applied sort rank, squared bbox
   diagonal, hash of the row index, the index) is a pure function of three of
   the feature row's values, so both sides are derived per comparison instead.
   `Priority` itself went 40 → 32 bytes in the same change, by replacing the
   `Option<f64>` sort rank with an `f64` whose `-inf` means "missing": lossless
   (a rank is admitted only through `is_finite`, and negating a finite value
   for the `Asc` direction keeps it finite, so no real rank can reach the
   sentinel) and *the* correct sentinel, since a missing key has to rank below
   every present one and `-inf` does that with no special case. The hash
   component stays a stored field even though it is a pure function of the
   index beside it: dropping it for a 24-byte struct and mixing on a tie
   measured *slower* (+22% against +16% on the budget phase at one thread),
   because the mix does not depend on the compares ahead of it and issues
   alongside them, while making it conditional puts a three-multiply
   dependency chain behind two branches. On the `assign_scaling` harness (8M
   rows, 14 levels, 1 GiB grid budget) the budget's transient fell
   72.1 → 32.1 B/feature for 7–16% more wall in that phase (2–5% of the whole
   assignment), and the phase's peak is now dominated by the per-level
   candidate list and its super-cell tags, which are freed between levels.
   Process peak RSS over the phase fell 2125 → 1811 MiB at 8M rows. Those
   #565 figures were taken against the array-of-structs feature table, where
   a row was one 64-byte cache line and deriving a priority read no line a
   table probe would not have. Since #543 made the table column-major, a row
   spans several columns and each column read is its own random access, so
   the comparators go through `FeatureTable::priority`, which reads only
   `sort_key`, `diag_sq` and `index` (24 B), never a whole six-column
   `row()`. On the same harness (best of 3, two rounds interleaved with the
   array-of-structs build on one 4-core machine), deriving through `row()`
   made the density budget 35–44% slower at one thread and 24–26% slower at
   four; through `priority` it is 5–14% faster at one thread and 5–9% faster
   at four, and the cell-winner phase (whose contests use the same accessor)
   4–8% faster. The
   comparator's semantics are unchanged, which
   is what `oracle_fixture_reproduces_main` above and
   `deriving_priority_per_comparison_orders_as_the_materialized_table_did`
   (exhaustive over ordered pairs, both sort directions, on a fixture of
   NaN/±inf/duplicate keys, `0.0` vs `-0.0`, zero and overflowing diagonals,
   duplicate indices and exact twins) hold it to. In particular `-0.0` and
   `+0.0` must keep **tying** — an IEEE total order would separate them and
   silently change which feature wins a cell.
2. **Pass 2** reads the input once more, in order (`overview/pass2.rs`,
   `RowPass::run`). For each batch it keeps the rows that draw at some level
   and, in parallel over rows, decodes their geometries, folds each
   row through its levels from fine to coarse, packs the geometry of each
   level, and builds the output rows. `pipe::for_each_window` runs a window of
   batches at once and hands the results to `LevelsWriter` in input order. The
   window rolls (#922): a batch enters as soon as the oldest one leaves. Under
   `bounded` it empties before it fills again.
   Output is byte-identical for every thread and batch setting.

   At each level a row draws one of four things (`entry.rs`, `Draw`): its own
   geometry, simplified; the coalesced chain it represents; the placeholder
   square of the tiny polygons around it; or nothing. With `--no-cascade`
   each level simplifies the source geometry by itself. Levels that draw the
   same geometry share its packed bytes until the row is written.

   Pass 2 splits the selected row groups into ordered **segments**
   (`input_set.rs`, runs of one part's row groups capped at what a reader can
   buffer ahead, #494). Up to N **reader workers** (`--read-workers`, auto =
   `min(cores / 4, 4)`) take them round-robin, each with its own bounded
   read-ahead channel sized against the memory budget. The producer
   thread **merges** the workers' output in segment order and re-chunks it
   (`Regrouper`, in `overview/read.rs`) into exactly the batch
   sequence one sequential reader would have produced, then pushes it through
   the bounded pipe to the consumer. Each worker also splits a batch's columns
   over several threads (#876): one Parquet reader per run of whole columns over the same row
   groups and batch size, decoded concurrently and joined column-wise
   (`tylertoo_io::ParquetSource::with_decode_threads`). The thread count and
   its memory charge are `MemoryBudget::read_decode_plan`'s; a local input
   reads positionally (`read_at`) because parquet's own `File` reader seeks an
   offset shared by every clone of the handle. A remote input reads
   sequentially (its parts share one chunk cache
   that concurrent fetching readers would evict) unless pass 0 staged every
   chunk the read touches to the disk spill. Then it fetches nothing and
   reads in parallel like a local file (#544, `ConvertSource::reads_locally`).

**One schema, two layouts** (#840, `overview/levels/writer.rs`). `Layout::Product`
is the file a user keeps (`overview`, `--keep-overview`). It holds every row,
the source geometry with its bbox covering, and row groups that each hold one
entry level, so a remote reader fetches a coarse level alone.
`Layout::Working` is the temporary file of `tiles`. It holds neither source
geometry nor covering, leaves out the rows that draw nowhere, and keeps input
order. Input order lets one read serve several levels (see
[the shared read](#shared-read-of-the-coarse-levels)). Both layouts store
`input_row`, so an export of either reads a level's rows in input order and
writes the same archive (`export/once_tests.rs`). The format itself is in
[`OVERVIEWS_SPEC.md`](https://github.com/geoparquet-io/tylertoo/blob/main/context/OVERVIEWS_SPEC.md).

### The geometry plane

`world.rs` owns the projection, the grid and the packed form of a geometry
(#870). All geometry work is in Web Mercator, whatever the CRS of the input:
convert measures cells, gates and tolerances in Web Mercator metres, and export
clips in world units, with the world 2^32 units wide. So the map does not
depend on whether the input is EPSG:4326 or EPSG:3857. This is a requirement,
not a side effect.

The grid cuts the world into `2^b` cells an axis, with
`b = clamp(max zoom + log2(extent) + 1, 32, 48)` (the extent rounded up to a
power of two): at least two cells to a tile unit. The max zoom is the
last *planned* one, so a shard or a capped coarse job snaps as the whole build
does. `grid_bits` in the footer records `b`, and export refuses an `--extent`
finer than the file's grid.

A vertex snaps to its cell by floor and reads back at the cell's centre. This
has three uses:

- Rounding the centre to a tile unit equals rounding the position itself,
  because the rounding boundaries of a power-of-two extent lie on cell edges.
  A half unit rounds up in every tile, as the floor to a cell does (#986).
- No centre ever ties.
- The clip engine can move a centre by just under half a cell and still leave
  it in its cell.

Snapping moves a vertex by at most half a cell an axis: 0.005 m at the equator
with 32 bits. Latitude is clamped at 89.9, only to keep the projection finite.
A clamp at the world's edge (85.05) would flatten polar data onto the edge; the
clip cuts it there instead.

Pass 1 and the assignment can be **persisted and replayed** (`plan_state.rs`,
`--save-plan` / `--plan`). Two reasons:

- *Resume.* Pass 1 plus the assignment is most of the wall time on a large
  input and depends on nothing the write side does, so re-running with
  different write-side knobs should not pay for it twice.
- *Sharding consistency (the load-bearing one).* The assignment is **not** a
  per-feature function: `assign_levels_banded` gives a cell to the best of
  *every* feature in it, `apply_density_budget` walks levels coarse → fine
  carrying a running `kept_count` and water-fills a 128 × GSD super-cell
  budget over *every* candidate of a level, the entry-zoom
  ladder dense-ranks the *global* distinct values of its column, and the Q1
  auto-detection picks its column from a global vocabulary scan. A shard that
  recomputed the assignment locally would fold over its own subset and reach a
  different answer, so a sharded build MUST consume one global plan.

The artifact is an 8-byte magic plus an xxh3-64 checksum, then a single Arrow
IPC file: the row-indexed winner table as a `UInt8` section, the side tables
(per-row kinds, tiny-polygon carriers, cluster tables, the coalesce line
scratch as WKB) as further sections, and the scalars, ranking provenance and
fingerprint as JSON in the schema metadata under a versioned key.

A plan is read as **hostile input** (#512), to the bar #417/#489/#430 hold
PMTiles reading to: the checksum is verified before a byte reaches an arrow
decoder, and every structural check past it — one-row batch, level count
inside `MAX_LEVELS`, `checked_mul` on the cluster stride, known geometry-kind
codes, no nulls in a non-nullable section — is an error naming `--plan` and
the path, never a panic.

A checksum is an *integrity* check, never a *consistency* one — anyone who
can forge a plan can re-checksum it — so the row-indexed sections are also
checked against each other and against the run. `kinds` must be exactly as
long as `min_levels` (both are addressed by raw row position in pass 2's
batch fan-out), and the plan's row domain is compared against the sum of
`num_rows()` over the row groups *this* run selected. That comparison runs
unconditionally: it was once gated on an unpruned-footer total, which meant
`--bbox` / `--filter` turned it off entirely and a forged plan reached an
out-of-bounds index in pass 2. The remaining sections cannot index out of
bounds by construction — `carriers` is bounded by the level count and only
`binary_search`ed, the coalesce section is length-matched at rebuild and
keyed through a `HashMap`, and the cluster section is length-matched, refused
if its rows are out of order, and binary-searched.

Loading also verifies the fingerprint (tylertoo version, every
thinning-relevant option field by field, and each input part's identity) and
hard-errors naming the offending field rather than running stale. Input
identity is, for local files **and** remote objects alike, the path/URL, the
byte size, the footer **row count**, the footer row-group count and the
selected row groups, plus mtime for a local file (#511). Remote objects also
pin their ETag (#547), retained by `tylertoo-io::RemoteObjectMeta` from the
HEAD or prefix listing that opens them. The plan records last-modified for
provenance; content identity compares the opaque ETag and size. A changed or
missing previously saved ETag, or a changed size, returns a typed
`InputError::PlanInputChanged` before replay. Stores without ETags and older
plans without that optional field retain the size/footer binding; stores
without ETags get a warning explaining its limits. The row count remains
essential because the winner table is addressed by row *position*.

Every remote range GET (footer, direct data reads and coalesced staging)
uses `RemoteObjectMeta::get_range` in `tylertoo-io`, with the captured ETag
as an `If-Match` precondition. A replacement after HEAD or footer loading
therefore fails at the store instead of mixing object versions. Conditional
failures propagate without retrying an unconditional read.

Both paths are preflighted in `validate_options` (#513), alongside the #272
`--spill-dir` check: `--plan` must be readable and carry the plan magic, and
`--save-plan` must be writable — its parent must exist and accept a write,
*and*, when the target file already exists, that file itself must open for
writing. `--save-plan` is written only *after* pass 1 and the assignment, so
a bad target used to cost the whole scan. An existing plan is overwritten
with a log line (unlike the subcommand outputs themselves: `overview`,
`tiles`, `export-pmtiles` and `decode` all refuse an existing output unless
given `-f/--force`, #427); the
preflight only ever observes, so it never truncates the plan it probes. The
magic's last byte is the format version and is matched separately from the
`TTPLAN\0` prefix, so a plan from a future tylertoo reports its version
rather than "bad magic bytes".

Diagnostics belong to a run. Loss accounting uses source row addresses, with
an optional MVT feature ID kept separately because feature IDs may repeat.
Convert reports restore original row ordinals across parts and publish the
half-open `source_row_ranges` that define their selected-input domain. Footer-
pruned groups are outside that domain; exact bbox and attribute gates record
losses within it. The archive verifier maps those original ordinals through
`--input` and `--feature-id`, and requires source-unique IDs for conservation.
Export accounts for each original overview row at each zoom, cancelling a loss
only when that same row survives in another tile.

The row ledger spills through `tempfile::SpooledTempFile` (16 KiB per zoom),
using `--spill-dir` when supplied. Reports share immutable ledger snapshots;
exact counts require no report scan, and JSON writers stream bounded chunks
from spill. Loss cardinality never triggers a memory-budget failure. Python
uses `MemoryBudget` only to choose between a small list and `{count, path}`:
the latter names a persistent JSON Lines file of exact losses. The Python
caller owns that file and deletes it after reading. The Python binding converts
its path through PyO3's native filesystem conversion, preserving non-UTF-8
bytes, and transfers ownership only after constructing the complete report.
Until then, temporary-file guards remove undelivered reports on errors.
Serde renders a prepared spill path as a lossy display string for JSON;
ordinary CLI reports stream their loss arrays directly. Empty fleet jobs retain
their diagnostics and write fresh zero-output reports. Shard replay recounts
geometry kinds from saved row tables and labels aggregate scan warnings
as facts about the whole input (`Diagnostic::SavedPlan`). The plan format keeps
exact losses in a length-prefixed JSON Lines partition before IPC, streamed in
both directions and covered by the payload checksum.
The metadata holds only scalar totals and bounded diagnostics. A plan of
another format version must be recreated with `--save-plan`.

Peak memory is `O(read batch + winner tables)`.
The in-memory reader (`overview::source::MemorySource`) is test-only since
#440: unit tests run conversions through it to pin that the stages see the
same rows whichever way the input is stored.

Simplification (`overview/simplify.rs`) is Ramer–Douglas–Peucker in world
space with tolerance = `simplify_factor × gsd(level)`. By default it
**cascades** (#218): each coarser level simplifies the next-finer level's
already-simplified output (tippecanoe-style), and an invalid RDP candidate is
repaired in a single boolean-overlay pass. `--no-cascade` restores the
non-cascaded path, where an invalid candidate instead retries at
`eps/2, eps/4, eps/8` before falling back to the original geometry (counted,
logged at debug level). Either way the validity check skips candidates over
2048 vertices (#242). It now tests only edge pairs whose bounding boxes meet,
which is fast on ordinary rings. A ring whose edges all share an x range
still costs O(V²), and the cap bounds that case too.

The chain builder itself (`overview/coalesce.rs`) is written against the same
memory bound the #449 ceiling promises (#570): a piece BORROWS its source
line's coordinate run until a join actually merges it, the endpoint node graph
is a sorted `Vec` of incidences scanned in per-node runs rather than a
`HashMap<NodeKey, Vec<_>>` with a heap `Vec` per node (up to 2N of them), and
chain members are positions in the caller's slice so the priority lookup is a
`Vec` index instead of a per-line `HashMap` entry built at every level in
parallel. All three are order-preserving by construction — the sort's
tiebreaker reproduces the map's old insertion order exactly — so the chains,
their order and their reps are unchanged.

**DIVERGENCE FROM `geo`: RDP runs iteratively, not recursively** (#575).
`rdp_coords` in `overview/simplify.rs` replaces `geo::Simplify` with an
explicit-stack RDP. RDP's split depth is O(n), not O(log n): when the farthest
vertex sits next to a subproblem's end, every split peels off one vertex. Line
coalescing (Q3) makes long chains routine — a road row merged into one
12,001-vertex zigzag stroke overflowed a rayon worker's stack outright
(`fatal runtime error: stack overflow`). The iterative version keeps the depth
on the heap, and drops geo's per-frame `Vec` (allocated and copied at every
level: O(n²) of memcpy on top of the O(n²) distance scans). Its rules are
geo's: the point-to-segment `Euclidean.distance`, the last-maximum
tie-break, the strict `> epsilon` split test, and the `INITIAL_MIN` floor
threaded through depth-first leaf order. One differs: distances within
`epsilon / 1024` of each other can tie, because the last bit of a projected
coordinate would otherwise pick the vertex on outlines traced from a raster
(#870). `rdp_matches_the_recursion_on_{lines,polygons}` pins that
against a recursive copy. What it does NOT change is RDP's **O(n²) worst-case
time**: on the pathological zigzag the distance scans remain quadratic (an
exact O(n log n) RDP needs the Hershberger–Snoeyink path hull, which belongs
upstream in `geo`).

### Export (`export-pmtiles`, `overview/export.rs` and `overview/export/`)

Batch PMTiles export **from** an overview file. The overview file already
holds thinned/simplified/ranked features per level, so export is mechanical:
resolve each level to a Web Mercator zoom, read the rows that draw at it,
split each feature into its tiles, clip to buffered tile
bounds (bbox fast path skips the clip when fully inside), MVT-encode
(rayon-parallel), and stream finished tile partitions into the
`StreamingPmtilesWriter`. No global external sort, no per-tile budget retry
loop.

A member (one feature in one tile) waits for its tile's encode with its
geometry packed on the grid, in RAM and in the spill alike. A tile unpacks its
own members when it encodes and frees the packed ones.

**Before conversion, `tiles` checks export column names (#949).**
When you set `--feature-id`, `--string-property`, or `--feature-order`, you name
columns in the overview file that `tiles` has not yet written.
`export::check_columns` applies the export's resolution steps to the schema
that `predicted_overview` derives from the input footer using the convert's
steps. This keeps conversion and export in agreement on renames and selections.
The check accepts every name that export would accept;
`check_columns_tests.rs` verifies this against real overviews. Because only
the data can determine the ID values, the labels behind `COL:value` columns,
and whether any line merged, export checks these during the run. If no lines
merge, export omits `coalesced_count`, leaving the name available for an input
column, so the check considers both outcomes. `tiles` runs the check before
conversion, including for layers split by `--layer-column` and alongside cell
bands. `pyramid` checks every GeoParquet band before tiling the first one.
Every GeoParquet band must have the `--feature-id` column. Each
`--string-property` column must appear in at least one band; GeoParquet bands
without it omit the option with a warning. Pre-tiled PMTiles bands keep
existing types and warn if the property is not text.
A `--property-min-zoom` property must be in at least one band.
If your tiles would lack the `--feature-order` column, `tiles` rejects the name.
If the column is unavailable to `export-pmtiles` or a `pyramid` band, export
keeps input order and warns with `Diagnostic::FeatureOrderColumnAbsent`.
After conversion, when the `COL:value` labels are known, `tiles` uses
`export::check_category_order` to reject a `--feature-order` label that the
data lacks; sharded jobs apply the same check to labels replayed from the
convert plan. A `--layer-column` layer has its own labels, so `tiles` warns
instead.

**The pre-export scan reads no geometry (#730, #870).** Before any tiles,
`scan_all_levels` counts each level's members per tile. Partition planning,
the region each read prunes to and shard restriction (#498) all come from
those counts. A `tiles` run gathers them in pass 2, which has each level's
boxes at hand (`export/tally.rs`, #922). Where that is not possible (`bounded`,
`--valve-scope tile`, no tile size limit, variable depth, too little room, a
separate `export-pmtiles`), one read of the file serves every level, and a
feature's box at each level is walked from its packed bytes, without unpacking
the geometry.
Both ways give the same counts.

**DIVERGENCE FROM TIPPECANOE: an escaping hole widens the scan.**
The box covers every vertex, where a clip follows a polygon's shell. For an
invalid polygon whose hole lies outside
its shell (convert passes such input through), the box is larger:
the scan counts the feature in tiles the clip never emits to, and the
archive's advertised bounds grow to include the hole. Planning stays safe,
since the counts still cover every emitted key, and every tile's bytes are
unchanged (`an_escaping_hole_plans_more_tiles_than_it_draws`). Only the plan's
member counts and the header bounds move.

#### Shared read of the coarse levels

A level's own read of a working file decodes most of the file to keep few of
its rows. So one read fills one member store for the coarsest levels
(`fill_coarse_levels`): as many as fit 512 MiB of members
(`COARSE_MEMBERS_MIB`) and weigh no more than one read decodes, at least two, and never the finest, whose rows are most
of the file. The profile decides what backs the store (`coarse_backing`):

| Profile | Members | Held in |
| --- | --- | --- |
| `speed` | up to 512 MiB | RAM |
| `auto` | up to 512 MiB; under a memory limit that leaves a level's own read one reader, every level but the finest | the 128 MiB store grant, half of it kept resident after the fill; the rest spills |
| `bounded` | up to the store grant | the store grant, up to 32 MiB of it kept resident; the rest spills |

With a tile range (`--tile-range`, data shards), the read skips the row groups
outside the range, and only levels with tiles in the range count toward the
two. The read does not run with variable depth, which plans its finer levels as
it goes. A product file does not need it: its row groups already
separate the levels.

Every other level reads by itself, with `cores / 4` readers up to
`LEVEL_READERS_MAX` (8), twice convert's limit, because such a read decodes
many rows for each one it keeps. `bounded` uses at most 4
(`READ_WORKERS_BOUNDED_MAX`), and one for the scan. A single reader per level
leaves the other cores waiting (1d734e60).

**Members are held in runs (#922).** What one chunk of a read gives one
partition is held in `Run`s (`overview/export/run.rs`): fixed-size records over
one byte buffer of property rows and packed geometries. A run closes at 8 KiB,
unless its first member is larger or one row's members share at least a
fifth of it (`SHARED_SPREAD`), because mimalloc keeps the pages of larger blocks
longer. A feature's properties are stored once a run, and so is its geometry where several tiles hold it whole.

**Property rows are packed bytes (#874).** Each source row's properties
are one string of bytes, `RowBytes` in
`overview/export/packed_props.rs`, and a run holds its batch's schema table of
published names, so no property has an allocation of its own. The row has one
entry per table column, in schema order: a tag byte (0 absent, 1 string, 2 float, 3 double,
4 int, 5 uint, 6 bool) followed by the payload. A string payload is a 4-byte
little-endian length and the UTF-8 bytes; numbers keep their exact
little-endian bits, so NaN payloads and `-0.0` survive. The table is the
only source of names, so nulls cost one byte and the scan skips them.

`packed_props/arrow.rs` writes a row straight from the Arrow columns, with
no owned `PropertyValue` between them, and the tile encoder reads it
from a `PackedProps` through `PropertyRef` borrows. Each batch gets its own
schema table. The spill deduplicates tables by content, and reload copies
each table once per spill segment.

That read trusts the bytes: it borrows strings with `from_utf8_unchecked`.
The proof is the construction boundary. Only the typed writers in
`packed_props.rs` and `arrow.rs` produce bytes, each from a `&str`, Arrow's
UTF-8 `Display` or `serde_json` output, and `Row::finish` asserts (panics on) a table
whose width differs from the columns written, an internal invariant. Bytes
from the spill pass `packed_props::validate` in `Run::read`, which checks every
tag, length, bool and UTF-8 string, and rejects trailing bytes. A run and a
tile's unpacked members copy rows whole, so `PackedProps::part_of`, which
checks nothing, always gets exactly one row. A value or row over 4 GiB
fails the export with an error, since the lengths are `u32`.

The member spill is **process-private**. A spilled run stores a `u32` index
into the store's schema tables, its records and its bytes verbatim. The tables
stay in memory
beside the spill file (`SpillNames`), so a segment cannot be decoded by
another process or version, and the file is never reused. Reload checks the
table index, every row (`validate`), every span and every count against the
bytes left, and a corrupt segment is an `ExportError`, never a panic.

Feature→tile splitting takes one of two paths, chosen per feature by the
direct path's cost, `tile_span × coords_count`, against
`DIRECT_CLIP_BUDGET` (100,000 clip-vertex ops; `copy_tile_members` in
`overview/export/collect.rs`).

- **At or under the budget**, the feature clips once per covered tile
  (`feature_tile_members_direct`). Overview levels are pre-simplified, so
  most deep-zoom features carry few vertices, and the cascade's per-node
  overhead (an intermediate clip plus `TileCoord::bounds()` at every pyramid
  node) would cost more than it saves. This path is byte-identical to the
  pre-#226 loop and is the one most features take.
- **Over the budget**, the feature takes the **top-down recursive quadtree
  cascade** described below.

The cascade (#226, tippecanoe's tiling model) starts from the feature's
covering tile. Each
pyramid level clips the parent's already-reduced geometry into its four child
regions down to the target zoom. A vertex therefore takes part in `O(depth)`
clips instead of `O(tiles_spanned)`, so cost scales with output size + depth
rather than `Σ_features (tiles_spanned × vertices)` — the earlier per-feature
`tiles_for_bbox` loop clipped the full geometry once per covered tile and blew
up to billions of clip-vertex ops on large admin polygons (adm4 export DNF'd
at 3h13m). The cascade is a proper superset chain (`child ± buffer ⊆ parent ±
buffer`), so each leaf's clip equals the direct clip — interior features pass
through byte-identical; seam-crossers match modulo float/ring-normalization
noise. The recursion is bounded by the same `tile_ranges_for_bbox` math
`tiles_for_bbox` uses, so the emitted tile set is unchanged.

The size valve reduces a tile until it fits the caps, 500K compressed and
2M raw by default (`0` disables either). What cannot be made to fit, a lone
feature or a joined tile that cannot be refitted, is written over them with a
warning. Without a scope floor, tiles
under the caps are unchanged. `merge` joins nearby lines and polygons with
similar column values, keeping the ID and columns of the member that shows
most. The features whose loss changes least of what the tile shows go first,
so large and overlapping shapes stay separate as far as space allows. If
needed, the valve dissolves polygon borders, on a coarser grid if outlines
alone are too large, then drops features. A tile joined too far is joined
again, less.
Touching polygons never share a feature without dissolving their border.
`drop` preserves each survivor's shape, ID, and columns. `DropOrder` thins
polygons evenly with a size bias, keeps long connected roads across the
tile and within its parts, and thins points by rank. Points never join.
Merge groups and drop order depend on the tile's own features, regardless
of thread count or shards; scope floors are described in the divergence table.

#### Concurrent level groups (#647)

A coarse level has one partition and at most a few hundred tiles, so
coarse levels that run one after another leave most cores idle. `plan_level_groups`
joins consecutive levels into groups whose waves overlap. A gate (`InFlight`, #817) bounds the members a
group holds, and admits a wave past the cap only when nothing else is held.

**The cap under `auto` and `speed`** (`level_group_member_cap`) is the larger
of one full wave (`ceiling × partition_target` members) and 40 MiB of packed
members per wave slot (`GROUP_SLOT_BYTES`), narrowed to what the memory grant
affords. Waves of several levels overlap freely up to it, so later waves encode
while the last giant tiles before them finish. The bytes of a member are what
the shared read of the coarse levels measured, or the price's estimate.
The figure is a balance (b240be6f). With less room, NZ parcels' waves wait for
the slowest tile of the wave before. With more, Moldova parcels at
`--simplify-factor 0`, whose members are over twice as heavy, peak higher than
with one full wave.

A coarse wave that stalls on a slow partition does not hold back the finer
levels: they encode, and their tiles wait in `GroupCommit` for the write of
every earlier partition. So that this queue stays bounded, each encoded partition keeps a share
of the cap in place of its members, in the same step that releases them, until
it is written (`InFlight::queued_share`): the tiles' bytes at the member
price the cap was sized at, or the partition's members when that price is
unknown.

**`bounded` holds less** (`group_schedule`). A group that holds a level of
several waves caps at the export's largest wave plus `WAVE_SLACK_PERMILLE`
(12.5%), and it encodes at most one wave ahead of the write. A group of
single-wave levels caps at the largest of them, and at no less than
`PARTITION_WAVE_MIN` (6) partitions of the target.

**A level of several waves reads its rows once** into a store of its own
(#740). Under `auto` and `speed` the store fills as soon as the
collect reaches the level, while the coarser levels still encode; otherwise
its read would leave the pool idle. The fill leaves room for the members in
flight and the level's own, up to the cap (`GroupGate::early_fill_grant`).
`bounded` waits until the group holds no members. A prefetch thread that filled
the next level while this one drained measured no better: the fills, one after
another, are then the critical path.

The collect of a group runs on the calling thread, one
level at a time and in level order. Each collected
wave then encodes in its own Rayon task.
The collect stays off the Rayon pool because the read blocks on a
channel. In a Rayon task it would park a worker, and a worker waiting in a
nested join could pick up another level's read and block under it.

`GroupCommit` writes each partition as soon as it and every earlier one of the
group are encoded (#922), and takes a due checkpoint after a level's last. While
the last checkpoint's archive is still readable it waits for a whole wave,
since the next write ends that. Every tile id at zoom `z` is
below every id at `z + 1`, so the writer still sees ascending ids and the
archive is byte-identical to a serial export
(`concurrent_levels_are_byte_identical_to_serial`,
`level_groups_commit_and_checkpoint_every_level_in_order`).
A checkpoint after level `z` covers only levels that are fully
written. When a level fails, every coarser level of its group is already
written and, when due, checkpointed.

#### Parallel work inside a tile

Inside a tile, `build_mvt` encodes member geometries in parallel once the
tile holds at least `PARALLEL_ENCODE_MIN_COORDS` (4,096) vertices over two or
more members. A coarse zoom has a few very large tiles (one z3 tile on
madagascar-adm4 is 489 KB), and the per-tile parallel section otherwise ran
each one on a single thread. The threshold counts vertices because the
encode cost follows them, so a tile of a few large polygons qualifies.
It is well above the size where the parallel encode breaks even. The
geometry encode is pure per member. Tag interning stays serial in member order, so the key and value
tables, and so the bytes, do not change. The gzip of one tile stays
single-threaded, because a parallel deflate would change the compressed
bytes.

A polygon union of 65,536 edges or more runs `i_overlay`'s parallel solver on a
pool of its own, of at most 16 threads, while its worker sleeps (#922).
All giant unions together get at most as many threads as there are workers, so
a run has at most twice `--workers` threads busy, under `bounded` too.

**The in-tile maps do not use nested `par_iter` (#876).** The member
geometry encode (`geometry_chunks` in `build_mvt_within`) and the size
valve's drawing (`Drawn::draw` in `overview/export/valve.rs`) run inside the
per-tile parallel section, so they are nested rayon calls. A nested
`par_iter` caller that waits for a stolen piece runs whatever rayon hands
it, and a worker holding a stolen piece can do the same. Either way, the
map ends only after an unrelated job, often another tile's whole encode,
finishes. Traced on Moldova at `--simplify-factor 0`, the longest tiles
spent most of their wall time in that wait.

Every map inside a tile layer calls `owner_map` (`crates/core/src/owner_map.rs`) instead. The
calling thread claims short batches from a shared counter, and the helpers
it spawns onto the same pool claim from that counter too. When none are
left, the caller blocks on a condvar until the batches already claimed
finish. It never runs other rayon jobs while it waits. A helper that
starts after the map closed finds nothing to claim and returns. Results
keep input order, so tile bytes are unchanged. The closure is borrowed, so the helpers
reach it through a lifetime-erased pointer (`unsafe`). The caller closes
admission and drains claimed batches before the closure can drop, on
return and on unwind. `rayon::scope` cannot replace this, because the
scope's end also waits by running other rayon jobs.

The store fill gathers read batches into groups before it clips them. A group
can be 4x #817's (2,048 rows per pool thread, 4 batch
byte caps), which means fewer joins and ordered finishes but
more memory. `speed` takes that size. `auto` starts at
#817's and grows one step per finished group while two groups at the next
size fit its read share, priced at the bytes per row the last group
measured: its Arrow batches plus its clipped members.
A polygon spanning many tiles holds many times its
Arrow bytes in members, so such an input stays at #817's size on a small
budget. The bound is measured, so it is late: a heavier group is caught
when it finishes, after the next group is built, and the size then drops at
once (`CollectGroup::rescale`). The read share is a query on the levels'
starting budget, not a grant, and #817's size itself is not priced. Under
`auto` the read-ahead stays at #817's depth.

Border duplication is the expected delta between overview level counts and
export per-zoom feature totals (a feature spanning a tile seam appears in
every tile it touches): 0% while a level fits one tile, ~7% at z14 on
Portland roads.

**GeometryCollections and encode-time drops (#431).** An MVT feature is
single-type (spec §4.3.4), so a `GeometryCollection` member cannot be one
feature. `LayerBuilder::add_feature` flattens it (recursively) with
`mvt::flatten_geometry_collection` and writes one feature per geometry kind
present — every polygonal part as one `MultiPolygon`, every linear part as one
`MultiLineString`, every point part as one `MultiPoint`, in that draw order —
each carrying the collection's id and tags (the tags are interned once).
`Line`, `Rect` and `Triangle` encode as the line/polygon they are. Anything
that still produces no feature is tallied by the builder in one of two
counters, split on whether the input had coordinates at all:
`dropped_features` — nothing to encode (an empty geometry, an empty
collection) — and `quantized_features` — coordinates that collapse at the
tile extent (a polygon ring of zero area, a line of fewer than two points;
routinely a clip sliver at a buffered tile edge). They are summed per zoom
into `ZoomReport`/`ExportReport::encode_dropped_features` and
`encode_quantized_features`. Only the unencodable count is content loss: it
is named by one aggregate `log::warn!` at the end of the export (the #429
pattern, so the CLI's `env_logger` shows it) and qualifies the CLI summary
line. The quantized count is expected on any polygon export (open-buildings
and fieldmaps-boundaries both produce a few) and is printed as a separate
informational note, never a warning. A tile whose members all encode to
nothing is not written; before #431 the collection fell through
`encode_geometry`'s catch-all and the empty-commands early return with no log
and no counter. Note that `clip::clip_geometry` still passes a collection
through unclipped on a bbox intersection (its parts are not clipped
individually), so a seam-crossing collection's parts extend past the tile
buffer; the #406 coordinate clamp keeps that encodable.

**Progress logging & salvageable output (#229).** Long exports get stuck in the
finest level's scan/clip (adm4 DNF'd at 3h13m with nothing written), so export
emits `[export]`-prefixed `log::info!` lines — visible under the CLI's default
`info` filter — at three granularities: a `scan complete` marker, a per-level
`done` summary (level *i/N*, zoom, feats, tiles, partitions, elapsed), and a
throttled within-level **wave counter** (`WAVE_LOG_INTERVAL`, 30 s) so a stuck
level is diagnosable in minutes (counter frozen) vs merely slow (counter
advancing). After each finished level group (#647), throttled to
`CHECKPOINT_INTERVAL` (60 s) so fast exports that finish in one `finalize`
pay nothing, `writer.checkpoint()` snapshots a valid archive capped at the
group's finest zoom, so an
interrupted run keeps its finished coarse zooms instead of losing hours of
compute. `checkpoint` and `finalize` route through the same assembler, so the
final archive is **byte-identical** whether or not any checkpoints were taken
(verified on madagascar-adm4).

The snapshot is **`<output>.partial`**, not `<output>`: since #459 export uses
the tail-directory layout (below), where that file is the live archive rather
than a scratch copy. The guarantee is stated precisely, because the middle case
is the dangerous one:

* **No tile added since the last checkpoint** — the file is a complete,
  readable archive capped at the zooms finished so far.
* **Tiles added since** — the file is **detectably invalid**. The first append
  after a checkpoint overwrites the metadata and leaf sections the header
  points at, so it first zeroes the prefix's magic; every reader then rejects
  the file instead of following stale leaf pointers into tile bytes and
  returning plausible garbage. The next checkpoint rebuilds prefix and tail
  from the (untouched) tile data and the file is an archive again.

So an interrupted run salvages back to the last checkpoint or to nothing —
never to something that reads but lies. Each checkpoint logs the path. A
`<output>.partial` left by an earlier run is moved to `<output>.partial.prev`
when the next run opens the same output rather than being truncated, so a
scripted rerun does not destroy the crashed run's only recoverable output; a
successful finalize removes it.

### Validate (`overview/check.rs`)

`tylertoo validate` checks a kept overview file against spec §6.2: the footer
and its schema, the source geometry with its covering, renamed columns, row
groups of one entry level each, a complete pyramid (no zoom ceiling), and the
rows. Input rows ascend and are stored once, `level` is where a row first
draws, `extent` equals what the packed geometries span, every geometry
decodes, and the footer's feature counts are right. With clustering or
coalescing it also checks the count columns: at least 1 where a row draws, 1 at
the finest level, categories that sum to `point_count`, and the same total of
points at every level (§12.1, §12.2, §13.2). The total is not checked for a
partial file or a shard file.

### Sharded builds (`shard.rs`, `tiles --shard`, #498)

A shard is a contiguous run of **pivot-zoom tile ids**, and with it every
descendant of those ids at every deeper zoom. The Hilbert nesting property
(`tile::node_id_range`) makes a node's descendants an *exact* contiguous
interval at every deeper zoom, so N runs partitioning the pivot zoom partition
every deeper zoom — shards are disjoint by construction rather than by bbox
intersection, and `merge.rs` puts them back together by blob copy.

The consequence that matters: features stay **whole** through convert and
clip. A feature crossing a seam is read by both neighbouring shards and
clipped normally by both; each emits only the tiles its own range owns. That
is what the `--bbox`-band workaround #498 describes could not do (it includes
every feature whose bbox intersects the band, so a straddler appears twice in
the merged edge tiles).

Four architectural decisions are load-bearing:

1. **A shard MUST consume a convert plan.** The level assignment threads
   dataset-wide fold state (see the `plan_state.rs` note above), so a shard
   that recomputed it locally would disagree with its siblings at the seams —
   invisibly, since no tile count would change. `--shard` without `--plan` is
   refused in `validate_options`. One coarse job owns zooms `[0, pivot-1]`,
   reads the whole input, and is the run that writes the plan.
2. **Row indices are the plan's, not the shard's.** Every row-indexed plan
   section is addressed by row *position within the stream the plan was saved
   over*. A shard prunes row groups, so its stream is shorter and its own
   `row_offset` counts a different sequence. `plan_state::rebase_plan_for_shard`
   re-addresses the plan onto the shard's stream — the plan records its own
   selection, row-group row counts are footer facts, so the shard's rows are a
   handful of contiguous runs and the winner table, kinds, carriers and
   cluster tables move with them. Values are moved, never recomputed. The
   fingerprint's one relaxation (`SelectionRule::SubsetAllowed`) exists for
   this and nothing else: a shard may narrow the plan's row-group selection,
   never widen it.
3. **The restriction is applied at export PLAN time**, to `LevelScan::tile_counts`
   before `plan_partitions` cuts it — so an out-of-range tile is never
   clipped, encoded or hashed, and each wave's read prunes with it. A
   shard costs its share of the export, not all of it.
4. **The fleet is bound to one cut by the convert plan.** `ShardPlan::cut_digest`
   is an xxh3-64 over the canonical cut (pivot zoom + the lo/hi sequence, and
   nothing advisory), and the CLI stamps it into the convert plan's
   fingerprint options map under `shard_plan_digest` — on the coarse job,
   which writes the plan, and on every data shard, which must present the
   same one. "Same convert plan ⇒ same cut" is therefore true by
   construction: a `shards.json` re-cut mid-build is a named error rather
   than a fleet whose archives overlap at some seams and leave holes at
   others. `ConvertOptions::shard` itself is deliberately *not* fingerprinted
   — it is per-job, and every shard of a fleet has a different one.

**The coarse job caps pass 2 at the pivot — full assign, partial ladder**
(#541). `ConvertOptions::zoom_ceiling` (set by the CLI for `--shard coarse`,
mirroring `ExportOptions::zoom_ceiling`) truncates the level set pass 2
materializes to the levels the coarse job actually exports. Two things make
this safe:

1. **Pass 1 and the assignment stay full-range**, and so does the artifact
   `--save-plan` writes. The assignment is dataset-global (the density budget
   water-fills a super-cell over every candidate of a level, the level walk
   carries a running kept count, tie-breaks hash global row indices), so a
   coarse job that assigned only its own zooms would hand its shards a
   different pyramid. The ceiling is therefore **excluded from
   `options_digest`**: a capped coarse job and a full run save a
   byte-identical plan, asserted directly in `tests/shard_merge_parity.rs`.
2. **The cascade's fine steps are still computed.** A coarse level's geometry
   is the source geometry folded through every finer level's GSD in turn
   (#218), so the chain is built over the WHOLE planned ladder and only the
   *materialization* is truncated. The finest kept level's first fold runs
   the steps of all the levels finer than it. Only rows that
   reach a kept level are decoded and folded, a thinned fraction of the input.

Pass 2 still reads the input once at full width: every
row group the run selected, every projected column, decoded. So the coarse job
costs pass 1 and the
assignment over the whole input, one full read in pass 2, and
generalization, encode and write for the coarse levels only. Its peak memory
is the monolithic pass-1/assign peak, not a bounded per-job figure (size it
with #549's preflight). The savings scale with how aggressively the coarse
levels thin: under `--no-drop` or a loose density budget the coarse levels
hold most rows and little is saved.

**The capped file describes itself** (#541 review). When the ceiling truncates
the plan, the footer records `generalization.zoom_ceiling`; the validator
reports the file as non-conforming (`complete_pyramid`: its finest level is an
ordinary simplified one, so §2.3 does not hold), and `export_pmtiles` refuses it unless its
own ceiling is at or coarser than the recorded one. A `--keep-overview` of a
coarse job therefore cannot pass for a complete pyramid. A ceiling that leaves
nothing to write returns `ConvertError::NothingAtOrBelowCeiling` (after any
`--save-plan`), which the CLI turns into an empty coarse archive, exactly as
it does for an empty data shard.

**`coalesced_count` publication is decided from the conversion, not the
file** (#541 review). The export withholds the counter when it never left 1
(#379). The levels a file holds cannot decide this: the merges of a capped
coarse job typically all happen finer than the ceiling, and it would withhold
a column the monolithic build publishes. So the converter records
`coalescing.merged` (any chain > 1 at any planned level coarser than the
finest; the unmaterialized levels' chain tables are built, checked and dropped,
short-circuiting at the first merge). The export falls back
to the column's statistics when a writer left it out. Data shards take the
decision from the plan's chain tables.
Export also omits the counter from every feature drawn at the finest level of
a complete overview, where every value is 1 (§13.2).
Coarser levels keep it on every line feature when any chain merged in the
conversion. This decision uses only the overview footer's level list,
coalescing provenance and `zoom_ceiling`, so sharded and
monolithic builds withhold it from the same tiles; a capped coarse job does not
hold the finest level. Naming the counter in `--include-property` keeps it at
every level.

**An empty data shard succeeds.** The cut must tile the pivot zoom with no
gap, so a concentrated dataset leaves some ranges owning no rows. Those jobs
write a valid tile-less archive (`export::write_empty_archive`) and exit 0;
`merge` excludes a tile-less input from the zoom union, the bounds union and
the layer declarations alike.

**Line coalescing (#546).** A coalesced chain is a new geometry spanning
every row it merged, carrying its rep row's attributes, so no single input
row group's bbox bounds it. The plan carries the chain tables the coarse
job built (the tables a monolithic run builds). Each data shard keeps the
levels it exports, widens its read selection with the row groups holding
the reps of the chains whose bbox reaches its read window, and keeps every
chain whose rep it reads. It runs no chain stage and holds no line scratch. Clustering,
accumulation and tiny-polygon carriers each key off one input row whose own
bbox bounds it, so the row-group argument that makes ordinary features safe
covers them unchanged.

**The shard plan binds itself without a checksum.** `shards.json` carries a
`format` discriminator and version, a structural check that its ranges tile
the pivot zoom exactly (no gap, no overlap), and a per-part input binding
(path, row count, row-group count). It is small, human-readable JSON, so a
corrupted file fails the structure check rather than passing unnoticed; the
cut digest above is what ties it to the convert plan.

**`--plan-only` (#560, #600).** The coarse job's tiles are discarded in an
aggregate-into-fields handover build, where an external archive owns the
coarse zooms. `--plan-only` runs pass 1 and the assignment and stops, so the
plan is byte-identical to a full or capped coarse job's. Export-only flags are
tolerated and ignored rather than refused: the fingerprint covers convert
options only, so they cannot change the plan, and the plan-only line can stay
the coarse job's own line minus OUTPUT. They are still *validated* (a
`--tile-buffer` over the cap, a malformed `--tile-range`, a missing
`--keep-overview` directory, a `--feature-id`/`--feature-order` column that
`--exclude-property` drops) so mistakes surface before shards are queued. The
~72% of wall #560 cited was a share of a one-shot run, measured before #541
capped the coarse job's pass 2, so the saving on a current coarse job is
smaller. It does not lower the memory peak, which is pass 1 plus the
assignment either way.

**Coarse-job memory floor (#543, #549).** A 1.58-billion-row coarse job logged
`[rss] pass1 scan: 96836 MiB` right after the scan (≈64.3 B/row) and was
OOM-killed later, in the winner-grid wave
build, on a 192 GiB box; it ran on 360 GiB. The feature table was 64 B/row
then, and a budget priority table (40 B/feature, gone since #565) and several
levels' grids came on top. The table is 25–42 B/row now, and the assignment
adds up to about 40 B/row beside it (#930). The preflight prices the table
path at 42 B/row × 2.5, plus 42 B/row for each attribute that clusters sum
and 84 for category counts (#980), and refuses a run only for the 25 B/row
it cannot do without. No run at that scale has checked it.

The acceptance test is `crates/core/tests/shard_merge_parity.rs`: coarse + N
shards + one merge vs. a monolithic run, asserting pairwise-disjoint ids,
exact coverage, identical per-zoom counts and **byte-identical tile bodies**.
Counts alone would not do — a seam bug moves geometry between neighbouring
tiles while keeping every count the same.

## Known Divergences from Tippecanoe (overview pipeline)

Every divergence below has a measured footprint: `.github/workflows/e2e.yml`
runs `benchmarks/e2e/compare_tippecanoe.py` (#420) on every PR and nightly,
tiling the fixtures-v1 inputs with tylertoo (quality-matched: `--verbatim
--simplify-factor 1.0`) and pinned tippecanoe 2.79.0 under matched flags, and
gating the per-zoom tile / feature / distinct-id / vertex / byte ratios
against the bands in `benchmarks/e2e/tippecanoe_tolerances.toml`. The bands
are a ratchet: each carries the measured ratio and names the divergence that
explains it (sub-pixel handling, simplification units,
empty coarse tiles). Closing a divergence in this table moves a ratio and
therefore its band, in the same PR, with the new measurement in the comment.
`corpus/METRICS.md` §2 defines what is compared.

Counts do not show where a tile differs from the data. `benchmarks/visual/gate.py`
(#869) measures that: it tiles the same inputs with `--preset tippecanoe` and
with tippecanoe, scores each archive against the source (missing and added
polygon area, attribute match, line and point coverage, seams) and bands the
difference of the worst tiles in `benchmarks/visual/visual_tolerances.toml`.
It is run by hand, not in CI; `benchmarks/visual/README.md` has the method.

| Area | Our approach | Tippecanoe | Notes |
|------|--------------|------------|-------|
| Projection and snap (`world.rs`, #870) | A vertex snaps once, by floor, to a cell of an integer Web Mercator grid with at least two cells to a tile unit at the max zoom. The cell's centre then rounds to the tile unit, which equals rounding the position itself | Rounds to its 2^32 world, then rounds again to tile units (`projection.cpp`, `lonlat2tile`) | Functional parity, not byte parity: rounding twice moves a vertex that lies near a half tile unit by one unit. See [The geometry plane](#the-geometry-plane) |
| Generalization space | World-space, per **level**, stored in the file | Tile-space, per tile, at encode time | The core format difference: one overview file feeds several exports without generalizing again, and its source rows are SQL-queryable |
| Thinning cells and gates (`assign.rs`) | A cell-winner grid whose cells, like the visibility gates, are multiples of the level's GSD in Web Mercator metres, for every input CRS. A feature falls in the cell of its bbox centre | No thinning grid: features drop at a rate along the Mercator quadkey order | A cell covers the same share of a tile at every latitude, and so less ground towards the poles. The bbox centre needs no geometry decode |
| Per-feature layers (`tiles --layer-column`, #821) | The input is split by value and each layer is tiled on its own ladder, then merged as pyramid bands that share zooms (#385). Only oversized joins reread retained overviews and run one valve across all layers (#838). Gaps and merge targets stay within one layer of the tile | `tippecanoe.layer` features share one drop sequence, and the tile size limit applies to the whole tile across layers | The per-layer ladder is #385's design. A joint retry groups features by place and similar values within each layer. Layered builds support manual sharding and `--shards`; `--save-plan` and `--plan` share a directory of layer rows and plans (#839) |
| Joined tile caps (#838) | The caps apply to the joined tile. Source exports run their ordinary valves at every zoom. At shared zooms only the merge reports output tiles still over a cap, including still-compressed single-band copies. Gzip ISIZE is trusted for in-run source exports. Archive copies use stored length for writer accounting, and ISIZE only for the raw-cap warning: a copy is never changed, so a crafted trailer can at most hide or fake that warning. Oversized source joins are screened by ISIZE against the stored-deflate bound (a join can deflate worse than the sum of its parts), confirmed on joined bytes, then retried as the merge reaches each pending chunk through restricted wave reads and parallel encoding. Overview readers, columns, CRS and zoom ladders are resolved once per merge; the ordinary dense-partition memory budget sizes each wave from original per-tile member counts retained by the source export scans, priced by each overview's mean resident member bytes and summed across layers. Replacements are consumed and released before fitting the next wave. Valve counts include the original source exports, joint retries and archive-join drops; other repeated work is silent. If any band has no overview, oversized MVT joins drop features across layers using the export drop ranking. Features are ranked once (points by bit-reversed index for the search, so every prefix is nested and spread evenly). The first pass budgets cumulative feature bytes using the measured gzip/raw ratio, keeps at most three quarters of the features, and prunes changed-layer dictionaries; if that misses a cap, the ranked prefix is searched below it: one probe scaled by the measured overshoot, then bisection until the largest fitting count is within 1/16 of the smallest miss. Like the export valve, a tile gets at most `MAX_DROP_PASSES` (8) encode and gzip passes; the last falls to one feature when nothing has fit yet. A tile that still misses is written over the cap with a warning. Untouched layers keep their wire bytes. Unsupported joins and exhausted source valves keep tiles over a cap with a warning and one `TilesOverLimit` count per output tile. Drops report `ValveDropped` | One global gap stream across layers (`tile.cpp:1176-1195`); `tile-join.cpp:884` skips oversized archive joins | Joint retries group similar values within a layer and concatenate source sequences; gap-based scope predictions also stay within a layer. Archive joins drop features instead of skipping the tile, without re-clipping geometry. Pre-tiled MLT, undecodable MVT, and coverage-fill/variable-depth retries cannot be shrunk at merge. Fill and variable-depth exports keep their original valve. Overviews stay on disk only for bands that share zooms with a cap set. They are removed as soon as the merge ends. The layer-column disk preflight bounds their sum with the whole input's overview estimate |
| Shared borders (#450) | Opt-in `--no-simplification-of-shared-nodes` keeps junction pins and simplifies shared stretches identically; off by default, including under the tippecanoe preset. See `corpus/SWEEPS.md` for historical measurements | Opt-in `-pn` / `--no-simplification-of-shared-nodes` keeps junction nodes and simplifies shared stretches identically | The pin rule follows tippecanoe's `-ab` shared-edge rule: pin a vertex where a shared edge run ends, rather than every vertex two rings pass through. Vertices use exact f64 Web Mercator coordinates hashed to 64 bits, rather than tippecanoe's 32-bit world coordinates. A vertex-key collision can only add a pin; 32-bit neighbor tags can collide and miss a junction about once in 2^32 junctions. Records are sorted in memory; pins stay in a sorted array with a bucket directory. Tippecanoe external-sorts on disk; we warn and fall back to per-feature simplification past the memory budget. Each stretch between pins is simplified in one canonical direction; tippecanoe orients each Douglas-Peucker subproblem from its smaller endpoint and rounds distances to 1/16 tile unit. Both make shared stretches identical. We simplify once per level in Web Mercator metres at convert time, before the snap to the grid; tippecanoe simplifies each tile at encode time. With pins, an invalid candidate is kept for tile-space repair at export instead of retrying at a smaller tolerance, which would move only one side of a shared border |
| Simplification | RDP, tolerance = factor × level GSD, **cascading** by default (#218) with boolean-overlay validity repair (vertex-capped, #242) | `douglas_peucker` in tile pixel space | The finest level draws the source geometry, snapped to the grid; export defaults to lines-only simplification at factor 0.25; `--no-cascade` reverts to per-level eps-halving. The RDP kernel (`rdp_coords`, #575) is iterative like tippecanoe's, but keeps `geo`'s split rules: float distances compared in steps of `epsilon / 1024` (tippecanoe: integer tile coordinates rounded to 1/16), last-maximum tie-break in index order (tippecanoe: lexicographically smallest vertex, winding-independent), and the `INITIAL_MIN` floor of 2 per line / 4 per ring (tippecanoe: its `retain` count). Both split on a strict `> epsilon` |
| Max-zoom simplification (export, `--max-zoom-simplify-factor`) | Automatic default: lines at 0.25 × GSD, polygons off. The tippecanoe preset sets 0.25 for both. An explicit factor applies to both; `0` disables it. Verbatim tiles and pyramid bands default to `0` | Default `-S 1` simplifies lines and polygons at max zoom too; `-pS` / `--simplify-only-low-zooms` turns that off | Polygons stay off by default because per-feature simplification separates shared borders; with an explicit factor, `--no-simplification-of-shared-nodes` keeps them shared. Export simplifies once before clipping in GSD units; tippecanoe simplifies each clipped tile geometry in tile units. Variable-depth stop tiles carry the same simplified finest-level features. While tippecanoe can drop rings and tiny polygons at max zoom, tylertoo's finest-level pass removes vertices only, preserving original features, parts, and rings (including holes) that would collapse or be dropped under the tolerance, and keeping the original polygon if simplification remains invalid |
| Density drop rate | `--drop-rate 1.75`, budget anchored on the full canonical count `N` of the kinds it thins; thins **points only** by default (#745). Use `--drop-lines` or `--drop-polygons` to include lines or polygons | `-r`/`--drop-rate` 2.5, anchored on per-tile basezoom count; points only unless `--drop-lines` or `--drop-polygons` is set | Defaults differ; `--preset tippecanoe` sets 2.5. The geometric ladder and per-kind default match; the anchors differ (see `corpus/SWEEPS.md`, Decision 14) |
| Point tile target (#947) | `--drop-tile-target 4000`: a points-only budget keeps about this many points in a level's busiest tile, and every other tile keeps at least the same share (both looser with `--drop-gamma` above 1), so contrast stays and tile edges do not show | `-r` applies however few points a tile holds; `-rg`/`-rf` instead guess one rate from a feature count for the densest tile | Close to `-rf`, but set per level instead of as one rate; `--preset tippecanoe` sets 0. See `corpus/SWEEPS.md`, Decision 15 |
| Spatial fairness | `--drop-gamma` (default 1, a proportional cut like tippecanoe's plain rate drop) per super-cell allocation ∝ population^(1/γ) of everything the level keeps, the features coarser levels admitted included; a cell's newcomers get what its share leaves. The shares are summed in Z-order and rounded as they go, so a cell whose share is under one feature keeps one at that rate (#850) | gamma dot-dropping in dense areas; `-g 0` keeps every Nth feature along the quadkey order, carrying the remainder from feature to feature | Same idea, applied per super-cell so per-level totals are unchanged. The running total over Z-ordered cells is tippecanoe's carry at cell grain. A cell whose earlier survivors already pass its share keeps them, takes no newcomer, and the rest of the budget is shared again without it. A tile the budget would empty keeps one feature past the budget, as tippecanoe keeps each tile's first (`tile.cpp`); the tile is 8 × 8 super-cells, one tile only at the default `--gsd-base` |
| Density budget floor | No level's budget is under `MIN_DENSITY_LEVEL_FEATURES` = 256 features (`assign.rs`), so a level that 256 or fewer budgeted features reach is not thinned | The drop rate applies at any count | Small inputs keep every cell winner at every zoom; a level that small is already limited by cell-winner thinning, and a budget would only fight it |
| Sub-pixel polygons at coarse zooms | Placeholder squares by default since #745 (`CollapseMode::Auto`: an area-dithered 1×GSD square regardless of `--simplify-factor` (#745), #279, plus the #384 accumulator for polygons the gate and thinning remove, never for polygons the density budget drops (#875); a representative Point under an entry-zoom ladder, #364); `--collapse` → Point (spec §7.5), `--no-collapse` → drop | Tiny-polygon reduction ON by default: accumulates dropped area serially per tile, emits placeholder squares | Accumulated per 32×GSD patch of the level, independent of tiles; see `docs/reference/tuning.md#collapse-and-representation`. tippecanoe rate-drops tiny polygons before reduction (tile.cpp:1966-1972, 2156-2163), so under `--drop-polygons` its squares thin with the rate; ours do not, since the thinned squares leave coarse zooms blank on dense small-polygon data (#875) |
| Collapse-square placement and area | Contributions are clamped to a placeholder per rejected polygon; carriers use the polygon's representative point. The square side is independent of simplification, floored at a tile unit using `DEFAULT_EXTENT` | Accumulates only tiny rings per tile, placing squares at the first ring vertex with a side in tile units | Overview levels have no tile scope. A nonstandard export extent changes the floor's size in encoded units. Leftover patch area is dithered into another carrier |
| Entry-zoom ladders | Entry zooms can be explicit or derived from a magnitude column | Per-feature `tippecanoe.minzoom` | The magnitude ladder derives successive entry zooms from column values |
| Per-zoom-band representation (#317) | `--representation "0-7:point,8-14:geom"` (or `…:square`): one run, one archive, representation switches per zoom band; point bands bypass the polygon visibility gate and thin on the point grid | `--convert-polygons-to-label-points` applies at EVERY zoom and emits one label point per intersecting tile; zoom-banded representation needs two tilesets merged with `tile-join` | Overview levels are tile-free, so a per-tile label point is not representable; we emit one deterministic per-feature centroid and the band replaces the two-archive merge. Point flavor: centroid (with bbox-center → first-vertex fallbacks), matching the existing `--collapse` path; planetiler exposes centroid / point-on-surface / innermost-point per layer, tippecanoe leaves the label-point flavor unspecified |
| Point clustering | Winner **keeps its own geometry** and absorbs cell losers into `point_count` | Cluster centroid is the mean position | Deliberate: anchor stays a real feature; deterministic |
| Line continuity | Coalescing chains same-class segments into strokes *before* gates/thinning | `--coalesce`-family merges at tile encode time | Chains continue through junctions up to 60 degrees from straight by default (Decision 14) |
| Tile-size control (export, #745, #939) | Both valves remeasure until the tile fits the raw (`--max-tile-size`) and gzip (`--max-compressed-tile-size`, `-M`) caps. Without a scope floor, a tile under the caps is unchanged. `--size-valve merge` (default) joins nearby lines and polygons with similar column values. A join costs the area that changes times how far the values are apart; an area that shows another feature after the join counts as two columns' difference. The cheapest joins go first, wherever they are in the tile, so large shapes and shapes overlapping a different value stay separate as far as room allows. Each group keeps the ID, all columns and the draw position of one member, usually the one that shows most. Joining saves tags without erasing borders; touching polygons share a feature only when their border is dissolved. If joining is insufficient, polygons are unioned with neighbors by the same cost, on a coarser grid if outlines alone are over the cap. A tile that ends well under its cap is joined again, less. Points and joined features share the room; features are dropped if the tile still does not fit. Points never join; point tiles always use dropping. `--size-valve drop` preserves each survivor's shape, ID and columns. Polygons thin evenly with a size bias; lines favor long connected roads, two in three across the tile and one within its parts; points thin evenly by rank | `--coalesce-densest-as-needed` raises a gap threshold, merges into the preceding feature and keeps its columns. The largest `mingap` any tile needs is applied to the whole zoom, which is rebuilt. `--drop-smallest-as-needed` drops below one size, emptying places of small shapes, without considering road connectivity | The goal is visual fidelity, not byte parity. `coalesce_valve::Alike` weighs what shows and the column values instead of gaps: over 236 pairs of column and zoom, the share of drawn area with a wrong class in tiles over the cap fell from 20.5% to 6.1% on average, and rose in 5, by at most 0.4 points. Numbers and dates compare by rank; a text column that hardly repeats a value counts a quarter, as it names features more than kinds. One member still supplies all values, so a shape can show a similar neighbor's class; more columns, especially unrelated ones, make each value less exact. There is no export-side `--accumulate-attribute`. Large and overlapping shapes are protected because changing their values or draw position affects more area. Joining non-touching polygons first saves tags while retaining outlines; tippecanoe unions every merge. `drop_order::DropOrder` ranks polygons by rank divided by squared size, with one in 128 ranked without the size bias so places of tiny shapes retain some. It ranks lines by the length of their connected road times its mean line length to the power 1.5, as short lines take more bytes, and spreads selection across the tile: kept road pieces mostly connect. All geometry kinds lose the same share. Dropping preserves values but makes map counts and areas too low. Merge groups and drop order use only the tile's own features, giving the same decisions across thread counts and shards; tippecanoe measures from the previous feature of the whole layer (`serial.cpp`), which a shard may not have read (#854). The scan still predicts scope floors from input-order gaps; `joined_by_floor` translates a floor to a count to save, not merge partners. See the size-valve reach row for neighboring floors. After joining and dissolving are exhausted, unmerged features can be dropped, then the grid is halved to 512 (or the requested extent if smaller), then whole merged features can be dropped. Merges are never split back into sources. Only a lone feature still over the cap is written over it, with a warning. Tippecanoe exits when its as-needed merge cannot progress; its separate detail loop reaches 128. Both drop loops apply tippecanoe's 0.8 margin from the second cut on, where tippecanoe applies it from the first, so a tile that fits after one cut keeps its bytes (`valve::drop_keep`). On a reduced grid tippecanoe rounds each coordinate to the nearest line; a coordinate midway goes the same way in every feature here, but the other way where that closes a gap one unit wide along an edge of 6 units or more, which would show if it widened (`mvt/drawn.rs`, `rescale`). Reduced grids are written at twice their resolution except at the floor (`mvt/drawn.rs`); fill on the old grid is shed. The default 500K compressed cap matches tippecanoe; the additional 2M raw cap bounds what clients decode, since polygons can compress 4:1 or more (#761). The build prints one line with the features joined and left out, each counted once in every tile that has it, and ways to keep more: raise the caps, exclude columns, or defer them with `--property-min-zoom` |
| Coarse-zoom coverage fill (export, `--coverage-fill`, #750) | Opt-in. Before the export writes a tile, a pre-pass reads the finest level once, clips its polygons into the tiles one zoom below, and builds every coarser tile's fill up the zooms: shapes unioned where they touch, simplified at 4 tile pixels (one GSD at the default `--gsd-base`), the area Douglas–Peucker shaves or collapses returned as grid-aligned squares. Each tile draws its fill under its own features, one fill feature per feature it joins (smallest containing bbox, else nearest), carrying that feature's id and tags, so ids repeat within a tile and a dissolved piece carries one feature's tags. The size valve fits the tile's own features first, as without a fill; the fill then takes only the room left, at most about a quarter of the size cap (smallest pieces shed first), so it never makes the valve merge or drop a real feature. The finest level's geometry is held in memory, outside the export's RAM budget. A sharded build's coarse job (`--zoom-ceiling`) builds it from the finest level, which `tiles --shard coarse` then keeps in its intermediate (#771); data shards (`--tile-range`) skip it | `--coalesce-densest-as-needed` appends the raw geometry of each coalesced feature to the previous kept feature (`tile.cpp`, before `reduce_tiny_poly`), only in tiles over the size limit, and unions it there | Closes the #750 holes in dense coverages (NZ Auckland z8: 28.5% missing → 0.0%, tippecanoe 5.7%) for +17% end to end on NZ and +10% on Madagascar (#760's harness). On scattered sub-pixel fields (FTW Moldova) it halves the missing area but adds over-drawn area (#762); tippecanoe cannot tile that input at all |
| Size-valve reach (export, `--valve-scope`, `--valve-max-step`, #768) | Default `smooth`. The export scan tallies, per tile and in input order, its member count and, past 1,023 members, a histogram of each member's gap to the tile's previous member (`valve_predict.rs`); the histogram only under `merge` and only for a tile with a non-point member (a point tile is priced from its count and sample alone; under `drop` a non-point tile gets no floor); the state is checked against the scan's memory budget after every batch, and over it is dropped with one `ValveFloorsShed` warning, naming the scope asked for, and the export runs as `tile`. After the scan each dense tile is priced by a real encode of a sample of its own members, a chunk of tiles at a time within the budget; a tile whose first sample prices nothing draws a larger one. A non-point tile's predicted need is a gap quantile (merge floors), converted by `joined_by_floor` to a count to save through groups of similar values; a point tile's, under either valve, is a share to keep, stored as `KEEP_ALL / share` (drop floors), so point layers fade under the default `merge` too. One fade rule then sets the two floor maps (`floors`): each tile's own need, and each need times `1 / --valve-max-step` a Chebyshev ring at the same zoom, the largest where they overlap, on every tile in reach, tiles that fit included; x wraps across the antimeridian, y stops at the poles. The encoder reads a tile's floor by its kind (`TileFloor`), and `oversized_tiles` counts only a tile whose own need is over its caps. A need reaches out while its faded value still thins (above keep-all, or one squared grid unit for a merge gap), at most `MAX_RINGS` = 8 rings; a need that would still thin there fades at the even, steeper factor that reaches the no-op floor at ring 9, so the reach never ends in a cliff. The floors map is capped at what the budget's room holds (`FLOOR_ENTRY_BYTES` a floor) and stays reserved for the export; past the cap the export runs as `tile`. The encoder applies a floor before the first encode whatever the scope: `merge_to_fit` starts its ladder at it; the drop valve keeps the floor's share of the tile's points by count, best-ranked first (`kept_at_floor`), then the ladder holds the cap; a count, not a rank threshold, so a tile whose input rows have gaps (a `--filter`, a `--bbox`) still keeps its share. A point's rank is its input row bit-reversed (`point_rank`): convert's pass 2 writes each row's input position (`input_row`; from the footers, so a shard numbers it as the whole build does), and the ladder too keeps the k best-ranked points, so a larger share keeps a superset in any tile or zoom and tiles at one share agree along their edges. `zoom` gives every tile of a zoom the largest need predicted there (for points the smallest share). Every input is the tile's own rows, so a data shard predicts the floors the unsharded build does, given that it reads `MAX_RINGS + 1` pivot tiles past its range (`SHARD_READ_MARGIN_TILES`, a compile-time check; a `tiles` shard whose export predicts no floors, `tile` or no cap, reads the two-tile `SHARD_BUFFER_MARGIN_TILES`); sharded output is byte-identical under either valve. `zoom` needs the whole zoom: a data shard or `--tile-range` refuses it before any I/O. `pyramid`'s archive-only joins have no input rows and rank by bit-reversed position in the joined tile | `--coalesce-densest-as-needed` and `--drop-densest-as-needed` keep one `mingap` per zoom: a tile too big raises it and the zoom is rebuilt at the largest any tile needed (`tile.cpp`, `traverse_zooms`), so sparse tiles beside a dense one thin too. Points carry a fixed drop sequence, so a point kept at one zoom is kept at the next. `zoom` is the one-threshold rule, from predicted needs in one pass, and `--preset tippecanoe` sets it; the rank is the fixed sequence | `zoom` thins a whole zoom to its densest tile; `smooth` bounds the density step between neighbours instead and keeps detail away from the dense tiles. `tile` thins each tile on its own (by rank since #768, so not byte-identical to before). Measured on 1.8M French points (`--preset tippecanoe --size-valve drop --max-compressed-tile-size 1500000`, step = p95 \|ln kept-share ratio\| between neighbouring tiles; kept = points in tile): z3–z6 steps `tile` 2.60/3.66/2.86/1.25, `smooth` 2 0.70/0.70/0.69/0.69, `smooth` 1.25 0.42/0.43/0.32/0.26 (needs past 1.25^9 fade steeper), `zoom` ≤ 0.03; z3–z6 points kept 88.7k/107k/242k/591k, 49.7k/46.9k/153k/477k, 45.0k/42.6k/122k/248k, 39.9k/37.6k/100k/170k; z3→z4 nesting 0.05 before the rank, 0.93–0.96 after. Under the default merge (flags minus the preset and `--size-valve drop`) point tiles take the drop floors too: z3–z6 steps `tile` 2.33/3.72/3.14/1.45 → `smooth` 0.70/0.70/0.70/0.69, kept 63.1k/78.6k/167k/399k → 32.8k/31.1k/105k/321k; on world points z3 kept 338k → 109k. On 4.5M world points the z3 kept points are 502k (`tile`), 159k (`smooth` 2), 112k (1.25), 63k (`zoom`). On NZ Parcels (merge) the z5–z8 steps go 2.30/3.46/3.71/3.01 → 1.22/1.08/2.51/2.65 and on Moldova z7–z8 3.40/3.55 → 2.56/2.62, within 0.11 of the earlier one-ring rule (1.22/0.97/2.42/2.60 and 2.56/2.59): the steeper fade that ends a large merge need within the reach gives a little back; drawn share and edge gap unchanged; no tile over a cap in any run. The wider shard margin reads 27% more rows (22% more row groups) on world points cut into 8 z6 shards and nothing more on a regional input; single-thread output is byte-identical to the default on NZ, Moldova and France. Wall time `tile` → `smooth` (median of 3): NZ 20.1 → 22.6 s (1.12×), Moldova 2.83 → 2.87 s, France points 33.3 → 11.9 s under drop and 32.9 → 11.9 s under the default merge (floors before the first encode skip the ladder); one run each: Overture segments 19.3 → 20.6 s, buildings 2.19 → 2.23 s, Mato Grosso 27.2 → 26.9 s, Madagascar 1.09 → 1.11 s; peak RSS within 3% (France 18% lower). Open: merge steps gained up to 0.11 from the steeper fade; a separate merge factor or reach could take it back |
| Dense single tile (export, #665) | A partition is at least one whole tile, and all its members are collected, then MVT-encoded, before the size valve runs. A level whose densest tile is estimated past **all** of the machine's memory (`member_resident_bytes`: `2 × stored row bytes + 224 B + 120 B per property`, calibrated on six 2M-point shapes (property price refitted for packed rows, #874)) is refused after the scan by `check_levels_fit` with `ExportError::TileExceedsMemory`, naming the tile and what to change. The figure is probed fresh, without `memory.high`, and only `MemAvailable` or a cgroup `memory.max` refuses: the `TYLERTOO_AUTO_MEM_LIMIT_BYTES` override, or `TYLERTOO_SKIP_MEMORY_PREFLIGHT`, only warns. It prices the tile, not the partition, because a partition of many small tiles holds clipped pieces far smaller than the whole stored rows the estimate charges. The #311 wave guard prices members as they wait, packed (`MemberPrice`), and only the tiles that may encode at once at the full figure; it can narrow a wave down to 1 | `write_tile` stops adding features to a tile once it passes the feature limit (`-M`, default 200,000) or the byte limit, and retries the tile at a lower fraction, so a tile's resident features stay bounded (cited from memory; the source is not vendored) | Only reachable with thinning off (`--verbatim`), where the z0 tile holds every feature: tylertoo's own density budget keeps coarse tiles small. Refusing, rather than streaming the tile, keeps the archive byte-identical; a bounded-memory dense-tile encode is #711 |
| Polygon clipping (export) | Sutherland–Hodgman in f64 Web Mercator world units, gated: a ring the O(n) checks or the shared box-pair sweep (`box_pairs.rs`, #832) call non-simple, or an S-H result with a boundary bridge (unless the #239 fast path applies), goes to the direct `i_overlay` 9 instead (`clip.rs` → `ioverlay_clip.rs`); lines clip on that same `i_overlay` (#435); after tile quantization the #383 repair runs on it too. Evaluated against wagyu-rs in #205 and kept (decision record below) | Sutherland–Hodgman in integer tile coords, then a wagyu positive-fill union of every polygon after snapping (`tile.cpp`) | Same clip algorithm, different coordinate space and a different cleanup engine. Fully-inside fast path is gated on a bbox over EVERY ring (#205): `geo`'s `Polygon::bounding_rect` is exterior-only, and an interior ring outside its exterior used to ride the fast path into the tile unclipped |
| Tile buffer cap and extent validation (export, #433) | `--tile-buffer` is capped at `MAX_TILE_BUFFER_PX` = 256 (one full tile width) and `extent` must be positive (non-power-of-two warns), both checked by `ExportOptions::validate` before any I/O; `decode` refuses a layer declaring `extent: 0` | `--buffer` has no documented upper bound; the extent is set as a power of two through `-d`/`-D`/`-m` detail bits, so zero is unreachable there | A buffer past one tile width has no output that is not reachable below it, and since the buffer is what makes a feature belong to more than one tile, an unbounded one is an `O(features × tiles)` blow-up (`--tile-buffer 100000` ≈ 390 tile widths). `extent = 0` quantizes everything to the origin and writes a layer every consumer divides by. The sharded read-pruning margin (two pivot tiles = 512 px, #498) is wider than the cap, and a `const` assertion in `shard.rs` keeps it so; `ExportError::TileBufferTooWideForShard` is retained for API compatibility but no longer raised |
| Untileable input (#429) | Pass 1 tallies, in ONE traversal of the feature bboxes, the #188 antimeridian suspects plus two losses: features outside the declared CRS's coordinate range (`bbox_out_of_crs_range`; for EPSG:3857, `x` past ±3 × 20,037,508.34 m or `y` past ±44,927,335.43 m, latitude 89.9) and features wholly outside the Web Mercator tiling domain (latitude beyond ±85.05°, or `y` beyond ±20,037,508.34 m, `bbox_unprojectable`). Both land on `ConvertReport` (`out_of_range_features`, `unprojectable_features`), each warns once, and when together they account for **≥99%** of the input the convert FAILS with `ConvertError::AllFeaturesOutOfRange` instead of writing an empty archive | No CRS gate: GeoJSON is lon/lat by contract, so out-of-range coordinates are clamped or dropped at projection time and a wrong-CRS input yields an empty tileset with exit 0 | The counts are taken at the END OF PASS 1 rather than at the end of convert: pass 1 already holds every feature bbox, so failing there costs no second pass and leaves no half-written overview behind. The gate is a share, not exactly 100%, because a million-row wrong-CRS file with a dozen `POINT(0 0)` placeholder rows would otherwise sail through. The two losses are counted (and worded) separately because their fixes differ: a reprojection for the first, nothing at all for the second — Mercator does not reach the poles. The projected-CRS diagnosis and its `gpio convert reproject` hint are gated on coordinate MAGNITUDE (any offending coordinate above 1000 in absolute value), so one stray longitude just past the wrap gets neutral wording rather than an accusation about the whole file. Longitude counts as out of range only past ±540°: export wraps anything closer (#342), so a 0–360°-convention file converts and tiles. Features past ±180° but within the wrap are counted separately as `wrapped_features` (#644), with one `log::info!` naming the first rows, and never join the gate: wrapped data is valid input, but a projected file labeled lon/lat with `|x| ≤ 540` looks the same, so it is reported rather than hidden |
| Polygon validity after tile quantization (export, #383, #748) | One owner, `mvt::tile_polygon::finalize_polygons`, called by `encode_tile_polygons`, the only producer of polygon commands (plain encode, merge valve, coverage fill, placeholder squares, `--verbatim`). It checks the whole feature as one OGC MultiPolygon with exact integer tests (GEOS's `IsValidOp` rules: ring simplicity, rings or parts crossing or sharing an edge stretch, crossing at a shared vertex, hole outside its shell, nested holes, nested shells, disconnected interior); a valid feature goes out exactly as snapped. Invalid original rings go to an `i_overlay` i32 union under `FillRule::Positive` with OGC extraction and holes re-bound to the smallest containing shell. A half-unit working grid preserves small lobes until rounding; a still-invalid result goes through the same kernel on the final grid. Zero-shoelace rings first resolve their `NonZero` fill, then take their exterior/hole role in the positive-fill union. Multipolygon parts that interact (by the same check, pairwise) are unioned the same way first, cached across valve passes. A feature still invalid after repair is counted through per-run diagnostics | wagyu `fill_type_positive` union on every polygon after snapping (`clip.cpp` `clean_or_clip_poly`), unconditionally | Positive fill only runs on features the check rejects, so the common case is one check. DIVERGENCE FROM TIPPECANOE: zero-shoelace crossing rings have no net winding to normalize; retain both lobes under nonzero fill before applying their role, making repair independent of ring direction and starting vertex. Nonzero-area rings retain the positive-fill semantics. The strict invariant matrix (`run_e2e.py --invariants`) holds 0 invalid polygons on every fixture and setting |
| PMTiles header zoom range (export, #529/#522/#554) | Header `min_zoom`/`max_zoom` = the zooms that actually hold tiles; a wider requested range (`--min-zoom 0` over levels that generalized to nothing, a pyramid band's declared range, a shard set's union) lives only in `vector_layers[].minzoom`/`maxzoom` | Stamps the requested `-Z`/`-z` range in the header even when the coarse zooms are empty (golden `tests/fixtures/golden/open-buildings.pmtiles`: header z0..z10) | `go-pmtiles verify` rejects a header wider than the directory ("header MinZoom does not match min tile z"). Renderers that build TileJSON from the header (the pmtiles JS `getTileJson`) therefore see the narrower range; `vector_layers` zooms are informational to them. Acceptable: the empty zooms render identically (nothing either way), and an honest `maxzoom` lets MapLibre overzoom from the deepest real tile instead of requesting empty ones. `merge` and the pyramid band check read the declared range as header ∪ `vector_layers` so tylertoo's own archives keep round-tripping |
| `--max-zoom auto` (#444) — inspired by `-zg`, not a port | Default for `tiles`, Python `convert()`, and Rust `TilesOptions::default()`, with a z16 cap. An entry zoom, representation bands, a magnitude ladder, a tile range, `--preset tippecanoe`, and sharded builds keep 14 when max zoom is unset. Explicit GSD levels use no max zoom. `overview` and Rust `ConvertOptions::default()` keep their fixed zoom of 6. `overview::auto_zoom` (`MaxZoom::resolve`): a deterministic systematic sample of at most 200k rows (`AUTO_ZOOM_SAMPLE_CAP`) from the row groups `--bbox`/`--filter` select, each sampled row's bbox read from the file's f64 bbox covering struct when one is declared (#693 — only that column is projected; no geometry bytes touched) or else from the GeoArrow scalar (no `geo::Geometry` conversion; non-sampled rows are never converted), then the per-feature bbox/filter tests. Signals, in Web Mercator meters (lon/lat input is projected first): the **median bbox diagonal** over features with a positive extent, and the **10th percentile** of Morton-order gaps between distinct centers (× `sqrt(sample fraction)` for subsample thinning). `resolvable = min(...)`; the zoom is the finest whose **256 px** tile pixel is ≤ `resolvable / 2`, clamped to `[min_zoom, 16]` (`auto:N`, #793, lowers the upper bound to `N`; `N` above 16 changes nothing, above 30 or below `min_zoom` is rejected by validation). With no signal, `tiles` / `convert()` warn and use 14; `overview --max-zoom auto` still returns `ConvertError::AutoZoomNoSignal`; `min_zoom > 16` → `AutoZoomMinAboveCeiling`. That zoom is the **estimate**, and two rules can only deepen it, under the same upper bound: z10 (`AUTO_MIN_DETAIL_ZOOM`), and the 4096-unit grid step ≤ half the 25th-percentile gap between consecutive vertices. A z12 minimum with no vertex rule was measured and rejected: it drew nearly the same map up to z15 and made the deepened archives 1.8 to 2.8 times larger. When a rule deepens the pick, thinning keeps counting from the estimate (`ConvertOptions::thinning_base_zoom`), as tippecanoe's drop rate counts from its base zoom (`-B`, which `-Bg --smallest-maximum-zoom-guess` sets to the guessed zoom while the archive goes deeper) rather than from `-z`: zooms below the estimate select the features they did before, and every zoom from the estimate down keeps what the estimate keeps, each feature as its own row: lines are not coalesced there, and simplification removes vertices only, never a feature, part or ring (a point or square `--representation` band still represents polygons its own way). A polygon under one GSD² is drawn from the source there, because its few simplified vertices can round to a line in the tile grid (a polygon under a few square tile units can still round away, as it does at the same explicit `--max-zoom`) | `-zg` (`main.cpp`, the `guess_maxzoom` block, ~L2278–2440): sorts features by a 32-bit quadkey index and takes the log of consecutive **index deltas** (Welford mean/σ), `nearby = exp(mean − 1.5σ)` converted to "feet" empirically (`sqrt(nearby) / 33`), halved ("one zoom level beyond"); lines/polygons add the **geometric mean of intra-feature vertex spacing / 8** (`want2 = exp(dist_sum / dist_count) / 8`), which only raises the zoom. Both resolve at the full **4096-unit** tile extent: `ceil(log2(360 / want_deg) − full_detail)`, `full_detail = 12`; capped at `32 − full_detail` (z20). With no distinct locations and no vertex spacing it exits: "Can't guess maxzoom (-zg) without at least two distinct feature locations" (unless `--smallest-maximum-zoom-guess`) | Every measurement differs, deliberately. (1) Resolution: tippecanoe resolves `want` at 4096 units/tile, which lands 4 zooms finer than resolving the same distance at 256 px; that is what makes `-zg` archives famously deep. We resolve "half the typical detail" at 256 px for the estimate, which is the zoom a feature is legible at, and cap at z16 rather than z20. The vertex rule then uses the 4096-unit grid, as `-zg` does. (2) Extent vs vertex spacing: a median bbox diagonal is one scalar per feature from the sampled bbox, while vertex spacing needs coordinates, so it is measured on a bounded sample: at most 8 row groups and 20k features, with the same bound under `--bbox`, `--filter` and `--mask`, never for a points-only input, or when the estimate is already at the upper bound. The added cost is one read of those row groups' geometry column. A percentile replaces tippecanoe's geometric mean, which a few long segments pull up. Median + positive-only extents keep points from zeroing the estimate (mixed inputs). (3) Spacing: a percentile of real Morton-ordered center gaps in meters instead of log index deltas and an empirical feet conversion. (4) Footer-only statistics (whole-file bbox + row count) were measured and rejected: on `open-buildings` they imply ~566 m spacing vs a ~28 m median building, a >20× error from how populated the bbox is. (5) Estimated before the conversion rather than from pass 1's own bbox scan, so `LevelPlan`/`check_zoom_ceiling` (#371) keep a concrete zoom. The conversion (or the tiles facade) estimates over the source it then converts (`ConvertOptions::auto_max_zoom`, #788), and a remote sample is staged before it is read, so the passes reuse the staged chunks; the cost is one extra read of ONE column of the selected row groups (bounded conversion, not bounded I/O): on covered input (#693) the bbox covering struct — a few percent of the geometry column's bytes, so a remote estimate no longer pre-reads the dominant column — else the geometry column. An f32 covering (spec-legal, Overture-style) is NOT used: its rounded bounds are not bit-identical to the geometry-derived f64 bboxes and could move a marginal zoom, so the covering fast path requires all four fields `f64` (what gpio writes) and anything else keeps the geometry path; null covering values skip the row exactly as null geometries do (the spec ties the two), and an INVERTED envelope (`xmin > xmax`, the spec's antimeridian wraparound form) is SWAPPED rather than skipped: the geometry path has no inverted case, since `BboxAcc` is a min/max over the coordinates and so yields exactly that planar envelope, and skipping would drop the row from one path only — a Fiji- or Chukotka-only extract where every feature crosses would then sample nothing and fail on a file the geometry path reads fine. A declared covering that turns out to be unusable in the DATA (every sampled value null — a struct column built from a schema template and never populated — or a child whose physical type is not `f64`) warns and re-samples the geometry column instead of failing, so a broken sidecar cannot turn a working `auto` into an `AutoZoomNoSignal` whose message blames distinct locations; the retry is bounded by the same 200k-row cap. Both paths are pure functions of the same f64 bboxes and resolve identical zooms, pinned by `covering_path_matches_the_geometry_path_bit_for_bit`. Estimates: madagascar-adm4 z8 (chosen: z12, by vertex spacing), road-detections z13, open-buildings z14 (pinned in `real_fixtures_choose_pinned_zooms`) |
| GeometryCollections (export, #431) | Split at MVT encode (`LayerBuilder::add_feature`) into at most three single-type features per tile — one `MultiPolygon`, one `MultiLineString`, one `MultiPoint` — with the collection's id and tags; nested collections flatten; `Line`/`Rect`/`Triangle` encode as line/polygon. Whatever still encodes to nothing is counted — `encode_dropped_features` (nothing to encode: empty geometry or collection; warned about) and `encode_quantized_features` (collapsed at the tile extent; expected, informational) | Splits a GeoJSON `GeometryCollection` at **read** time into one feature **per member** with the same id and properties (`read_json.cpp`, `serialize_geojson_feature`; cited from memory — the tippecanoe source is not vendored here) | Grouping by kind emits fewer features and shares a `--feature-id` across at most three of them instead of one per member; the rendered content is the same. Splitting at encode rather than at read keeps the overview file's `GeometryCollection` rows intact (the convert already carries them through, `hostile.rs::geometry_collection_passes_through`) |
| Stable MVT feature ids (export, `--feature-id`, #443) | Only integer (`Int8`..`Int64`, `UInt8`..`UInt64`) and `DECIMAL(p,0)` columns are accepted; strings, floats, scaled decimals and dictionary-encoded columns are rejected at resolution. Every row of the overview file is checked **up front, before the output is created**, in one column-projected read that skips row groups whose Parquet statistics prove validity (zero nulls, non-negative min); a null, negative or >`u64::MAX` value is `ExportError::InvalidFeatureId` naming the input row, from 0, and the coarsest level that draws it. Also rejected: the `--feature-order` column and any `--accumulate-attribute` column (from the file's clustering provenance at export; from the flags on `tiles` before the convert). Aggregates: a cluster carries its representative's id, a coalesced chain its highest-priority member's, a #384 carrier its own; duplicates are not checked | `--use-attribute-for-id` accepts any numeric attribute, parsing numeric strings and integral doubles; it only *warns* on a non-numeric or fractional id, and a numeric string with a leading `-` goes through `strtoull`, whose two's-complement reinterpretation is accepted whenever printing it back reproduces the input (`serial.cpp`), so `"-5"` silently becomes id `18446744073709551611` | Issue #443 asks for hard errors instead of that silent reinterpretation. Strings are not parsed because the common string id (Overture GERS) has no lossless `u64` form, and a float column's integrality is a per-value accident: cast or hash to an integer with `gpio`/DuckDB first. Matched: the column is moved to the feature id and never *also* published as a property (mapbox/tippecanoe#738), independent of `--include-property`/`--exclude-property` naming it. The no-flag default emits no id at all, as tippecanoe does (#443). `tiles`, `export-pmtiles`, `pyramid` and the matching Python functions all take it (#779) |
| Nested and unsupported property columns (export, #434) | `Struct`/`List`/`LargeList`/`FixedSizeList`/`Map` columns are exported as one JSON string per row (`packed_props::arrow`, written straight into the row buffer), advertised as `String` in `vector_layers.fields`; leaves use the scalar rules (temporal → ISO 8601 string, decimal → number, non-finite float → `null`), a leaf with no rule renders as JSON `null`, a null row carries no property, a `Map` with non-string keys becomes `[[k, v], ...]`. `Dictionary<_, T>` is unwrapped to `T` with one `arrow_cast` pass. `Binary`/`LargeBinary`/`FixedSizeBinary` (and a named-zone `Timestamp`) are dropped: one `log::warn!` per column per export from `resolve_export_columns`, the column listed in `ExportReport::skipped_property_columns`, and `--include-property` naming it is `ExportError::UnsupportedProperty` rather than "unknown". The writer's own bbox covering struct is neither exported nor warned about. `property_columns`, `field_metadata` and the extraction arms gate on the single `is_exportable` predicate | `stringify_value` (`read_json.cpp`, v2.80.0) turns any JSON object or array attribute into an `mvt_string` holding its `json_stringify` text, unconditionally; GeoJSON has no binary or temporal type, so tippecanoe has no dropped-column path and no warning | Matched on the convention (nested → JSON string, the Overture `names`/`sources` case). Divergences: (1) tippecanoe re-serializes the input's JSON text, so member order and number spelling are the parser's; ours are Arrow's field order and serde_json's rendering (`1.5`, not `1.50`), and a nested `NaN` is `null` since JSON has no NaN. (2) Binary is dropped rather than base64-encoded: the issue asks for a warning, not an encoding, and a base64 string a client cannot tell from text is a worse default than a loud omission (`gpio`/DuckDB can hex or base64 it explicitly). (3) The warning and the report entry are ours; tippecanoe cannot lose a column this way. Not JSON-stringified: `Union`, `RunEndEncoded`, `Utf8View`/`BinaryView`, `Float16`, `Interval`/`Duration`, which parquet does not produce on the overview path; they fall into the dropped-and-warned bucket |
| `-q`/`--quiet` (CLI, #452) | Caps logging at WARN, over `RUST_LOG` too, and silences the status and summary lines of the subcommands that write files. Warnings and errors still print, and so does what `stats` and `validate` print, since that is their result. `-q` with `tiles -v` is a usage error | `-q`/`--quiet`: "Work quietly instead of reporting progress or warning messages", so warnings are silenced too | Warnings stay because several of ours report data loss (features out of the CRS range, skipped property columns, an unbalanced shard plan) that a quiet batch run should still surface |
| Publication metadata (`name`/`description`/`attribution`; export, `merge`, `pyramid`) | `TilesetMetadata` (`pmtiles_metadata.rs`): an unset field is left out of the archive; `Some("")` writes an empty string. Composed archives resolve each field separately (`MetadataCollector`): an explicit value wins, `""` included; one inherited name or description is kept, and differing ones are left out with a warning (`MergeReport`/`PyramidReport::metadata_conflicts`, printed with `!`); a non-string inherited field is ignored with a warning; every distinct inherited credit is kept, sorted by Rust string order and joined with `" \| "`. Tile-less shard inputs count too, and inputs whose metadata does not decode are listed (`inputs_without_metadata`/`bands_without_metadata`). Inherited values are logged at `info` with the input that carried them. Resolved before any tile is copied or source band tiled; `pyramid`'s GeoParquet bands contribute nothing (`PyramidOptions::export.metadata` is ignored) | `-n` defaults to the output path and `-N` to the resolved name (`main.cpp` ~L3834, `make_metadata` in `mbtiles.cpp` ~L671), so `-n` alone writes the name as the description too; `-A` has no default. `tile-join` keeps the last input's attribution and description, joins differing names with `" + "`, and applies an override only when it is non-empty (`tile-join.cpp`, ~L1220) | Leaving fields unset keeps metadata-free output byte-identical to before. Keeping every credit means a composed map credits every source. Leaving out a name the inputs disagree on avoids order-dependent output from shard or band order without failing a merge that worked before this feature: tippecanoe archives always carry differing filename-derived names. An empty override is the only way to clear an inherited credit. Credit order is input-order independent, and an already-joined credit is not split, so nested merges can repeat a source's name in the joined string |
| Variable-depth pyramid: precision (export, `--generate-variable-depth-tile-pyramid`, #803) | A stopped tile at zoom z keeps the canonical (finest) level's grid: extent `4096 << (M − z)`, world `M + 12` bits (26 at z14). A candidate whose buffered tile would pass the ±2^24 coordinate clamp at that extent is not probed | Probes and writes stopped tiles on its fixed world-30 grid | A stopped tile draws exactly what the canonical tiles under it would, so overzooming it matches the deeper archive. Coarser than tippecanoe's when M < 18 |
| Variable-depth pyramid: when a tile stops (#803) | The canonical level's members under the tile, encoded with no valve, must fit both byte caps (`--max-tile-size` raw, `--max-compressed-tile-size` gzip); there is no feature-count cap. A tile that would need the valve descends | Stops when the full-detail tile fits its caps (500 KB compressed, 200,000 features) without dropping | Same idea, our caps |
| Variable-depth pyramid: stop rule A′ (#803) | A tile may stop only if every coarser level agrees with the canonical one under it: equal point counts and no clustered point (`point_count > 1`) in the buffered tile at every level, and no line or polygon whose entry rung is below the tile's zoom. A blocked tile blocks its ancestors | No such check: it stops on size alone | Stricter: our levels cluster and thin across tile boundaries (a cluster's winner absorbs points from neighboring tiles), so a coarse tile can fit while its levels still differ from the canonical one; stopping there would draw, at the coarse zoom, points the user asked to thin or cluster there. Combinations the rule cannot see (shards, partial files, polygon thinning, `--line-thinning` above 1, `--drop-lines`/`--drop-polygons`, coverage fill, extents other than 4096, entry ladders without rungs) are refused |
| Variable-depth pyramid: serving (#803) | Header `max_zoom` is the deepest stored tile; metadata adds `"tylertoo:variable_depth": {"enabled": true, "canonical_maxzoom": M}`. A server must answer a missing tile with its nearest stored ancestor, overzoomed. `merge` and `pyramid` refuse marked archives | Lowers the global max zoom to the deepest tile written; no metadata marker | The marker lets our own tools refuse to combine an archive whose missing tiles mean "use the ancestor" |
| MVT attribute value encoding | Shortest exact MVT encoding: a double becomes a 4-byte float when it fits exactly; negative integers use zigzag `sint`. Whole-number doubles stay floats | Same exact narrowing and zigzag encoding (`mvt.cpp:719-724`), plus whole-number doubles become integers (`mvt.cpp:712-755`) | Keeping `1.0` as a float preserves the column's type for typed readers, so a column does not mix integers and floats across features. On default runs, exact narrowing saved 1.26% of archive bytes on 882k Mexico City points (`confidence`), 0.40% on 5.5M Overture places and 0.39% on 4.3M NZ parcels, with no measurable wall-time change. Writing whole-number doubles as integers would save a further 0.17% on NZ parcels, 0.15% on Auckland parcels and nothing measurable on the points |
| MVT value table order | First-seen order: the order features first use each value | Sorts the table by each value's encoded bytes (`mvt.cpp:384`) | Sorting single-use strings saved 6% on Mexico City points and 10% on Overture places, but grew 2.8M Overture road segments by 4.2%: their per-feature id and JSON strings compress better next to the same feature's other values. It also cost up to 4% more CPU on parcels and admin polygons. A full tippecanoe-style sort grew road layers with an id column by 4-5%, because a number's varint sorts by its low byte first and scatters the tags. These sorts were measured but not shipped; the table keeps first-seen order |
| Tile gzip | libdeflate at level 6 (`libdeflater`) for tiles and directories; decompression stays on flate2 | zlib at `Z_DEFAULT_COMPRESSION` (level 6; `mvt.cpp:94`) | Both write plain gzip that every PMTiles reader opens. Replacing flate2's zlib-rs backend at level 6 with libdeflate made archives 0.5% (Portland roads) to 2.8% (Overture segments) smaller, and 0.06% larger on Overture places, while using 1-11% less user+sys CPU. Against zlib-rs, libdeflate level 9 saved up to 2.2% and level 12 up to 4.1%, but level 9 cost about 20-40% more CPU and level 12 up to three times as much, so the default stays at 6. The accepted cost is higher peak RSS on very large inputs: about 2% on 5.5M Overture places and about 5% on 2.8M Overture road segments. This comes from mimalloc keeping pages that were already freed, rather than memory tylertoo still holds: dhat measured the peak live heap only 27.5 MB (0.24%) higher, and with mimalloc's purge delay set to 0 the builds peak within each other's range (see [SWEEPS Decision 13](../corpus/SWEEPS.md#decision-13-exact-number-narrowing-and-libdeflate-gzip-at-level-6)) |

## Decision Record: Geometry-Engine Dependency Bumps (#558, 2026-09-26)

### i_overlay 9.0 changed clipping output — main's baseline moved at 5c123fa

**Recorded as fact, and flagged for maintainer sign-off: nobody has yet
ratified this as the intended behavior.**

`5c123fa` (merged as #539) bumped `i_overlay` 8.1.2 → 9.0.0 (pulling `i_float`
4 → 5). That is **our own direct dependency**, not `geo`'s: `geo` 0.33 vendors
`i_overlay` 4.5.2 for its `BooleanOps`, and both versions coexist in
`Cargo.lock` (since #435 nothing of ours calls the vendored one — see "One
boolean-ops engine" below). Ours is the engine behind `ioverlay_clip.rs` — the
boundary-bridge fallback in `clip_geometry` (`clip.rs`, reached on every
non-simple ring and, with `--no-simple-clip-fastpath`, on all of them), the
line clipper (#435), and the #383 post-quantization polygon repair in
`export.rs`. So the bump moved the clipper directly. A three-way A/B on the
Brazil 2025 coarse job (27.98M rows, 588 tiles, identical shard plan and
options) measured:

| comparison | differing tiles |
|---|---|
| `main@6b9c3ff` vs `main@b64daf8` (the #539 merge) | **18** |
| `main@b64daf8` vs `main` after #542/#549/#550/#554 | **0** |

The 18 tiles carry ±1-MVT-unit coordinate shifts in clipped boundaries across
z5–z8, correspondingly different areas, and one small polygon flipping across
its collapse threshold (tilestats −1 of 2.5M). Everything merged after the bump
is byte-clean.

The new behavior is **main's baseline as of 5c123fa** — that is a statement
about what the tree does, not an endorsement. The case for accepting it is that
i_overlay 9 is a correctness-oriented major release and the delta is ~3 features
in 1.7M at z8; the case against has not been made, because the change was never
noticed at merge time. The golden committed in
`tests/fixtures/guard/br-clip-divergence.golden.txt` encodes the post-bump
output, so accepting it is now also the default outcome of doing nothing.
A maintainer deciding otherwise should say so on #558 and the golden should be
regenerated from whatever they decide.

### Policy: geometry-engine bumps are not green-CI merges

A bump to `geo`, `geo-types`, `i_overlay`, `i_float`, `i_shape` or `earcut` can
change rendered geometry at **any** semver level. These are *behavioral* inputs
to every tile we write, not build details, and there are two routes in: our
direct `i_overlay` (the clip fallback and the #383 repair) and the copy `geo`
vendors for its own `BooleanOps`/triangulation — so a `geo` bump can move
clipping without `i_overlay` appearing in the diff at all. Such a bump must not
be merged on green CI alone, nor auto-merged. `.github/renovate.json5` puts
these crates in their own group with auto-merge off at every semver level,
because a patch release can move coordinates as easily as a major.

The mechanical enforcement is the golden tile guard
(`crates/core/tests/convert_guard_golden.rs`): it pins per-tile digests of a
full `convert` → `export` build over real clipper-stressing geometry, and **fails on any output change**, so a bump
that moves a coordinate cannot be green. A golden diff is therefore the signal
to stop and decide, and a PR that carries one must say in its body why the
output moved. Discrimination is verified, not assumed: rolling `i_overlay` back
to 8.1.2 fails it on 4 of 384 guarded tiles (`8/96/138`, `8/97/134`, in both
cases) — a thin margin, recorded with the recipe in
`tests/fixtures/guard/README.md`.

What makes it a gate is where it runs. It is in the slow set in
`.config/nextest.toml`, so it runs in the `Slow Tests (<os>, rest)` check
(`ci.yml`; the `rest` shard is every slow binary the two named shards do not
take). Slow Tests gates merges through `CI passed`, the one CI check `main`'s
branch protection **requires**; ubuntu runs on every PR, macOS on every push
to `main`. The structural convert guard now runs in `e2e.yml` (`Archive
e2e`), a required check of its own; the golden does not run there. If the golden ever leaves the nextest slow set, or
Slow Tests drops out of `CI passed`'s `needs`, or `CI passed` stops being
required, the guard silently stops gating.

Why the pre-existing guard did not do this, though it ran (green) on #539:
`benchmarks/overview/ci_guard.py` runs `tylertoo overview` and compares
per-level feature/vertex counts. Clipping happens in export, which that guard
never runs, and counts are blind to coordinates that move without appearing or
disappearing — the exact shape of an overlay-engine change. The two guards run
in different places (structural in `e2e.yml`, golden in Slow Tests); neither
replaces the other (the structural one is cheap, covers three geometry classes,
and catches pass-1 regressions the golden's single fixture does not).

### One boolean-ops engine: line clipping moved to the direct i_overlay (#435)

Until #435 the two clippers ran on two engines. Polygons went through
`ioverlay_clip.rs` on our direct `i_overlay` (9.0); lines went through
`geo::BooleanOps::clip` in `clip.rs`, which is `geo` 0.33's vendored
`i_overlay` 4.5.2 — four major versions of robustness fixes apart, so a line
and a polygon sharing a tile edge could in principle be cut by engines that
disagree about where that edge is (the inconsistency class #205 is about),
plus duplicate compile and binary weight for `i_overlay`/`i_float`/`i_shape`/
`i_tree`. `clip.rs` now calls `ioverlay_clip::clip_multilinestring_ioverlay`,
the same operation on the direct engine (`FloatClip::clip_by`,
`FillRule::EvenOdd`, `ClipRule { invert: false, boundary_included: true }`,
open clip contour — exactly what `geo`'s `clip_with_fill_rule` did). No code
of ours references `BooleanOps` any more.

**Behaviour:** pinned before the switch in `crates/core/tests/core_suite/line_clip_pinned.rs`
through the public `clip::clip_geometry` — 17 hand-built cases with literal
coordinates (double crossings, corner grazes, edge-collinear runs, boundary
vertices, degenerate segments, bbox-overlap-only) and a digest sweep over the
`road-detections` fixture at z12 and z14. Every hand-built case is
coordinate-identical on the new engine, including the old engine's quirks (a
re-entering run broken at an interior vertex, parts emitted out of input
order, consecutive duplicates collapsed, zero-length lines dropped). The
real-data sweep is structurally identical (same kept/part/vertex counts) but
not bit-identical: about half the vertices differ by **exactly one unit of
i_overlay's float→integer grid** (2⁻³⁴ ° at the z12 tile scale, 2⁻³⁵–2⁻³⁶ ° at
z14; max 2.3e-10 °), in y only, at interior vertices as well as boundary
intersections. Neither engine returns the input vertex bit-exactly — the old
path was already snapping every line vertex to that grid; the new one lands
on the adjacent cell. That is four to five orders of magnitude below one MVT
unit at z14 (≈5.4e-6 °), so a quantized tile coordinate can only move on an
exact rounding tie. An end-to-end A/B (main vs this branch, `tiles` over `road-detections.parquet`, z0–z14, 78 tiles) produced byte-identical archives. The sweep digests in `line_clip_pinned.rs` were
re-pinned to the new engine for this reason; the counts did not change.

**One result on every platform (#870).** The last bit of std's `asinh`,
`hypot` and the like depends on the C library, so clippy bans them and core
calls the `libm` crate. Three dependencies still call std: `proj4rs`, on input
in a CRS other than EPSG:4326 and EPSG:3857; `a5`, under `--band Z:a5`; and
`geo`, for the centroid of a line or a zero-area polygon and the distance to a
mask edge. Their last bit matters only in an exact tie: a vertex or centroid on
the edge of a grid cell, or a feature exactly 1e-6 m from a mask edge across
the antimeridian.

**Input guard:** i_float 5's adapter panics ("Invalid adapter bounds") when
the subject's extent is non-finite or a coordinate magnitude exceeds its
documented f64 limit of 2^500, where the `geo` path returned an empty
result. `clip_multilinestring_ioverlay` checks every coordinate (finite and
below `IOVERLAY_MAX_ABS_COORD` = 1e150) and returns empty before calling the
engine, so a NaN/inf/1e300 vertex still yields "nothing to clip" rather than
a panic. The polygon entry points (`clip_polygon_ioverlay`,
`clip_multipolygon_ioverlay`, `repair_polygon_ioverlay`) run the same
per-coordinate check (#692) and return `None`, the "doesn't intersect" or
"could not trace" result their callers already handle. Hostile coordinates can
reach `clip_polygon_ioverlay` from export's clip path and
`repair_polygon_ioverlay` from convert's `overview/simplify.rs`.

**Residual duplicate:** `i_overlay` 4.5.2 stays in `Cargo.lock` because `geo`
0.33.1 (the latest release at the time of writing) depends on it
(`i_overlay = "4.5.1, < 4.6.0"`) for its own `BooleanOps` and triangulation.
It leaves the lockfile only when a `geo` release depends on `i_overlay` 9 and
we take that bump — which, per the policy above, is a golden-guarded decision,
not a green-CI merge. Nothing of ours calls the vendored copy now, so that
future bump cannot move line or polygon clipping through `geo`; it could still
move `earcut`/triangulation and the `Simplify`/`Area` family, which is why the
policy stays.

**Compression duplicates (same PR):** `brotli` and `zstd` were pinned at 9 and
0.14 while `parquet` 59 needs 8 and 0.13, so both were compiled twice.
`compression.rs` uses only the stable surface (`Decompressor::new`,
`CompressorWriter::with_params`, `BrotliEncoderParams.quality`, `encode_all`,
`stream::read::Decoder`), which is identical across those majors, so core now
requires `brotli = "8"` and `zstd = "0.13"` and follows `parquet`'s versions.
When `parquet` moves, move these with it.

## Decision Record: MVT Winding Fix + PMTiles Decode (#112, 2026-07-04)

While building the PMTiles → GeoParquet decoder (`decode.rs`), its
spec-strict ring classifier exposed an encoder bug: `orient_polygon_for_mvt`
used geo's `Direction::Default` (exterior CCW in geographic coordinates),
reasoning visually that "geographic CCW appears clockwise after the Y-flip".
Visually true — but MVT spec 4.3.3.3 defines exterior rings by a POSITIVE
surveyor's-formula area on the stored tile coordinates, and a Y-flip NEGATES
that sign. Our exteriors therefore carried negative area (holes positive) —
inverted relative to the spec and to tippecanoe. Fixed to
`Direction::Reversed`; `mvt::tests::test_encoded_exterior_ring_has_positive_tile_area`
pins the convention at the command-stream level. Archives written by older
releases have inverted windings; winding-agnostic renderers (even-odd fill)
draw them correctly, but spec-strict consumers (including our own decoder)
classify their holes as exteriors — re-export to fix.

The decoder itself follows tippecanoe-decode's model: no deduplication
(every feature from every selected tile, with `zoom`/`layer`/`mvt_id`
provenance columns for filtering), coordinates lifted through tippecanoe's
32-bit world-coordinate transform (write_json.cpp), degenerate MVT content
(zero-area rings, one-point linestrings, leading interior rings) dropped.

## Polygon Clipping: Sutherland-Hodgman + i_overlay

**DIVERGENCE**: Tippecanoe uses Sutherland-Hodgman in integer tile
coordinates (0-4096), then cleans every polygon with a wagyu union. We use
the same Sutherland-Hodgman algorithm in f64 Web Mercator world units, and route to the
direct [i_overlay](https://crates.io/crates/i_overlay) 9 only where S-H is
known to be wrong.

The export clip path today (`clip::clip_geometry_simple`, called per tile
from `overview::export`):

1. **Bbox gates.** Reject when the feature's bbox misses the buffered tile;
   return the geometry verbatim when the bbox is inside it. Both bboxes
   cover EVERY ring — `geo`'s `Polygon::bounding_rect` is exterior-only,
   and until #205 an interior ring outside its exterior (invalid input the
   convert pass carries verbatim, #188) rode the fast path into the tile
   unclipped, thousands of MVT units past the buffer.
2. **Input validity.** O(n) degenerate/duplicate-vertex checks plus, unless
   the feature was proven simple once per feature (`geometry_is_simple`,
   #237), the self-crossing test. That test checks only edge pairs whose
   bounding boxes meet (the shared `box_pairs.rs` search, #832, which
   replaced the #241 `geo` sweep). A ring that fails
   goes straight to `ioverlay_clip::clip_polygon_ioverlay`
   (`OverlayRule::Intersect`, `FillRule::EvenOdd`).
3. **Sutherland–Hodgman** (`sutherland_hodgman::clip_polygon_sh`), exterior
   and holes clipped ring by ring.
4. **Output gate.** The S-H result is re-checked (step 2's cheap checks,
   plus the sweep for non-simple features) and, unless the #239 fast path
   applies, for edges running along the tile boundary — the U-shape bridge
   (#94). Either sends the ORIGINAL polygon to i_overlay.
5. **Lines** clip on the same i_overlay (`clip_multilinestring_ioverlay`,
   #435), so one engine decides where the tile edge is for every type.
6. **After quantization** to the MVT grid, every polygonal feature passes
   the tile-space validity owner (`mvt::tile_polygon`, #748): exact integer
   OGC checks first, and only a feature that fails them is repaired, by
   pinch splitting and then an `i_overlay` integer union on the tile grid.

**Why Sutherland-Hodgman first instead of a general boolean-ops engine:**

- Tile clipping is always against axis-aligned rectangles
- SH is O(n) per polygon ring; Vatti-style engines are O(n log n)
- The 316k-vertex Antarctica ring clips in ~1 ms with SH vs ~63 ms with
  i_overlay and ~10 s with wagyu-rs (`benches/hostile_geometry.rs`,
  `corpus/HOSTILE_GEOMETRY.md`)
- SH matches tippecanoe's clip.cpp approach

**Known behavior difference:** SH does not split disconnected clipping
results into separate polygons (a U-shape clipped across its opening yields
one self-touching polygon, not two). Acceptable for tile rendering and
matches tippecanoe. For cases SH cannot handle robustly, `ioverlay_clip.rs`
provides the i_overlay fallback (`clip.rs` dispatches).

### When the i_overlay fallback fires — and the simple-clip fast path (#239)

`clip.rs` routes an SH result to the i_overlay fallback when it detects a
structural issue OR a *boundary-connecting edge* — an SH edge running along the
tile boundary, which is how SH signals it bridged a gap (the #94 U-shape case).
That boundary-edge gate is deliberately coarse: an ordinary polygon straddling a
tile always produces one boundary edge, so the gate over-triggers on ~94% of
fine-zoom polygon clips even though SH was correct.

For a feature whose rings are already **simple**, the over-trigger is pure cost:
the self-touching SH ring is nonzero-winding-equivalent to the i_overlay split —
same enclosed area, same regions filled (verified in `clip.rs` tests
`fastpath_u_render_equivalent` and `fastpath_comb_render_equivalent`, and on the
corpus: identical tile counts at every zoom, geometry differing only by ring
start-vertex rotation). The `simple_clip_fastpath` option (`ExportOptions`,
default `true`) skips the boundary-edge gate for simple features, recovering
that ~94% as wasted work avoided (~18% faster end-to-end on Natural Earth admin
z0–11, up to ~50% on the finest levels). It is gated on per-feature simplicity
(`geometry_is_simple`), so self-intersecting input still takes the fallback and
the #94 fix is preserved.

**Default output note (#256):** the fast path changes output bytes (the SH ring
is stored rotated, not reshaped), so making it the default changed the canonical
tile bytes versus prior releases — render-equivalent, but downstream consumers
that hash raw tiles will see different hashes. It can be disabled with
`--no-simple-clip-fastpath` (`ExportOptions { simple_clip_fastpath: false }`)
when byte-stable output is required. The frozen-hash export anchor in
`export/tests.rs` is unaffected: its fixture polygon never crosses a tile boundary, so
the fast path does not diverge there; the fast path's render-equivalence is
guarded instead by the `clip.rs` `fastpath_*_render_equivalent` tests.

## Decision Record: Clipping engine (#205, 2026-09-27)

**Decision: keep the current pipeline — Sutherland–Hodgman first, the direct
`i_overlay` 9 as the fallback, line clipper and #383 repair engine. wagyu-rs
0.2.1 is not adopted, neither as the fallback nor as a post-quantization
cleanup; the hybrid is moot while the challenger fails the basic oracles.**

**Method.** `crates/core/tests/hostile_geometry_eval.rs` runs every candidate
over the same inputs at three zooms per fixture with export's 8 px buffer and
scores each (case × engine) with the same oracles: caught panics, empty
output where the i_overlay reference has area (drops) and the reverse
(phantoms), the largest distance any output vertex lies past the buffered
bounds in MVT units, `geo::Validation` on the output, proper self-crossing via
the production sweep, ring-orientation consistency, area against the
i_overlay reference (with `geo::BooleanOps` — geo's own vendored i_overlay
4.5 — as the third opinion on valid input), area against a valid input's own
area, vertex count, wall time and peak heap. Corpora: the 76 files of
chrieke/geojson-invalid-geometry (35 usable geometries; the 41 structurally
broken files are listed, not skipped silently), a 32-shape synthetic suite
(bowties, spikes, holes crossing or outside their exterior, degenerate and
unclosed rings, combs and U-shapes across the tile edge, antimeridian and
polar rings, sub-MVT-unit slivers, huge and tiny coordinates), and the
316k-vertex Antarctica ring plus the Tielt-Winge admin polygon. 2,289 cases.
wagyu-rs runs out of process (`corpus/hostile_wagyu`) in two integer spaces —
the tile's 4096-unit MVT grid and tippecanoe's `2^(32-z)` world grid — because
its dead `geo 0.32` dependency cannot resolve beside our geo 0.33
(nlebovits/wagyu-rs#113), and because `Wagyu<f64>` snap-rounds input to
integers, so a degrees-as-is column would score a misuse. The adapter is
pinned by `corpus/hostile_wagyu/tests/adapter_sanity.rs`. Full tables and
commentary: `corpus/HOSTILE_GEOMETRY.md`.

**Scorecard headline** (2,289 cases; production = export's default path):

| engine | panics | drops | past buffer >½ MVT (max) | invalid output | self-crossing | Antarctica clip |
|---|--:|--:|--:|--:|--:|--:|
| production (S-H + gated i_overlay) | 0 | 1 | 0 (0.00) | 162, all on invalid input | 0 | ~1.5 ms |
| production-strict (fast path off) | 0 | 1 | 0 (0.00) | 15, all on invalid input | 0 | ~63 ms |
| i_overlay 9 alone | 0 | 0 | 0 (0.00) | 0 | 0 | ~63 ms |
| wagyu-rs 0.2.1, MVT grid | 0 | 120 | 43 (156,678) | 35 | 27 | ~10 s |
| wagyu-rs 0.2.1, world grid | 9 (infinite-loop detector on Antarctica) | 94 | 119 (157,321) | 30 | 24 | ~20 s |

The one production drop is a z21 tile lying in the lobe of a hole that
crosses its exterior: S-H (like tippecanoe's positive fill) treats the hole
as subtractive and emits nothing, even-odd fills it. A semantic choice on
invalid input, not a defect. Production's "invalid" outputs are S-H results on
invalid input — a hole clipped along the same boundary as its exterior
("intersect on a line"), self-touching rings, an input's own overlapping parts
passed through — that the encoder's even-odd/nonzero fill renders as the
unclipped invalid polygon would render; none has a proper self-crossing and
none reaches past the buffer.

**What the challenger would have had to show** to displace i_overlay: no
panics, no output past the buffer, OGC-valid output where the incumbent is
merely render-correct, and a cost within an order of magnitude on the
pathological tier. wagyu-rs 0.2.1 emits vertices beyond both its subject and
its clip box, inflates a valid polygon's area 13× (`invalid_interior_not_cw`),
produces self-crossing rings, trips its own infinite-loop detector on a real
316k ring in tippecanoe's own clip space, and is 160–320× slower than i_overlay there (four orders of magnitude slower than S-H). Both
correctness findings are filed upstream (nlebovits/wagyu-rs#114) with the
reproducer.

**Issue #205's three gaps, in this light.** (1) Output validity: i_overlay's
even-odd intersection produced OGC-valid output on every one of the 2,289
cases, so on this corpus the "renders correctly, not valid" gap did not
materialize for the fallback; the production path's invalid outputs come from
S-H on invalid input, by design (#239). (2) Quantization-induced invalidity:
the #383 repair already runs on the integer grid after snapping; the
integer-space clipper that would close the class by construction is the one
that failed the evaluation, so #383 stays. (3) Antimeridian: the
antimeridian and polar rings clipped identically on every engine (no engine
splits; all smear, as pinned by `overview_hostile`), so an export-time split
is a separate feature with no engine dependency and stays deferred per the
#188 decision.

**Production defect found and fixed here:** the fully-inside fast path in
`clip_polygon`/`clip_multipolygon` gated on `geo`'s exterior-only
`bounding_rect`, so a polygon whose exterior sat inside the tile came back
verbatim with any interior ring it carried — including one wholly outside
the exterior and the tile (4,904 MVT units past the buffer on the synthetic
case). Fixed by gating on a bbox over every ring
(`clip::polygon_rect_all_rings`); byte-identical for valid input, where holes
lie inside the exterior. Regression tests in `clip.rs`
(`hole_outside_its_exterior_is_clipped_not_fast_pathed`,
`hole_crossing_its_exterior_is_clipped_to_the_window`,
`valid_polygon_with_holes_still_takes_the_fast_path_verbatim`); the golden
guard (`convert_guard_golden`) and the line-clip pins are unchanged.

**Limitations noted, not fixed.** i_overlay's
float-to-integer grid is set by the joint bbox of subject and clip, so a
sliver 1e-6 of a tile wide sees ~0.1 % area noise (sub-pixel). i_overlay
returns empty for coordinates around 1e15 (outside the lon/lat domain; #429
rejects such input at convert), where S-H clips them fine. `geo::Validation`
is quadratic on a ring's self-intersection check, so the harness reports
outputs over 20k vertices as "unchecked" rather than scoring them.

**Re-run:** `cargo test -p tylertoo-core --test hostile_geometry_eval`
(quick tier: corpus + synthetic, asserts the production invariants — no
panics, nothing past the buffer, no area gain on valid input, no
self-crossing on simple input); `full_scorecard` (slow set) adds the real
fixtures and writes `target/hostile_geometry_eval/SCORECARD.md`;
`corpus/hostile_wagyu/README.md` for the wagyu columns;
`cargo bench -p tylertoo-core --bench hostile_geometry` for timings.

## Input Contract: gpio-Optimized GeoParquet

The converter assumes (and `tylertoo` recommends) input prepared with
[geoparquet-io](https://github.com/geoparquet-io/geoparquet-io): Hilbert-sorted,
bbox-covered, sane row-group sizing. EPSG:4326 and EPSG:3857 are read as they
are. Input in another CRS that declares a usable EPSG code is reprojected to
EPSG:4326 as it is read (`reproject.rs`, #670); anything else is refused with
the `gpio` command that fixes it. The pipeline never re-sorts: tiles inherit
their row order from the input.

### The unsorted-input warning (#768)

The size valves read file order as spatial order: the export scan predicts a
tile's merge floor from each feature's gap to the tile's member before it (the
merge itself groups by place and similar values, #939), and drop ranks a point by its input
row, which spreads the kept points evenly only over sorted rows. So
pass 1 checks the order and records `Diagnostic::UnsortedInput`, which
names `gpio sort hilbert` for the input. The CLI logs it and repeats it in
the final report; Python raises it as a `UserWarning`. A `--plan` run
replays it from the saved plan.

The statistic (`RowOrder` in `BboxTally`, folded in `scan_chunk`) is the
mean distance between the bbox centres of consecutive kept rows, divided by
`sqrt(extent area / rows)`, the spacing of evenly spread rows. Gaps are
taken within each pass-1 chunk (256–1024 rows), never across one, so the
parallel scan needs no ordering. It is pooled over every part of a
multi-part input. Under 500 gaps, or with a zero-area extent, it makes no
judgment. It warns above 2.5.

The mean, not the median: rows sorted by id are mostly neighbours, and it
is their jumps that skew the valve. On the banded NZ parcels the median
gap was 0.45 (Hilbert inputs reach 0.68), but the mean was 5.3.

| Input | Order | Score |
|---|---|---|
| nz-parcels (4.3 M) | Hilbert | 0.07 |
| moldova (632 k) | Hilbert | 0.34 |
| madagascar-adm4 | Hilbert | 0.70 |
| fieldmaps-madagascar-adm4 (fixture) | as delivered (admin codes) | 1.15 |
| ftw-moldova-z10, variable-depth points, open-buildings (fixtures) | as delivered | 0.44–0.54 |
| banded-parcels-sorted (fixture) | Hilbert grid | 1.07 |
| uniform random points (200 k) | Hilbert | 0.98 |
| sharding-grid (fixture) | row-major grid | 1.92 |
| nz-parcels | 0.5° longitude bands, id order (the #768 report) | 5.29 |
| nz-parcels | `gpio sort str` | 6.26 |
| banded-parcels (fixture) | 0.1° bands, shuffled within | 14.5 |
| moldova | `gpio sort str` | 23.4 |
| moldova | row-major (ymin, xmin) | 24.3 |
| moldova | shuffled | 249 |

Sorted inputs score at most 1.15, unsorted at least 5.29. The threshold of
2.5 sits about 2.2× from each. `gpio sort str` warns: with
`ceil(sqrt(rows / row-group size))` strips, each strip is wide, and
consecutive rows zig-zag across it.

The footer check it replaced (#745) compared each row group's bbox with the
extent. It caught shuffled input only: a banded row group is a thin strip,
so the banded NZ file scored 0.014 against Hilbert's 0.0076.

## Output Layout: Footer Discipline

The writer suppresses Parquet min/max statistics on geometry
and high-cardinality string/binary property columns by default
(`--full-column-stats` opts back in). The bbox covering, `extent` and `level`
always keep full statistics, because readers select row groups by them.
Row groups end on a row count or on the bytes waiting (`GroupCap`), both
counted from the rows alone, so the file does not depend on batching or the
memory profile. `--row-group-size` sets the row count; in a product file each
group holds one entry level, and the policy can scale the count by zoom.
Numbers: a 631k-feature file's footer dropped
8.84 MB → 0.24 MB ([`benchmarks/overview/RESULTS.md`](https://github.com/geoparquet-io/tylertoo/blob/139aa99/benchmarks/overview/RESULTS.md), revision H1, in git history since #810).

## StreamingPmtilesWriter

The writer's archive assembly (sort entries → header + directories + metadata →
place tile data) lives in a non-consuming `write_archive`. `finalize` runs it
once and publishes; `checkpoint` (#229) runs it repeatedly without consuming the
writer. Tile ids are unique, so re-sorting entries between checkpoints is
deterministic — the final bytes are identical regardless of how many
checkpoints ran.

**Two layouts (#459).** Which one a writer uses is fixed at construction.

*Packed* (`new` / `with_temp_dir`): tiles spool to a scratch file in `TMPDIR`
and assembly writes `header | root | metadata | leaves | tile data` into a
sibling `<output>.partial`, then renames it over the target. Each assembly
copies the whole spool, so a run with *n* checkpoints writes the tile data
*n+1* times. Used by `tylertoo merge` and the pyramid builder, which have no
output path to reserve against when the writer is created.

*Tail-directory* (`with_tail_layout`, what export uses): tiles append straight
into `<output>.partial` after a reserved 16 KiB prefix and are **never copied
again**.

```text
[0]      header (127 B)
[127]    root directory
[..]     zero padding        <- the one slack go-pmtiles verify tolerates
[16384]  tile data           <- written once
[..]     json metadata       }  rebuilt each checkpoint; the next tiles
[..]     leaf directories    }  simply overwrite them
```

A checkpoint truncates the old tail, appends a fresh metadata + leaves at the
data end, then rewrites the 16 KiB prefix — O(directory), independent of how
much tile data is on disk. Under the packed layout a planet-scale run
(~100 GB of tiles, a dozen checkpoints) spent hundreds of gigabytes of write
I/O on salvage alone; here it is a few megabytes per checkpoint.

Three things make it legal. Directory entry offsets are relative to
`tile_data_offset`, so moving the section rewrites nothing inside the
directories (dedup back-references included). `make_root_leaves` already sizes
the root against `16384 - 127` and spills into leaves to stay there, so
`header + root` fits the prefix by construction — the writer asserts it anyway
and falls back to the packed layout rather than overrunning into tile data.
And go-pmtiles `verify` (verify.go v1.31.2, L84-89) accepts a file whose length
is either `127 + root + metadata + leaves + tile_data` **or**
`16384 + metadata + leaves + tile_data`, and nothing else: the prefix padding
is the only gap an archive may contain, which is exactly what this layout uses.

The cost is a 16 KiB floor on archive size (a 1.6 KB export becomes 17.8 KB)
and a spool that lives beside the output rather than in `TMPDIR`. The order of
the writes keeps the file consistent when the process is killed: the tail is
written before the prefix that points at it, and the prefix lives entirely below offset 16384, so a torn
prefix write cannot touch a tile byte — the next checkpoint rebuilds both.
Symmetrically, the first tile appended after a checkpoint zeroes the prefix's
magic before writing a byte, which is what keeps the salvage file either valid
or *detectably* invalid rather than valid-looking and wrong (see the checkpoint
section above). One `open`+`write` per checkpoint interval, not per tile.

**No sync (#922).** Neither `finalize` nor a checkpoint waits for the disk, so
a power cut soon after a run can lose the finished file. This is deliberate:
the wait cost every run time, and a run can be repeated. A killed
process loses nothing it wrote, since the page cache outlives it. A write that
fails, as on a full disk, still fails the run before the rename. On a network
file system that reports such an error only at `close` or `fsync`, it can go
unseen.

Export's PMTiles v3 writer streams tile data to a temp file, builds the
directory incrementally, and deduplicates tiles by XXH3 hash → file offset.
A hash hit is a candidate only (#531). The writer compares the candidate's
bytes with the stored tile, read back from the spool, before the new entry
aliases it. xxh3-64 is not collision-resistant, and `tylertoo merge` hashes
tiles from shards someone else may have written. A colliding tile with other
bytes is stored as a new tile. At most 8 such bodies per hash stay open to
dedup, so crafted collisions cannot make each add scan every earlier one.

The writer keeps one copy of the last stored tile a hit matched, so a repeat
of a tile that recurs across a zoom level costs a memory compare, not a
spool read. No other tile bytes stay in memory, but the bookkeeping grows
linearly with the archive. The writer keeps one 24 B directory entry per
tile and one dedup-cache entry (hash → offset, length) per unique tile. At
100M tiles the directory entries alone take 2.4 GB. Tiles are
gzip-compressed (the PMTiles-viewer-safe default; export has no compression
knob).

## Module Structure

The overview pipeline is the product; the remaining top-level modules are
the shared infrastructure it builds on.

```
crates/core/src/
├── lib.rs              # Public API surface + Error type
├── overview/           # THE PRODUCT: GeoParquet multi-resolution overviews
│   ├── mod.rs          #   Subtree docs
│   ├── assign.rs       #   Per-level cell-winner thinning + density budget
│   ├── check.rs        #   Spec §6.2 validation (tylertoo validate)
│   ├── cluster.rs      #   Point clustering + attribute accumulation (§12)
│   ├── coalesce.rs     #   Line network coalescing (§13)
│   ├── config.rs       #   The one owner of the option rules every frontend shares
│   │                   #   (#779): ConfigError, ValidatedConfig, output preflight
│   │                   #   and syntax helpers. Core option structs own serde names,
│   │                   #   defaults, validation and optional clap derives
│   ├── config/cli.rs   #   Shared CLI command syntax, routing inputs into core options
│   ├── config/keywords.rs # Shared keyword syntax and core-derived runtime defaults
│   ├── convert.rs      #   convert_to_overviews() orchestration
│   ├── export.rs       #   Overview GeoParquet → PMTiles export
│   ├── export/file.rs  #   The overview file an export reads
│   ├── export/plane.rs #   The plane the export works in: world units on the file's grid
│   ├── export/plan.rs  #   Level zooms, wave sizing, density guard
│   ├── export/driver.rs #  Level-group schedule and admission, level driver, tile writes
│   ├── export/store.rs #   Members, the member store and its spill format
│   ├── export/run.rs   #   Runs of members, as the stores and the spill hold them
│   ├── export/scan.rs  #   Scan pass: per-tile counts, partitions, the #768 valve prediction and its price samples
│   ├── export/tally.rs #   The same scan, taken while pass 2 draws the rows
│   ├── export/valve_predict.rs # #768 predictor state and the valve floors' fade
│   ├── export/collect.rs # Level reads, the coarse levels' shared read, clip, tile fan-out, world-edge wrap
│   ├── export/encode.rs #  Within-tile order, MVT encode, joined-tile fitter
│   ├── export/valve.rs #   Size valve: drop, merge and shed to fit; floors applied, point rank
│   ├── export/coalesce_valve.rs # Merge groups by place and similar values; join, then dissolve
│   ├── export/drop_order.rs # Drop order: spread polygons and points, keep connected roads
│   ├── export/coverage_fill.rs # Coverage fill under coarse tiles (#750)
│   ├── export/variable_depth.rs # Variable-depth tile pyramid (#803)
│   ├── export/columns.rs # Property columns, JSON values
│   ├── export/tests.rs #   Shared fixtures and end-to-end export tests
│   ├── export/tile_data.rs #   A tile's MVT bytes and the gzip cached for exactly them
│   ├── disk.rs         #   One conservative disk footprint per conversion, per volume
│   ├── hostile.rs      #   Hostile-input hardening tests
│   ├── level.rs        #   Footer metadata model (`generalization`), GSD and zoom helpers
│   ├── levels.rs       #   The feature-once overview file (`geo:overviews` 0.3, #840)
│   ├── levels/writer.rs #  Writes either layout, product or working
│   ├── levels/reader.rs #  Reads one level, in input order
│   ├── levels/check.rs #   The conformance rules of a kept file (§6.2)
│   ├── reader.rs       #   What opening an overview file can fail with
│   ├── writer.rs       #   Writer option types, reserved column names, parallel WKB and
│   │                   #   Parquet encodes, the `geo` footer
│   ├── memory.rs       #   The run's memory budget: one probe, one allowance, the grants
│   ├── memory_limit.rs #   How much memory this process may use
│   ├── simplify.rs     #   World-space RDP simplification (GSD tolerance)
│   ├── junction.rs     #   Junction pins for shared-border simplification (#802)
│   ├── read.rs         #   Ordered input reading (#494, #538): sequential, or reader
│   │                   #   workers over row-group segments merged back in order
│   ├── plan_state.rs   #   Convert plan artifact (--save-plan/--plan): the persisted
│   │                   #   pass-1 + assignment result, Arrow IPC + fingerprint
│   ├── stream.rs       #   Conversion stages: pass-1 scan, assignment, pass-2 setup
│   ├── entry.rs        #   Which rows draw at which levels, and what
│   ├── pass2.rs        #   Pass 2: one read, folds each row to every level it draws at
│   ├── pipe.rs         #   Scoped producer→consumer channel and the batch window
│   ├── layer_column/plan_dir.rs # Per-layer rows and plans: save and reuse a movable directory (#839)
│   ├── tiles/sharded.rs # Resumable coarse, data-shard, and merge jobs; local processes or cluster preparation (#548)
│   └── tiles.rs        #   The one-shot GeoParquet → PMTiles facade (#439): convert →
│                       #   intermediate overview → export, owning the whole product
│                       #   policy (intermediate lifecycle, preflights, shard outcomes,
│                       #   combined report) and TilesOptions { convert, export } with
│                       #   its one validate(). CLI `tiles` and Python convert() are callers
├── world.rs            # The Web Mercator world grid (#870): projection, snap and the
│                       # packed form of a geometry
├── untrusted.rs        # The one owner of Parquet and Arrow IPC reader
│                       # construction (#779): footer pre-check (#690),
│                       # chunk-range check (#430), the panic boundary around
│                       # upstream decodes (#683/#684/#687), and the one
│                       # byte-array batch cap and ceiling (#563):
│                       # byte_array_limit() is the only source, scaled
│                       # down by TYLERTOO_BYTE_ARRAY_LIMIT_BYTES for the
│                       # scaled-limit lane. No other module builds a
│                       # parquet or IPC reader
├── input.rs            # Input source abstraction: local file or remote
│                       # object (s3/https/gs) via byte-range reads (#210)
├── input/s3_credentials.rs # AWS credentials for S3 inputs, cached per store
│                       # and refreshed by one caller at a time (#954)
├── input_set.rs        # ConvertSource: one file/object or an ordered set of
│                       # partitions read as one dataset (v0.7); owns the
│                       # per-part footer cache, the sequential SourceStream,
│                       # and the pass-2 reader segments (#494)
├── batch_processor.rs  # GeoArrow batch → geo::Geometry decoding
├── wkb_column.rs       # Bounds check run on every GeoParquet WKB value
│                       # before the `wkb` crate reads it (primary column in
│                       # batch_processor, other geometry columns in the
│                       # overview writer): rejects counts the bytes cannot
│                       # hold and deep collection nesting, which abort the
│                       # reader (#632)
├── clip.rs             # Geometry clipping (dispatcher)
├── box_pairs.rs        # The one search for pairs of boxes that meet: edge
│                       # and part pairs for the validity and crossing
│                       # checks, and the coverage fill's touching shapes. A
│                       # tree over runs of neighbours, or a sweep where the
│                       # list has no spatial order (#922)
├── ioverlay_clip.rs    # i_overlay-based robust polygon clipping
├── sutherland_hodgman.rs # O(n) polygon clipping for axis-aligned rectangles
├── covering.rs         # bbox covering metadata, row-group bounds
├── tile.rs             # TileCoord, TileBounds, Web Mercator limits
├── mvt.rs              # MVT encoding
├── decode.rs           # PMTiles → GeoParquet decoding (#112)
├── pyramid.rs          # Multi-band pyramids: merge per-band PMTiles archives
│                       # into one archive (#345); bands in different layers
│                       # may share zooms, their tiles' layers concatenated
│                       # as a k-way merge streams the bands (#385, #403)
├── shard.rs            # Cut a dataset's tile space into N disjoint shards
│                       # (#498): density-balanced pivot-zoom ranges from
│                       # footer statistics alone, the TileRange a shard's
│                       # convert/export is restricted to, and the small
│                       # checked JSON plan every job of a fleet shares
├── merge.rs            # Concatenate PMTiles archives holding DISJOINT tile
│                       # ids into one, by blob copy — the second half of a
│                       # sharded build (#498). Disjointness is validated
│                       # per tile id as the k-way merge runs (shard id sets
│                       # are disjoint but NOT contiguous ranges);
│                       # overlapping inputs are pyramid.rs's job
├── archive_index.rs    # Read a PMTiles archive's header + directories and
│                       # fetch tile bodies by offset; what lets pyramid.rs
│                       # and merge.rs work on archives bigger than RAM.
│                       # Its directory walk (pmtiles_writer::walk_directories)
│                       # is the one decode.rs and the band reader share (#779).
│                       # MergedTiles: the k-way, ascending-id merge of
│                       # several archives both share (one look-ahead each)
├── pmtiles_writer.rs   # PMTiles v3 writer (StreamingPmtilesWriter)
├── compression.rs      # Tile gzip via libdeflate; brotli/zstd compression
├── compression/tile_gzip.rs # Bounded memo of tile gzip (#733): equal raw bytes
│                       # share one compression; the cap is export's grant
├── dedup.rs            # Tile deduplication (XXH3)
├── quality.rs          # CRS extraction + WGS84 validation
├── reproject.rs        # Reprojection of projected input to EPSG:4326 as it is read (#670)
└── wkb.rs              # WKB round-trip helpers

crates/cli/src/main.rs  # Subcommands: tiles (facade), overview, validate,
                        # export-pmtiles, decode, pyramid, merge, shard-plan
crates/python/src/lib.rs # pyo3 bindings: convert (facade), overview,
                        # export_pmtiles, validate
```

## Resolved input schemas (#779, F4)

`resolved_schema::ResolvedSchema` owns primary geometry selection, GeoParquet
version and CRS interpretation (including native Parquet Geometry/Geography
annotations), properties, rename provenance, and the geometry's covering.
Its fields and serialization model are private. `input_set::PartMeta` resolves
and caches one descriptor per part; partition compatibility, pruning,
geometry decoding and the overview readers consume
that descriptor.

An overview file carries no copy of the descriptor. Its footer keys are `geo`,
`geo:overviews` and the Arrow schema; a reader resolves the descriptor from
them on open. Row-group bounds come from the footer's statistics. Opening a
file for export checks the footer; `validate` also reads the rows.

A coarse job's partial file is readable but fails the `complete_pyramid`
check, and export enforces its recorded zoom ceiling. A file converted with
`--shard` carries `generalization.source_subset: true`. The clusters of a shard
can have members in another shard, so the marker exempts the file from one
rule: that every level stands for the same number of points.

Sampling and covering-based row-group pruning share the descriptor's CRS
range validation over both extrema of all four covering leaves. A rejected
group stays selected for geometry decoding, even when other groups have
usable bounds. Sampling additionally requires Float64 leaves for exact
equivalence with geometry-derived signals.
Ordered infinite bounds retain their empty-envelope pruning semantics but
cannot supply a finite sample.

### Cascade square dithering (#749)

Under the cascade, a polygon that collapses below a level's tolerance is
dithered into a placeholder square on its **canonical** area and anchor, on
every run. The previous level's square is not the input to the dither:
re-dithering it gave `p = side_prev² / side² = 1/4` at every coarser step
against a `u` keyed on the same anchor (the square's centroid is its
center), so a square born with `u < 1/4` passed every later draw and
survived to z0. On `open-buildings` with `--verbatim --simplify-factor 1`
that kept 229 squares at z0 (19× the source area at z8); Madagascar adm4
kept 1,150 at z0 against 379 with `--no-cascade`. With the canonical area
the cascade keeps what `--no-cascade` keeps at the collapsed levels.

Until #749 only density-reduced runs dithered on the canonical geometry;
density-disabled runs (`--verbatim` with a nonzero `--simplify-factor`,
the quality-matched tippecanoe comparison) kept the working-geometry
dither, whose inflated z0 counts the Madagascar parity floor pinned.

This matches tippecanoe: it hands each feature's unsimplified geometry to
the next zoom and reduces tiny polygons per zoom against the source area,
so a placeholder never feeds the next zoom's reduction. The remaining
divergence is the per-feature hash in place of tippecanoe's serial
accumulator (#279, `dither_u01`).

Cascade repairs can split one source Polygon into several working parts.
Collapsed repair fragments are dropped; if none survive, the original
Polygon is dithered once. Thus `ftw-moldova-z10 --polygon-visibility 0`
keeps 1 row at z0, matching `--no-cascade`, instead of keeping 22 squares
alive. Its rows match the source run at every zoom from z0 through z14.

For a source MultiPolygon, the fold carries each working part's canonical
part index. Dropping a part removes its index; repair fragments inherit the
same index and are treated together when they collapse. A surviving part
therefore uses its own source area and anchor even after an earlier part
has disappeared. This follows tippecanoe 2.79.0's `clip.cpp::reduce_tiny_poly`
outer-ring reduction, rather than dithering on the whole MultiPolygon.
The deterministic hash and placeholder sizing divergences documented above
still apply.

The archive verifier (`scripts/verify_archive.py`, called by
`benchmarks/e2e/run_e2e.py`) tracks **cohorts** of source-unique feature ids.
Its old aggregate square-count check falsely failed Moldova: z8 had 72
square ids and z5 had 44, but none were common; even `--no-cascade` failed
with 76 and 45. Coarser zooms gain new squares as larger polygons collapse.
The verifier now requires a tiny-square instance of a cohort feature at
the fine zoom and no instance larger than a placeholder. Clipped rectangles
within the placeholder size limit do not exclude the feature. It counts
those same ids at the coarser
zoom regardless of their later shape. The threshold is unchanged: at least
32 features must halve over three zooms. Every eligible zoom is checked,
including above the aggregate square-count peak.

Archives do not mark placeholder provenance or canonical parts, so this is
an observable feature-cohort check, not a proof of every part's dither.
It requires source-unique ids. At the e2e matrix's default GSD base 1024 and
extent 4096, placeholders are squares four tile units across at every latitude and
for every input CRS, because their side is measured in Web Mercator. The check
accepts one unit more. Large source squares
and features with larger instances are ineligible. An expected decay check
fails if no cohort reaches 32 features with a three-zoom comparison,
including when extent or GSD settings make placeholders unrecognizable.
On the merged #883 defaults, Moldova's z8 cohort has 70 ids
and only two survive at z5; its exemption is removed. The original defect
still fails on `origin/main`: open-buildings with `--verbatim
--simplify-factor 1` keeps 145 of its 148 z8 cohort ids at z5. The fixed
branch passes (e.g. z10 130 → z7 0).

The #883 export defaults remain independent of this conversion fix: buffer
5, automatic max-zoom simplification at 0.25 GSD for lines only, polygons
unchanged. The tippecanoe tolerance comparison explicitly pins buffer 8
and its matched verbatim run disables max-zoom simplification; all five
fixtures retain their pre-merge per-zoom matched measurements and bounds.
