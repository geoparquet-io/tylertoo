# Scaling

Streaming keeps tylertoo from holding the whole dataset in memory. One run used a
16-core machine with 54 GiB of RAM. It tiled Brazil's 43.9M 2025 field
predictions out of the 629.6 GiB Fields of The World (FTW) collection:

<!-- bench:brazil-ftw-2025/brazil-table -->
| Stage | Wall time | Peak resident memory | Output |
| --- | --- | --- | --- |
| Convert, including 40.7 GiB read remotely | 1 h 11 m 56 s | 9.6 GiB | 15-level overview |
| Export | 11 m 44 s | 1.54 GiB | 1,647,927 tiles, z0 to z14 |

_Run: commit unknown, tylertoo 0.6.0, 16 cores, 54 GiB RAM (machine type not recorded), undated._
<!-- /bench -->

[`demo/RESULTS.md`](https://github.com/geoparquet-io/tylertoo/blob/main/demo/RESULTS.md)
records the commands and method. The controls below trade memory, disk, and
speed without changing the PMTiles bytes. Sharding splits larger builds
across machines. The coarse job still needs memory for the full input.

## One machine, bounded memory

### How much memory

Country-scale polygon builds of a few million features fit in 32 GB with
fast local spill disk. On a 4.3 million parcel input, `--profile auto` peaked
at 7.7 GiB and `--profile bounded` at 2.5 GiB. See the
[measured peaks](https://github.com/geoparquet-io/tylertoo/blob/main/context/PROFILING.md#measured-peaks)
for more inputs. Features, vertices, properties, and emitted tiles all
drive memory, so size from a comparable input, not from the area covered.

Pass 1 keeps 33–42 bytes per retained feature before assignment workspace:
300 million features need 9.9–12.6 GB for that table alone. At 1.58 billion features,
the table alone needs 52–66 GB (49–62 GiB). Assignment, active row groups,
and optional line coalescing add to it. Planet-scale input needs a larger
host for the full-input coarse job, then shards sized to their own peaks.
Spilling pass 2 cannot make that coarse job fit on 32 GB. Export also keeps
tile-count maps and archive entries in RAM. At 100 million tiles with
distinct bodies, writer entries and dedup alone price at about
6.4 GB before finalization.
See the [memory envelope](https://github.com/geoparquet-io/tylertoo/blob/main/context/PROFILING.md#memory-envelope)
for phase arithmetic and the allocations that spilling cannot remove.

Start with `--profile auto`; use `--profile bounded` for a smaller footprint.
Set `--spill-dir` to real disk. Reduce `--read-batch-size`,
`--read-workers`, `--in-flight-batches`, or `--partition-wave` when active
batches dominate. Keep only needed properties with `--include-property`.
Prepare smaller row groups with `gpio`. These controls do not remove
pass-1 or writer tables; measure a representative run before sizing a job.

### How streaming bounds memory

Convert reads the input twice. For qualifying polygon and line inputs, pass 1
assigns levels as it reads, without retaining a whole-input feature table.
Other inputs keep each feature's center, squared diagonal, kind, and any sort
key until assignment. Both paths produce a winner table of about 1 byte per
feature. Pass 2 simplifies and writes each level in batches.

The largest row group affects memory alongside feature count and schema
width. Active batches and phase workspace add to the per-feature tables.
Choose the row-group size when preparing input with `gpio`. Streamed assignment
measured about 5–6 bytes per row for buildings with default flags and footer
bounds. The table path uses up to 42 bytes per row for its feature table alone.
See [sizing the coarse job's memory](#sizing-the-coarse-jobs-memory).

- **`--read-batch-size <rows>`** sets the Arrow batch size for both passes
  (default 8192, maximum 1,048,576). Larger batches run slightly faster at
  proportionally more memory. tylertoo lowers it, with a warning, if a batch
  would exceed Arrow's ~2 GiB limit per byte-array column.

### Memory profiles

Pass 2 buffers each output level before writing it. The profile sets where
those rows wait and how much every other phase may hold: the read-ahead, the
batches processed at once, and the row groups the writer encodes at once.

| `--profile` | Output buffers | Everything else |
| --- | --- | --- |
| `speed` | RAM | No limit: every knob at its maximum |
| `bounded` | Temporary Arrow Inter-Process Communication (IPC) files | Fixed initial caps: at most 4 readers 4 batches deep, at most 4 batches in flight through pass 2 whatever `--in-flight-batches` asks for, and 4 encodes. The drain can reuse released batch memory for more encodes |
| `auto` (default) | RAM when the estimate fits what is left of 60% of available RAM after the memory other phases reserve or are granted, or 150% of that for an estimate priced from the Parquet footers, which overstates; otherwise spill. Measures buffered rows and switches to spilling mid-pass if they outgrow what is left | Sized to fit the same 60%, priced from the Parquet footers |

`auto` is its own shape, not a switch between the other two: on a large
machine it holds more than `bounded` and less than `speed`.

Keep `auto` unless the input is larger than the machine's memory or the job
has a hard memory cap. On inputs that fit, `bounded` costs <!-- bench:memory-profiles/bounded-cost -->10–36%<!-- /bench -->
more wall time for a lower peak, with byte-identical output. On inputs
larger than memory, `auto` spills too, and the gap narrows: on 148 million
Overture buildings `bounded` took about a fifth longer at a quarter of the
peak, and tied on a slow disk. A spilling run is bound by the spill disk's
speed, so point `--spill-dir` at the fastest local disk. See
[the benchmarks](../benchmarks.md#memory-profiles).

Export follows the same profile. `tiles` passes its `--profile` to the export,
and a two-step build sets it with `export-pmtiles --profile speed|bounded|auto`.
Under `speed`, export keeps every level's tile members in RAM and sizes its
[waves](#export-waves) from the core count alone. Under `bounded`, it spills
them and keeps the wave caps it always had. Under `auto`, it keeps them in RAM
when they fit the allowance and narrows the waves to fit it. One check holds
under every profile: export refuses a tile that alone needs more than the
machine's memory, because no profile can make one tile smaller.

The buffered drain can add encodes under `bounded` using released batch
memory, limited by headroom below the prior RSS peak and the thread count.
The CLI and Python extension use mimalloc by default. Under `bounded`, they
set its purge delay to zero before starting work, returning freed pages to the
OS immediately at a throughput cost: on Overture segments (z0-14) peak RSS
falls from 3.5 to 2.8 GiB and the run takes 49 s against 41 s, and Moldova
(z12) falls from 2.0 to 1.6 GiB in 5.8 s against 4.3 s. `auto` and `speed` leave the allocator
setting untouched. In Python the setting applies for the duration of each
`bounded` call and is then restored; overlapping calls on other threads share
it while any `bounded` call runs. Eagerly committed arenas and transparent huge pages
can still add memory overhead. A build with `--no-default-features` uses the
system allocator, except on musl targets, which always use mimalloc.

tylertoo reads cgroup v2 `memory.max` and `memory.high` or the cgroup v1 limit,
subtracting memory the cgroup cannot reclaim. On Linux, before export first
probes it, tylertoo asks the allocator to return freed pages to the OS, so
most of the memory the convert has already freed is not counted against the
export. This happens once per process, and covers the calling thread's heap
and the shared allocator arenas; pages a worker thread still holds can
stay counted, and in Python only the first call in a process does it. Slurm, Docker, and Kubernetes
jobs use this limit to size buffers. `--memory-limit` (Python
`memory_limit`) and the `TYLERTOO_AUTO_MEM_LIMIT_BYTES` environment variable
override both `MemAvailable` and the cgroup figure; see
[Memory limit](#memory-limit).

Spills go to the temp directory. On many Slurm and Kubernetes nodes, `/tmp`
is tmpfs and uses RAM charged to the same cgroup. Point `TMPDIR` or
`--spill-dir` at real disk to avoid running out of memory while spilling.

### Memory limit

`--memory-limit SIZE`, such as `--memory-limit 24G` (Python
`memory_limit=24 * 2**30`, in bytes), sets the memory a run sizes its buffers
to, in place of the detected figure. It takes precedence over
`TYLERTOO_AUTO_MEM_LIMIT_BYTES`, which takes precedence over the cgroup limit
and `MemAvailable`. Both convert and export read it. `tiles`, `overview`,
`export-pmtiles` and `pyramid` take the flag; `0` and sizes that do not
parse are errors. Use it to reserve headroom on a shared machine, but avoid
setting it to the node's RAM: it replaces the cgroup check, so export only
warns about a tile that cannot fit instead of refusing it. In Python the
limit is process-wide: it stays in force for later calls until another call
sets one.

### Worker threads

`--workers N` (Python `workers=N`) sets the size of the worker pool for the
whole run. Without it, a positive `RAYON_NUM_THREADS` sets it; otherwise
`auto` and `speed` use every core the process may use (CPU affinity and a
cgroup CPU quota count), and `bounded` uses at most 40. `0` is an error. The
pool is process-wide: in Python the first call sets it, and later calls keep
it. A count you set (`--workers` or `RAYON_NUM_THREADS`) also caps the core
count that the read workers, in-flight batches, and partition wave are sized
from, so `--workers 12` on a 64-core host sizes them as a 12-core host would.
`bounded`'s own limit of 40 caps only the pool.

Measured on a 64-core, 123 GB aarch64 host with an EBS disk, with N cores
given N workers, one run each; the output was byte-identical at every width.
Wall time in seconds under `auto` with a 24 GB limit:

| Cores | 12 | 24 | 36 | 40 | 48 | 64 |
| --- | --- | --- | --- | --- | --- | --- |
| NZ parcels | 52.2 | 33.4 | 31.8 | 30.7 | 30.6 | 31.0 |
| Brazil (Mato Grosso) | 41.7 | 25.5 | 22.1 | 21.6 | 21.6 | 20.3 |
| Moldova, factor 0 | 18.4 | 10.6 | 9.3 | 9.2 | 7.8 | 7.7 |
| Lines | 5.05 | 3.68 | 3.31 | 3.30 | 3.26 | 3.17 |
| Moldova | 4.94 | 3.23 | 2.83 | 2.77 | 2.70 | 2.64 |

With a 100 GB limit:

| Cores | 12 | 24 | 36 | 40 | 48 | 64 |
| --- | --- | --- | --- | --- | --- | --- |
| NZ parcels | 53.7 | 32.7 | 28.0 | 27.4 | 25.9 | 24.4 |
| Brazil (Mato Grosso) | 41.8 | 25.0 | 20.4 | 19.7 | 18.4 | 17.2 |
| Moldova, factor 0 | 18.1 | 11.4 | 8.2 | 8.6 | 7.5 | 7.5 |

Peak RSS in GB under `auto` with a 24 GB limit, at 12, 40 and 64 cores: NZ
parcels 4.8, 6.1, 6.9; Brazil 5.8, 6.5, 7.7; Moldova factor 0 2.2, 4.1, 4.9;
lines 1.3, 2.4, 2.9. Each added worker costs about 15–35 MB.

Under `bounded` with a 24 GB limit, 64 workers against 40 took NZ parcels
from 64.5 to 62.7 s and Brazil from 64.6 to 62.7 s, but raised peak RSS by
13–26%. That is why `bounded` stops at 40.

Speed levels off around 24–36 cores. Past that, the export's final sync
waits on the disk, and that wait grows with the core count and under a
tight memory limit: on NZ parcels 2.2 s at 40 cores and 6.0 s at 64 under
24 GB, 2.0 s at 64 under 100 GB, and none on a RAM disk. On a machine
shared with other jobs, `--workers` below the core count gives up little.

### Read concurrency

- **`--in-flight-batches N|auto`** sets how many read batches move through
  each pass at once. `auto` uses the core count, clamped to 4 through 16.
  Each pass logs its choice. Pass 2 processes up to half of them at the same
  time. More batches keep more cores busy and consume more memory. The passes
  do not overlap.
- **`--read-workers N|auto`** sets each pass's reader threads. `auto` uses
  half the cores in pass 1, whose per-batch work is light, and a quarter in
  pass 2, whose readers share the cores with simplification, at most 4 in
  each. tylertoo honors an explicit value up to
  twice the core count, as far as the profile's memory allows; `bounded`
  reads with at most 4. A remote input uses one reader while any chunk the
  pass reads is still on the network, because concurrent readers would evict
  each other's shared chunk cache. Once staging has copied every chunk the
  pass reads to disk, it reads like a local file. The log says
  "remote input not fully staged" when it reads sequentially.

Resident batches include those in flight, each worker's read-ahead queue,
and, when spilling, up to three per level in spill writers. Under `auto` and
`bounded`, read-ahead gets 10% of the allowance, so smaller machines get
fewer workers; `bounded` also caps each queue at 4 batches. `speed` reads with every requested worker at the full depth. A decoded row is priced at twice its
uncompressed bytes in the Parquet footer plus 8 bytes per column, and each
worker is also charged for the largest row group its reader decodes. Unlike
the pass-2 buffers, tylertoo sizes the read-ahead before a pass reads a row,
so it cannot correct itself. Wide schemas with large strings can exceed it.
Measure memory use if headroom is tight, or use `--read-workers 1`.

### Spill files

`--spill-dir <path>` controls these temporary files and defaults to `$TMPDIR`.
The run fails before starting if the directory does not exist.
Before reading, disk-space warnings cover only staged remote input and the
`--layer-column` staged layers copy. Projected pass-2 spill and intermediate
overview sizes appear in info-level `[disk]` logs. After pass 1, a free-space
recheck warns about those outputs using the kept rows at each emitted level,
including attribute filtering, before pass 2 writes them, and reprices each
level once from the first batch of rows pass 2 buffers. The estimate is the
largest need on one volume at any phase: each level's spill file is deleted
after it drains, so spill and intermediate are not counted at full size
together, and the output archive is priced as half the intermediate while the
whole intermediate exists. In Python, the recheck's shortage is logged at warning level and listed in
the report as a `disk_shortage` diagnostic. `convert()` then raises it as a
`UserWarning` once the run succeeds. Staged input and staged layers shortages raise
their `UserWarning` before reading. Recheck remedies name both CLI flags and Python keywords. The
intermediate payload uses the selected input's compressed/uncompressed footer ratio with a
2x safety margin, capped at the raw estimate. Spill uses the profile's codec
price (raw for `auto`, 0.4 times raw for `bounded`); framing stays raw for both.

When you run under a container or cgroup memory cap, Linux starts writing the
`tiles` intermediate overview and pass-2 spill to disk once they pass the
limit's dirty-page threshold, even though tylertoo deletes them when the run
ends. If these files share a slow volume with your output archive, such as a
baseline gp3 EBS volume at about 125 MB/s, their writes compete with the
archive's, and `tiles` spends seconds waiting in export finalize. To avoid
this wait, point `--spill-dir` (Python: `spill_dir`) at a faster local disk,
such as instance-store NVMe, while keeping your output where it is. On a
64-core machine under a 24 GiB limit with output on a roughly 125 MB/s volume,
this change cut NZ parcels from about 33 s to 26 s, with byte-identical output.

- **Remote stage file.** A remote convert copies the column chunks it touches
  to local disk, using about as much space as those chunks. Both passes read
  the staged data. Local inputs never stage. A free-space check warns of a
  shortfall, and a full `$TMPDIR` fails the run. Set `--spill-dir` on large remote runs.
  `--remote-staging` (Python: `remote_staging`) picks how. `full` stages
  every chunk before the passes start, so the network is read once and the
  stage file grows to the whole staged input. `rolling` stages about 2 GiB of
  whole input partitions ahead of each read and frees them once read, so the
  stage file holds about 4 GiB however large the input is. Each pass then
  fetches the columns it reads, so pass 2 fetches pass 1's geometry a second
  time. `auto`, the default, uses `rolling` for a sharded build's
  `--shard coarse` job, which reads the whole input to draw only the coarse
  zooms, and when `full` would not fit the spill volume, and `full` otherwise.
  The output is identical in every mode. A single remote file is one
  partition, so `rolling` saves nothing on it. `TYLERTOO_ROLLING_STAGE_WINDOW`
  (bytes) changes the window size.
- **`tiles` intermediate overview.** It goes to `--spill-dir`, else `$TMPDIR`,
  else the output directory, and export deletes it when done.
  `--keep-overview PATH` retains it.
  It is written with LZ4; `--temp-compression zstd` makes it about a third
  smaller for 5–7% more CPU.
- **Export spill file.** `export-pmtiles --spill-dir` (and `tiles --spill-dir`)
  backs the export's buffered tiles on disk when they would not
  fit the memory budget.

Export writes tiles directly to `<output>.partial` on the output filesystem.
Every archive is at least 16 KiB, the prefix every PMTiles client fetches first.

### Export waves

`--partition-wave N|auto` sets how many partitions export holds at once.
`auto` uses the core count, capped by how many estimated per-partition working
sets fit in a fraction of available RAM, with a floor of 6. When tylertoo
cannot probe RAM, it assumes the same 4 GiB allowance every other phase does.
Under `--profile speed` the core count alone decides. Export logs its choice
at start. Pass a smaller
number on a shared machine, or a larger one to keep more cores busy.

Coarse zooms are too small to fill the cores one at a time, so export runs
consecutive single-wave zooms together, the finest one included, and starts
collecting each zoom while the one before it finishes its last tiles. The
zooms in flight hold at most one full wave of features plus 12.5%, so
`--partition-wave` also bounds them. On the benchmark inputs this overlap
cuts level-export time by 3–11% and costs up to 4% (60–120 MiB) more peak
memory. `--profile bounded` skips it and keeps its peak. The archive is the
same byte for byte.

A partition always holds at least one whole tile, and export holds all of a
tile's features at once, so no wave setting makes one dense tile smaller.
With thinning off (`--verbatim`), the z0 tile holds every feature. If one
tile alone needs more than the machine's memory (`MemAvailable`, or a cgroup
`memory.max`), export stops right after its scan, before writing any tiles.
The error names the tile. To get past it, rebuild the overview with `tiles`
or `overview` so it keeps fewer features at that zoom:

- Turn thinning back on for the dense geometry type alone. An explicit
  thinning flag wins over `--verbatim`, so
  `--verbatim --point-thinning 4` thins only the points and keeps everything
  else verbatim. `--line-thinning 1` and `--polygon-thinning 1` do the same
  for lines and polygons. On 2M points spread over the world, this cut the z0
  tile from 2M features to 29k.
- Drop `--verbatim`.
- Raise `--min-zoom` above that zoom, so the dense coarse zooms aren't built.
  The `export-pmtiles --min-zoom` flag is different: it only declares a
  coarser minimum in the archive.

If the machine does have the memory, for example as swap,
`TYLERTOO_SKIP_MEMORY_PREFLIGHT=1` turns the error into a warning and export
tries anyway. When the figure is a `TYLERTOO_AUTO_MEM_LIMIT_BYTES` override,
export only warns, since that knob makes the automatic choices conservative
and doesn't describe the machine.

### Interrupted exports

After each finished zoom, at most once a minute, export logs a checkpoint
for `<output>.partial`. If the run stops before writing another tile, that
file is a valid archive of the completed zooms. You can serve or rename it.
Further tile writes invalidate it until the next checkpoint. PMTiles readers
reject the file in that state. If it opens, it is safe to use.

A new export moves an existing `<output>.partial` to `<output>.partial.prev`
and deletes that copy after succeeding.

## When one machine is not enough

A 19.5M-polygon country converts in about an hour on a 48-core node. The
1.58-billion-feature FTW 2025 field-boundary dataset would take an estimated
one to three days, exceeding most cluster scheduling windows. A late failure
loses the run.

A sharded build runs N jobs on N machines, then merges their output in
minutes. The most expensive zooms build in parallel, each shard uses bounded
memory and disk, and failed shards can rerun independently.

The coarse job scans and assigns levels across the full input. Pass 2 decodes
all rows, discards most, and writes only zooms below the pivot. It uses less
time and disk than a full convert but needs the same peak memory. With
`--no-drop` or a loose density budget, its cost approaches a full convert.

## Sharded builds

A shard owns a contiguous range of tile ids at a pivot zoom and all their
descendants. PMTiles Hilbert order keeps those descendants in an exact range
at each deeper zoom, so shards never share tiles. Neighboring shards both
read and clip features that cross their boundary, then emit only their own
tiles. Splitting by `--bbox` bands duplicates these features in merged edge
tiles. The coarse job owns zooms below the pivot.

### 1. Cut the shard plan

```bash
tylertoo shard-plan fields.parquet --shards 16 --pivot 6 -o shards.json
```

`shard-plan` reads Parquet footers and takes seconds even on planet-scale
input. It uses row-group bounding boxes to estimate rows per pivot tile,
cuts roughly equal ranges, and prints each range's share.

If it cannot place rows, the input lacks bounding box statistics. Re-sort
with `gpio sort hilbert --add-bbox` to add them and enable shard read pruning.
If it reports empty ranges, reduce `--shards`. Choose a pivot (default 6)
that gives each shard a few populated tiles. Zooms z4 to z8 suit most fleets.

### 2. Run the coarse job

```bash
tylertoo tiles fields.parquet coarse.pmtiles \
    --min-zoom 0 --max-zoom 14 \
    --shard coarse --shard-plan shards.json \
    --save-plan convert.plan
```

The coarse job builds zooms below the pivot and saves the dataset-wide level
assignment to `convert.plan`. Each shard replays that plan. Use the same zoom
range for every job: a lower `--max-zoom` changes the plan and shards reject it.
If no features appear below the pivot, the coarse job writes an empty archive
and exits 0.

An overview retained with `--keep-overview` contains only the coarse zooms.
To export it, set `export-pmtiles --zoom-ceiling` at or below its ceiling.

**Plan only.** Another archive can supply coarse zooms, such as aggregates
at z0 to z8 with polygons at z9 to z13. Set the pivot to the handover zoom
(`--pivot 9`). Give every job the same zoom range and generate only the plan:

```bash
tylertoo tiles fields.parquet \
    --min-zoom 9 --max-zoom 13 \
    --shard coarse --shard-plan shards.json \
    --save-plan convert.plan \
    --plan-only
```

`--plan-only` requires `--save-plan` and rejects an output path or `--shard I/N`.
It validates export flags but does not use them, and prints a plan summary
(`--verbose` adds per-level detail). Include `--shard coarse --shard-plan`
so data shards accept the plan. This skips pass 2 and export but needs the
same memory.

### 3. Run the shards

```bash
tylertoo tiles fields.parquet shard-$i.pmtiles \
    --min-zoom 0 --max-zoom 14 \
    --shard $i/16 --shard-plan shards.json \
    --plan convert.plan
```

Each shard reads row groups that intersect its range, replays the plan, and
writes its tiles. Shards with no rows write an empty archive and exit 0.
Every data shard requires `--plan` and reports mismatches for:

- a different tylertoo version or thinning option
- an input part whose path, size, mtime, row count, or row-group layout
  changed
- a `shards.json` re-cut after the coarse job ran (the error names both
  digests).

### 4. Merge

```bash
tylertoo merge fields.pmtiles coarse.pmtiles shard-*.pmtiles
```

Merge copies tiles without decoding them, skips empty archives, and rejects
duplicate tile ids, naming both archives. This catches shards listed twice
or overlapping shards from an earlier run.

Give every job the same `--name`, `--description`, and `--attribution`, or none.
An empty shard writes them too, and merge combines what the archives carry. See
[attribution](attribution.md#merged-and-pyramid-archives) for the rules,
including what merge does with names that differ.

Tile bodies match a single-machine run byte for byte, as checked by
`crates/core/tests/shard_merge_parity.rs`. The merged archive has a different
directory layout and tile order, and lacks tilestats. Generate tilestats
from it if a consumer needs them.

One known exception: a line or polygon tile over its size cap, under the
default `--size-valve merge`, can differ when a shard skips input row groups.
The valve picks merge partners by each row's gap to the previous row of the
overview, and a shard's overview holds fewer rows. Pass `--size-valve drop`
to every job, or raise the caps, when the fleet must match exactly
([#854](https://github.com/geoparquet-io/tylertoo/issues/854)).

### A Slurm fleet

Submit the coarse job, then the shards as an array job that waits for it:

```bash
coarse=$(sbatch --parsable coarse.sh)
sbatch --dependency=afterok:$coarse shards.sh
```

```bash
#!/bin/bash
# shards.sh
#SBATCH --job-name=tylertoo-shard
#SBATCH --array=0-15
#SBATCH --cpus-per-task=48
#SBATCH --mem=128G
#SBATCH --time=08:00:00

tylertoo tiles "$INPUT" "$OUT/shard-${SLURM_ARRAY_TASK_ID}.pmtiles" \
    --min-zoom 0 --max-zoom 14 \
    --shard "${SLURM_ARRAY_TASK_ID}/16" \
    --shard-plan "$OUT/shards.json" \
    --plan "$OUT/convert.plan" \
    --profile bounded --spill-dir "$SPILL"
```

Set `SPILL` to an existing directory on real disk. To rerun shard 7, submit
`shards.sh` with `--array=7`.

### Constraints

- **Line coalescing follows each shard's share.** A coalesced chain joins
  line segments from anywhere in the input and carries one segment's
  attributes. The coarse job builds every chain and saves them in the plan.
  Each data shard loads the chains of the zooms it exports, and also reads
  the row group of the segment behind each chain that reaches its tiles. A
  shard's memory therefore follows the rows it reads, as it does with
  `--no-coalesce-lines`. On 2.8 million Overture road segments at z0 to z12,
  cut into 64 shards at pivot 10 under a 12 GiB cap with 4 threads, the
  single machine peaked at 5.0 GiB and the coarse job at 3.9 GiB. The shards
  peaked at 0.75 to 3.4 GiB, median 0.96 GiB; with `--no-coalesce-lines`
  they peaked at 0.6 to 4.8 GiB, median 1.0 GiB. The largest shards were the
  ones whose range reached every row group. The plan holds the chains, 354 MB
  for that input. Clustering, `--accumulate-attribute`, and tiny-polygon
  carriers cost shards nothing extra.
- **`--tile-buffer` must be at most 256 tile pixels**, the cap for every
  export. This fits inside the two pivot tiles a shard reads around its
  range. Under `--valve-scope smooth` (the default) with a size cap, a
  shard reads nine, wide enough to fade a dense tile's thinning over the
  tiles around it (#768). On world-wide points cut into 8 shards at z6 the
  fleet then reads 27% more rows; a regional input that every shard read
  whole anyway costs nothing more. `--valve-scope tile` keeps the two-tile
  margin, and a finer `--pivot` keeps either narrower.
- **CLI only.** The Python bindings do not expose sharding.
- **Manual ranges.** `export-pmtiles --tile-range LO..HI` takes two tile ids
  at one zoom, and `--zoom-ceiling Z` emits the coarse half.

## Sizing the coarse job's memory

The streamed path runs by default when input footers declare only polygon
and/or line geometry types, with no `--cluster`, line coalescing, shared-node
collection, or `--entry-zoom` ladder. Polygons need zero thinning and no point
representation band; lines need row-group footer bounds and no sort key or
automatic ranking that applies to them. A density budget that applies to polygons
or lines also requires the table path, as do inputs above the `u32` carrier-row
limit. Other cases use the table path; #930 tracks the remaining scope.
The run logs which path it takes, and output is byte-identical to the table path.

With a bbox covering and footer statistics, polygon buildings with default
flags measured about 5–6 B/row at the end of streamed assignment: 1 for
`min_levels`, 1 for kinds only with `--save-plan` or coalescing, about 2–3 for
carriers, and under 1 for area maps. With `--no-collapse`, the measured cost
was about 2 B/row; lines measured about 9 B/row. Polygons without row-group
footer bounds measured about 10.6 B/row because nothing is freed during the
read. The run logs a hint to rewrite such input with
`gpio add bbox --force <input> <output>`. At 2.54 billion rows, planet buildings
project to about 13 GB with default flags; this is assignment memory, not a
whole-job peak.

On the table path, the coarse job holds a column-major feature table through
pass 1 and level assignment. This memory floor is independent of the shard
count. Winner grids and pass-2 buffers need additional memory. The table's
cost per input row depends on its optional columns:

| Columns | Bytes per row |
| --- | --- |
| Base: bbox center and squared diagonal (three `f64`), row index, geometry kind | 33 |
| Base plus a sort key | 41 |
| Base plus a sort key and an entry-zoom ladder | 42 |

A sort key comes from `--sort-key` or `--class-rank`. tylertoo also detects
some rankings from the schema, such as Overture road classes or places
`confidence`. Pass 1 reduces each bbox to its center and diagonal at scan
time and keeps neither the bbox nor any padding.

**For the table path, budget at least rows × 42 bytes × 3.3**, about 138 bytes per row. For 1.58
billion rows, the floor is 61.8 GiB and the budget about 204 GiB. This job ran
out of memory on a 192 GiB machine and finished on 360 GiB. A `--plan` replay
skips pass 1, but generating the plan first requires a machine with enough RAM.

That job ran when the table cost 64 bytes per row, a 94.2 GiB floor budgeted at
×2.5. #543 shrank only the table, so the multiplier rose to ×3.3 to keep the
absolute budget near its old value. The 138 bytes per row assume the smallest
saving (64 to 42). The winner grids, scan vectors, and pass-2 buffers did not
shrink. #541 and #565 had already cut the coarse job's pass-2 buffers and the density
budget's priority table, so the multiplier is conservative. Tightening it needs
a fresh billion-row run.

Before pass 1, both convert pipelines price the path that will run from the
footers and compare it with available memory. Streamed assignment uses
`streamed_bytes_per_row` for row tables and working maps, with a 1.5 multiplier
for headroom; that multiplier has not been calibrated by a billion-row run.
The table path keeps 42 B/row and a 3.3 multiplier:

- It **warns** when the path's multiplier times its floor exceeds the figure, naming the
  figure's source: `MemAvailable`, cgroup `memory.max` or `memory.high`, or
  `TYLERTOO_AUTO_MEM_LIMIT_BYTES`. With `--bbox` or `--filter` the count is an
  upper bound, so this check only warns.
- It **fails** in seconds when the floor alone exceeds a hard cgroup limit
  (`memory.max`, or v1 `memory.limit_in_bytes`), since the kernel would kill
  the job anyway.

`TYLERTOO_SKIP_MEMORY_PREFLIGHT=1` (or `true`, `yes`, `on`) turns the error
into a warning. Off Linux, the check only runs if you set
`TYLERTOO_AUTO_MEM_LIMIT_BYTES`. A `--plan` replay skips it.

**Wide property schemas need more.** The table path's 3.3 multiplier assumes buffered rows
are mostly geometry. A buffered row also carries every kept property column,
so a schema with dozens or hundreds of columns can cost far more per row.
Under `auto`, pass 2 measures this cost and spills mid-pass when it would
exceed the budget (#626). To size a machine for it:

- Run once over a subset with `TYLERTOO_PROFILE_JSON` set. It reports the
  measured cost as `pass2.sink.bytes_per_row`, and the info log prints
  `pass2 sink: measured N B per buffered row`. Multiply it by the buffered
  row count the plan expects.
- Drop columns you never style on with `--include-property` or
  `--exclude-property`. tylertoo never decodes an excluded column.
- Skip pass 2 in the coarse job with `--save-plan PATH --plan-only`. It stops
  after level assignment, so property width costs it nothing. The pass-1
  floor and the preflight still apply.

On the table path, the pass-1 feature table is still neither measured per schema nor spillable
(#543).

**Size from the job's own peak, not its `MaxRSS`.** The 64-byte floor that
calibrated the budget came from the process's resident set, and the multiplier
from a cgroup kill.
Both describe tylertoo's own memory. Under Slurm on cgroup v2, `MaxRSS` also
counts reclaimable page cache. A job that moves tens of GiB can report a
`MaxRSS` at the cgroup ceiling while the process is ten times smaller. Size
from `true_peak_mib` or `true_anon_peak_mib` in a `TYLERTOO_PROFILE_JSON`
capture. See [reading a job's MaxRSS](#reading-a-jobs-maxrss).

**Line coalescing needs extra memory.** tylertoo enables it by default. Below
the coalescing ceiling, line geometry stays resident through pass 1, costing up
to `--coalesce-max-level-rows` × 512 bytes, or about 1.2 GiB at the defaults.
The chain stage peaks at 16 to 29 times that amount. See the
[tuning reference](../OVERVIEW_TUNING.md). Add this to the budget for
line-heavy inputs, or use `--no-coalesce-lines`. Above the ceiling, tylertoo
skips coalescing.

## Reading a job's MaxRSS

The `MaxRSS` a scheduler reports can measure more than tylertoo's memory.
One `--profile bounded` coarse job over 134M features was modeled at about
10 GiB. It finished inside a 192 GiB Slurm cgroup with
`MaxRSS 201,321,784 K` and was not killed. Page cache likely made up most of
that charge, but the run recorded no breakdown to confirm it.

tylertoo maps none of its data files. It reads the input and the intermediate
overview, writes spill files, and writes the archive with ordinary `read` and
`write` calls. That data stays out of the process's resident set. The kernel
still caches those pages and charges them to the job's cgroup. Whether
`MaxRSS` includes that cache depends on how Slurm gathers it:

| Slurm setup | `MaxRSS` source | Includes page cache |
| --- | --- | --- |
| `jobacct_gather/cgroup`, cgroup v2 | `memory.current`, or `memory.peak` where available | Yes, unless `JobAcctGatherParams=no_file_cache` |
| `jobacct_gather/cgroup`, cgroup v1 | `total_rss` from `memory.stat` | No |
| `jobacct_gather/linux` | `/proc/<pid>/statm` summed over the job | No |

On a compute node, `stat -fc %T /sys/fs/cgroup` prints `cgroup2fs` on
cgroup v2. `scontrol show config` lists `JobAcctGatherType` and
`JobAcctGatherParams`.

On cgroup v2, a `MaxRSS` at the ceiling can be harmless cache. Setting
`JobAcctGatherParams=no_file_cache` in `slurm.conf` subtracts that cache from
the report. It also stops Slurm from reading `memory.peak`, so Slurm can miss
short spikes. On cgroup v1 or `jobacct_gather/linux`, a `MaxRSS` at the
ceiling is the job's own memory. Treat it like an out-of-memory failure.

The cgroup kills the job when it cannot reclaim enough of the charge. The
kernel drops clean page cache first. These parts are harder to reclaim:

- Anonymous memory, the heap that `--profile` bounds.
- tmpfs files. Spill files or an intermediate overview in a tmpfs `TMPDIR`
  count as shared memory, and only swap can reclaim them.
- Dirty pages and pages under write-back, such as the archive's latest writes. They must
  reach disk first.
- Kernel memory charged to the cgroup.

### Get the breakdown

With `TYLERTOO_PROFILE_JSON` set, the profile samples anonymous memory every
250 ms. At each phase boundary it also records the resident set's split and
the cgroup's own accounting:

```bash
TYLERTOO_PROFILE_JSON=profile.jsonl \
  tylertoo tiles in.parquet out.pmtiles \
  --profile bounded --layer-name fields
# convert carries rss_sampler at the top level,
# export carries it under .export
jq '(.rss_sampler // .export.rss_sampler)
    | {true_peak_mib, true_anon_peak_mib,
       phase_anon_peaks_mib, phase_rss_breakdown,
       phase_cgroup}' profile.jsonl
```

The export line of a run over the `sharding-grid` test fixture on a cgroup v1
host, with `phase_rss_breakdown` trimmed to one phase:

```json
{
  "true_peak_mib": 139.01171875,
  "true_anon_peak_mib": 93.41015625,
  "phase_anon_peaks_mib": { "finalize": 65.171875, "levels": 93.41015625, "scan": 23.796875 },
  "phase_rss_breakdown": {
    "levels": { "anon_kib": 64068, "file_kib": 46696, "rss_kib": 110764, "shmem_kib": 0, "swap_kib": 0 }
  },
  "phase_cgroup": {}
}
```

| Field | Meaning |
| --- | --- |
| `true_anon_peak_mib`, `phase_anon_peaks_mib` | The process's sampled heap peak. Size jobs from these, or from `true_peak_mib`, plus headroom. |
| `phase_rss_breakdown` | The resident set at the end of each phase, where `anon_kib` + `file_kib` + `shmem_kib` = `rss_kib`. This is a snapshot, not a peak. Above, `levels` peaked at 93.4 MiB of anonymous memory and ended at 62.6 MiB. `file_kib` is the binary's code. A nonzero `swap_kib` means the run already exceeded its budget. |
| `phase_cgroup` | cgroup v2 only. `memory_current_bytes` and `memory_peak_bytes` match what Slurm reports. `anon_bytes`, `file_bytes`, `file_dirty_bytes`, `file_writeback_bytes`, and `shmem_bytes` break that charge down. |

To diagnose a high `MaxRSS`:

1. If `true_anon_peak_mib` approaches the limit, the profile is not holding
   memory down. Report it with `profile.jsonl` attached.
2. On cgroup v2, read `phase_cgroup`. If `file_bytes` covers the gap between
   `anon_bytes` and `memory_current_bytes`, the gap is clean cache and the job
   is healthy. A large `shmem_bytes` means spill files sit on tmpfs. Point
   `--spill-dir` or `TMPDIR` at real disk. Large `file_dirty_bytes` plus
   `file_writeback_bytes` means writes outrun the disk.
3. On cgroup v1 or `jobacct_gather/linux`, `MaxRSS` should sit close to
   `true_peak_mib`. A much higher figure means another process shares the
   job's accounting.

Off Linux, `phase_anon_peaks_mib` and `phase_rss_breakdown` are empty and
`true_anon_peak_mib` is `null`. `phase_cgroup` is empty unless the process
runs in a cgroup v2 hierarchy whose memory files it can read.

tylertoo does not call `posix_fadvise(DONTNEED)` to shrink the reported
figure. Deleting the spill files and the intermediate overview after use
frees their cache outright. Pass 2 reads the input again for each level, so
evicting its cache would turn cache hits into disk reads. The archive's last
pages are still dirty, and `DONTNEED` leaves dirty pages in place.
