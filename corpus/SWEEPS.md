# Parameter sweeps — the shipped-default decisions

Single home for the corpus sweeps that set the engine's default knob
values. Each section states the decision, the evidence, and where the
renders/artifacts live. The knobs themselves are documented in
`docs/reference/tuning.md`; the code constants live in
the core option structs in `crates/core/src/overview`; the CLI reads their
defaults.

Generated artifacts referenced here are **not committed**: rebuild the
corpus with `corpus/fetch.sh` + `corpus/optimize.sh`, goldens with
`corpus/goldens.sh`, per-level metrics (`corpus/V2_METRICS.md`) with
`corpus/render.py`, and a fresh correctness report
(`corpus/V1_RESULTS.md`) with `corpus/verify.sh`. Metric definitions:
`corpus/METRICS.md`. Historical point-in-time snapshots:
`context/archive/corpus/`.

---

## Decision 1 (superseded by 14): `--line-thinning 1.0` (retuned from 2.0)

**Sweep:** `--line-thinning` ∈ {1, 2, 4} × `--simplify-factor` ∈
{0.5, 1.0, 2.0} on `lines-portland-medium` (295,881 Overture road
segments), duplicating mode, z0–14, auto-ranking on. Rendered at
levels 2/4/6/8 (z4/z6/z8/z10) in magnified and true-scale modes
(contact sheet: `corpus/data/renders/sweep.html`, regenerable via
`corpus/render.sh`).

**Decision (maintainer render review, 2026-07-02):** ship `lt=1.0`.
At 1.0, road networks stay visibly more continuous at coarse zooms;
the true-scale strips showed the extra density costs little
legibility. Feature counts depend on `lt` only (`sf` changes
vertices/bytes, not survival):

| level | zoom | lt=1 | lt=2 | lt=4 |
|--:|--:|--:|--:|--:|
| 2 | 4 | 55 | 45 | 32 |
| 4 | 6 | 1035 | 853 | 512 |
| 6 | 8 | 17614 | 14032 | 7458 |
| 8 | 10 | 137854 | 120294 | 70313 |
| 10 | 12 | 250559 | 242545 | 218005 |
| 12 | 14 | 295881 | 295881 | 295881 |

At coarse zooms (z2–z7) our counts sit far below tippecanoe's
(tippecanoe keeps a near-constant ~15–18k segments per zoom,
tile-budget driven); from z8 our counts cross tippecanoe's and peak
~3× at z10 — the mid-zoom plateau that motivated Decision 2.

Full tables: `context/archive/corpus/SWEEP_NOTES.md`.

## Decision 2 (superseded by 11): `--drop-rate 1.65` (Q2 density budget)

Superseded by [Decision 11](#decision-11-superseded-by-14---drop-rate-25-for-the-points-only-budget).

**Sweep:** `--drop-rate` ∈ {off, 1.55, 1.60, 1.65, 1.80, 2.50} on
`lines-portland-medium` (duplicating, lt=1, auto-rank, z0–14);
ratio = ours / tippecanoe distinct-feature count at matching zoom:

| rate | z8 | z9 | z10 | z11 | z12 |
|--:|--:|--:|--:|--:|--:|
| off (cell-winner only) | 1.20 | 2.89 | 3.57 | 2.10 | 0.98 |
| **1.65 (shipped)** | **1.00** | **1.21** | **1.03** | **0.67** | **0.42** |
| 2.50 (tippecanoe's nominal) | 0.08 | 0.15 | 0.20 | 0.19 | 0.18 |

**Decision (2026-07-02):** ship `1.65`. It lands the worst offenders
(z9 at 1.21×, z10 at 1.03×) in band and moves z8 to 1.00, accepting
z11 at 0.67×. Tippecanoe's nominal 2.5 over-thins catastrophically
here because our budget anchors on the full canonical count `N`
(every feature appears at the finest level), not a per-tile basezoom
count. Coarse zooms (z2–z7) are cell-winner-limited and byte-identical
with or without the budget. File-size effect: Portland lines
duplicating 110.07 → 71.91 MB (−34.7 %).

Points barely feel the budget (already thinned hard by
`--point-thinning`); NYC point over-retention was assigned to
clustering (Decision 3) instead.

Full calibration tables: `context/archive/corpus/SWEEP_NOTES.md` (Q2
section).

## Decision 3: `--point-thinning 16.0` when `--cluster` is on

**Sweep:** NYC POIs (`points-nyc-medium`, 458k) with `--cluster` at
`pt` ∈ {4, 16, 48}; each 4× step in the factor shifts the whole
density ladder about two zooms.

**Decision (maintainer render review, 2026-07-03, PR #172 line):**
with clustering, absorbed points are summarized into `point_count`
rather than discarded, so a sparser grid is pure win; `16 × GSD`
(≈ one dot per ~16 display pixels, near supercluster's ~40 px default
radius) gives the familiar graduated-cluster look. Without
`--cluster` the default is now `2.0` (Decision 14; a coarse grid would *discard*
data). Pass `--point-thinning` explicitly to override in either mode.

## Decision 4 (superseded by 14): coalescing junction hardness, `--coalesce-junction-angle 0` (junction continuation OFF)

**Sweep:** Portland roads rendered with junction continuation at 0°
vs 30° (`corpus/data/bench/q3/portland-roads-junction{00,30}.pmtiles`,
regenerable).

**Decision (maintainer render review, 2026-07-03, commit c0b4e3a):**
ship `0` — junctions terminate chains (strict degree-2 chaining),
preserving network topology. Continuation (30°) produced giant
arterial strokes at z0–z1 but over-merges through genuine turns and
smears attributes across crossings. Line coalescing itself remains
**ON by default** (same review: defaults should look right); opt out
with `--no-coalesce-lines`.

## Decision 5: opt-in `zoom-scaled`; `constant` remains the default

**Sweep:** `--row-group-size` ∈ {10k, 25k, 50k, 100k} and the new
`--row-group-size-policy zoom-scaled` on all four benchmark datasets
(points-nyc, lines-portland, polygons-portland, polygons-ftw-moldova),
duplicating mode, z0–14, default knobs. Measured against real S3
(us-east-2) with the #200 harness: DuckDB cold requests/bytes/wall
per viewport.

**Request counts (cold, median of 3):**

| dataset | viewport | z | rg10k | rg25k | rg50k | rg100k | zoom-scaled |
|---|---|---|---|---|---|---|---|
| points-nyc-medium | regional | 11 | 38 | 22 | 20 | 14 | **14** |
| points-nyc-medium | street | 14 | 46 | 32 | 22 | 16 | **46** |
| lines-portland-medium | regional | 11 | 32 | 20 | 14 | 8 | **8** |
| lines-portland-medium | street | 14 | 27 | 21 | 15 | 15 | **27** |
| polygons-portland-medium | street | 14 | 33 | 33 | 33 | 21 | **33** |
| polygons-ftw-moldova-large | regional | 9 | **52** | 32 | 22 | 12 | **12** |
| polygons-ftw-moldova-large | street | 14 | 25 | 24 | 23 | 13 | **25** |

**Bytes fetched (cold, median of 3):**

| dataset | viewport | z | rg10k | rg25k | rg50k | rg100k | zoom-scaled |
|---|---|---|---|---|---|---|---|
| points-nyc-medium | street | 14 | **5.1 MB** | 8.0 MB | 11.0 MB | 15.9 MB | **5.1 MB** |
| lines-portland-medium | street | 14 | **4.5 MB** | 9.2 MB | 13.2 MB | 27.0 MB | **4.5 MB** |
| polygons-portland-medium | street | 14 | **6.7 MB** | 16.7 MB | 34.2 MB | 39.3 MB | **6.7 MB** |
| polygons-ftw-moldova-large | regional | 9 | 7.1 MB | 8.5 MB | 8.5 MB | 8.5 MB | 8.5 MB |
| polygons-ftw-moldova-large | street | 14 | **2.0 MB** | 4.3 MB | 12.3 MB | 12.6 MB | **2.0 MB** |

World viewports: all policies identical (row count < any cap).

**Storage (local, file / footer / RGs):**

| dataset | rg10k | rg100k | zoom-scaled |
|---|---|---|---|
| points-nyc-medium | 78.95 MB / 121 KB / 116 | 73.92 MB / 28 KB / 23 | 76.98 MB / 82 KB / 77 |
| lines-portland-medium | 73.21 MB / 81 KB / 81 | 71.28 MB / 21 KB / 17 | 72.39 MB / 54 KB / 52 |
| polygons-portland-medium | 186.68 MB / 156 KB / 148 | 180.75 MB / 24 KB / 20 | 184.78 MB / 121 KB / 114 |
| polygons-ftw-moldova-large | 293.65 MB / 248 KB / 167 | 292.23 MB / 40 KB / 24 | 292.52 MB / 151 KB / 100 |

File size: negligible (2–6% variation). Footer: linear in RG count but
small either way (<250 KB on the 294 MB Moldova file).

**Decision (2026-07-04, #202):** ship `zoom-scaled` as **opt-in**; keep
`constant` as the default. `zoom-scaled` doubles the
row-group cap per zoom step below the finest level, so coarse bands —
read mostly whole by wide viewports anyway — become fewer, larger row
groups, while the finest level keeps tight bbox pruning:

- Coarse/regional: matches rg100k request counts (Moldova regional
  52 → 12 requests, 77% reduction).
- Fine/street: maintains rg10k byte counts (Portland polygons 6.7 MB
  vs rg100k's 39.3 MB, 6× less).
- Best of both: the lowest wall times across the sweep on street
  viewports (fewer bytes trumps fewer requests at the canonical level).

The constant policies are a tradeoff: rg100k cuts requests but pulls
3–6× more bytes at fine zoom (wider row groups mean coarser pruning);
rg10k keeps bytes tight but pays 2–4× more round trips on coarse/mid
viewports. `zoom-scaled` gets both — request efficiency at coarse zoom,
byte efficiency at fine zoom.

**Why opt-in (for now):** the sweep confirms the win, but the policy is
new; shipping it as the default would be a behavior change to all users
without a bake-in period. The option is there, documented, and proven;
it can be promoted to the default in a subsequent release once real-world
usage confirms no edge-case surprises.

Raw data: `corpus/data/bench/sweep202/{rg10k,rg25k,rg50k,rg100k,zoom-scaled}/`
(local), `s3://tylertoo-bench/sweep202/` (remote, can be deleted after
this decision is final).

## Decision 6 (dot-fill recipe superseded by 8): `--polygon-visibility 2.0` (retuned from 4.0) + the coarse-zoom dot-fill recipe (issue #259)

**Sweep (2026-07-15):** `--polygon-visibility` ∈ {4 (old default), 2, 1,
0+`--collapse`} on `polygons-ftw-moldova-large` (631,910 field polygons)
and `overture-germany-buildings` (59,032,924 footprints, the #250 demo
fixture), duplicating mode, z0–14, all other knobs default. Reports +
uncapped PMTiles exports + level renders.

**Root cause first.** The #259 hypothesis was that `--drop-rate` ×
`--drop-gamma` needed retuning at the coarsest levels. The sweep
disproves that: on the default Germany run **every level is
visibility-gate-limited far below its density budget** (z10: 145k written
vs 7.96M budget; only z13 approaches it), so the budget knobs have no
coarse-zoom effect at all. Two mechanisms empty coarse zooms for
small-polygon layers: the assign-time gate (`diag >= pv × GSD`) and the
write-time RDP collapse (simplified geometry below the 1 × GSD tolerance
is dropped — an effective ~2 × GSD survival bar on real shapes). The
#250 demo's `--drop-rate 1.3` merely inflated budget-bound mid zooms
(+13 % rows on Moldova) without changing coarse fill.

**pv sweep, Moldova (written features; no collapse unless noted):**

| zoom | pv=4 (old) | pv=2 | pv=1 | pv=0 + collapse |
|--:|--:|--:|--:|--:|
| 2 | — | — | — | 614 |
| 3 | — | 3 | 3 | 2,266 |
| 4 | 36 | 188 | 188 | 4,225 |
| 5 | 978 | 3,138 | 3,133 | 6,971 |
| 6 | 8,005 | 10,947 | 10,885 | 11,502 |
| 7 | 18,859 | 18,819 | 18,758 | 18,979 |
| 12 | 232,107 | 232,107 | 231,359 | 232,107 |

File size: 267.4 → 267.7 MB (pv 4→2, +0.1 %). **pv=1 ≡ pv=2 in output**
(188 vs 188 at z4): everything the lower gate admits below ~2 × GSD is
RDP-collapsed at write time anyway — pv=1 only *wastes* density-budget
slots on doomed candidates (z12: 231,359 vs 232,107 written). So 2.0 is
the natural floor while collapse is off.

**Germany buildings, pv 4→2:** z8 917 → 4,257 (4.6×), z9 15k → 48k
(3.2×), z10 145k → 424k (2.9×), z11 1.14M → 3.05M (2.7×), z12 6.9M →
18.7M (2.7×); z13/z14 ~unchanged (budget-capped / canonical). Pyramid
starts z6 instead of z7. Cost: +14.5 % rows, +12.8 % overview bytes
(11.91 → 13.43 GB), +6.6 % convert wall (242 → 258 s).

**Decision:** ship `--polygon-visibility 2.0`. The old 4.0 gate was
strictly stricter than what write-time simplification can ever emit —
it starved z8–z12 for zero benefit. 2.0 aligns the eligibility gate with
the write-time survival bar (and with the line gate).

**The country view needs the recipe, not a gate.** No gate value can put
a 20 m building on a z4 map as a polygon. At the time of this sweep, the dot-fill recipe was
`--polygon-visibility 0 --collapse` (+ `--max-tile-size 500K` on export,
+ a circle layer in the style): every Germany level populates (z0 = 581
dots, z4 = 128,886, z6 = 1.07M), z6–z13 land exactly on the budget
ladder `N/1.65^(14−z)` at the then-default 1.65, with visible gamma-fair
density structure
(Ruhr/Berlin denser, rural protected), at +31 % overview bytes / +40 %
convert wall on Germany and **+0.3 % bytes** on Moldova. Uncapped coarse
dot tiles reach 12 MB (Germany z6) — hence the 500K cap in the recipe,
now the default (#280), applied as a spatially even stride of the dots.
`--collapse` stays opt-in per spec Q4 (§7.5: type collapse MUST be
producer-opt-in); the demo viewer gained the circle layer, and the
empty-level WARN now points at the recipe. Tippecanoe fills the same gap
by default with tiny-polygon *placeholder squares* (type-preserving) —
recorded as future work in `context/ARCHITECTURE.md` (refs #85/#177,
#246).

Raw artifacts: `corpus/data/bigbench/sweep_scratch/` (not committed).

---

## Decision 7 (premise superseded): auto `--in-flight-batches` stays clamped to 4–16 (issue #648)

`IN_FLIGHT_BATCHES_MAX = 16` was justified by "the single-threaded parquet
writer caps the achievable speedup". The writer has encoded row groups and
WKB in parallel since #296 and #304, so that reason no longer held. The cap
was re-measured instead of reworded.

**What the knob controls.** `in_flight` is the depth of the bounded channel
between the read side and the consumer, in both passes. The pass-2
consumer takes one batch at a time and parallelizes inside it, so depth
sets read-ahead only. It cannot add compute parallelism.

**Sweep (2026-10-11):** `tylertoo overview` at `d7817bf` (release build),
all knobs default except `--in-flight-batches` ∈ {4, 8, 16, 32, 64}. Three
interleaved repetitions on a 16-thread AMD Ryzen 7 7840HS with 54 GB RAM
and NVMe storage, where auto resolves to 16. Wall time and MaxRSS come from
`/usr/bin/time`; values are the median of three.

| input | rows | 4 | 8 | 16 | 32 | 64 |
|---|--:|--:|--:|--:|--:|--:|
| `overture-germany-segments` wall (s) | 19,243,535 | 16.6 | 16.4 | 16.0 | 16.2 | 16.2 |
| `overture-germany-segments` MaxRSS (GiB) | | 1.75 | 1.76 | 1.77 | 1.77 | 1.80 |
| `fieldmaps-adm4` wall (s) | 363,783 | 38.5 | 39.6 | 38.7 | 37.5 | 38.3 |
| `fieldmaps-adm4` MaxRSS (GiB) | | 5.26 | 5.27 | 5.29 | 5.30 | 5.24 |

Run-to-run spread was about ±1 s, plus one outlier per input (32.6 s at
depth 64 on Germany, 63.3 s at depth 16 on adm4) that the median absorbs.
Wall time is flat from 4 to 64 on both inputs. MaxRSS is flat
too: the pass-1 tables and the pass-2 output sinks set peak memory, not
the 8,192-row read batches.

**Decision:** keep the clamp at `[4, 16]`. Depth past the core count
bought no throughput, so the ceiling is a memory bound on wide machines.
Without it a 128-core box would auto-size to 128 resident batches, which
costs real memory when rows carry large geometries. An explicit
`--in-flight-batches N` still goes past the cap.

Raw artifacts: `corpus/data/bigbench/sweep_scratch/sweep.sh` and
`sweep.tsv` (not committed).

**Superseded premise (#494, 2026-10-16).** This sweep measured depth as
read-ahead only. Since #494, pass 2 gives half of `in_flight` to a window of
batches its consumers process at once (`pipe::split_in_flight`), so depth now
sets compute concurrency too, and the flat curve above no longer predicts
it. The clamp is unchanged until this decision is re-swept against the
window.

## Decision 8: keep lines and polygons; merge oversized tiles (issue #745)

Before #745, polygon coverages (admin areas, parcels, and fields) had
holes at coarse and middle zooms. The density budget thinned every kind,
so `fieldmaps-madagascar-adm4` kept 865 of 17,465 polygons at z8 (#572),
and a tile over the size cap dropped its smallest features in one pass
without measuring the tile again (#246). The measurements and harness are in
`benchmarks/coalesce/` (`run_matrix.py`, `tile_metrics.py`, and
`render_coverage.py` reproduce them); the tables are in
[the archived coalesce investigation](../context/archive/bench/coalesce-RESULTS.md).

The comparison covered three convert settings and, initially, four ways to
handle an oversized tile:

- `C0`: the defaults before #745.
- `C1`: the density budget thins points only (as tippecanoe's `-r`), and
  polygons too small for a level, or removed by the gate and thinning,
  become placeholder squares.
- `C2`: `C1` with no polygon visibility gate and no polygon thinning, so
  every polygon reaches every level.
- `drop`, and three merging valves after tippecanoe's
  `--coalesce-densest-as-needed`: a per-tile threshold (`tile`), one
  threshold per zoom from a measuring pass (`zoom`), and a per-zoom
  threshold predicted from the scan (`hybrid`).

The benchmarks used release builds with glibc (the host had no musl
toolchain), z0–z12 unless noted, and a 500K uncompressed tile cap. Each run
waited for a quiet machine and had elapsed-time and RSS limits. Drawn-area
share measures how much of the source area each tile covers, with both
rasterized at 128 px per tile.

The measurements showed the following:

- On Madagascar the holes come entirely from convert: no tile is over the
  cap at z8, so the size valve never runs there. At z8, the previous defaults miss
  48.6% of the area; `C1` and `C2` miss 0.23%.
- `C1` or `C2` with `drop` gives less coverage than the previous defaults at coarse zooms on dense
  data (FTW Moldova z6: 0.41 and 0.37 of the area drawn, against 0.56):
  more polygons reach export, and the drop valve removes more of them.
  The convert change needs a merging valve.
- `zoom` cost 2–5× the export time of `drop` and scored worst on tile-seam
  color changes: one dense tile sets the threshold for the whole zoom and
  over-merges it. `hybrid` cost more than `tile` without improving coverage.
  Both were removed.
- `C2` improves coverage only slightly over `C1`. Moldova z6: 0.82 against 0.79 of the area
  drawn. NZ Parcels, palmerj's three Auckland z12 tiles: 97.3–97.9%
  against 97.1–97.7%. But `C2` nearly doubles export time again (NZ:
  181 s against 96 s).
- Cost of `C1` + merge compared with the previous defaults, end to end (convert + export):
  1.33× on Moldova (632k fields), 1.06–1.49× across Mato Grosso subsets
  from 0.25M to 4.58M rows (1.31× at 4.58M), linear in input size. Peak
  RSS, set by convert, rose 6% on Moldova and 23% at 4.58M rows. Those
  runs rounded the merge threshold up to a power of two. The shipped
  threshold uses the quantile gap plus one. This adds up to 14% on the
  densest inputs (about 1.66× at 2M and 1.49× at 4.58M), with no measurable
  time increase on Moldova or NZ. It merges 5–11% fewer features (`RESULTS.md` § Merge
  threshold).
- Row order: on shuffled input the merge targets are arbitrary and tile-
  edge color changes appear even at z10 (seam excess 0.24 against 0.00
  for Hilbert order), so convert warns on unsorted input and the docs
  recommend `gpio sort hilbert`.
- Compared with tippecanoe 2.79.0 (`--coalesce-densest-as-needed
  -M 2000000`, scored the same way), on the three Auckland z12 tiles:
  tippecanoe 99.5–99.6%, `C1` 97.1–97.7% (97.3–97.9% with polygon
  thinning off, as shipped). The gap is slivers between
  neighboring parcels, each simplified on its own (#450). A
  `--simplify-factor` sweep on an Auckland subset measured coverage with the
  shipped defaults: 87.4% at 2, 97.6% at 1, 98.9% at 0.5, 99.5% at 0.25,
  flattening at about 99.65% by 0.1, and 99.99% at 0 (no simplification:
  the tile grid snaps shared borders identically). Time and memory rise as the factor falls toward
  0.1; at 0 export costs about what it does at 1, but every overview level
  stores full-resolution geometry (NZ: overview 7.9 GB against 2.9 GB;
  convert 19 GiB under the default memory profile, 4.9 GiB with
  `--profile bounded`). tippecanoe took 31.7 min on NZ Parcels; tylertoo
  about 2 min.
- Missing coverage at z4–z8 (#450 phase 0). Input: fieldmaps Madagascar
  adm4, 17,465 polygons. Metric: `tile_metrics.py`, mean over the tiles with
  at least 1% source cover (nearly every tile at each zoom). Missing area
  at the default is 11.78 / 4.46 / 1.73 / 0.64 / 0.29% at z4–z8; at factor
  0.25 it is 2.17 / 0.85 / 0.29 / 0.11 / 0.07%; at factor 0 it is
  0.44 / 0.07 / 0.07 / 0.04 / 0.02%. With `--coverage-fill` it is
  0.03–0.05% at the default and 0.01–0.02% at factor 0, so residual
  missing coverage with the fill on adm4 is 0.01–0.05%. Without the fill
  the loss includes placeholder-square gaps (#750). Archive 26.9 MB default,
  29.3 MB at factor 0.25, 33.5 MB at factor 0. Commands are in
  [the archived coalesce investigation](../context/archive/bench/coalesce-RESULTS.md).
- `--polygon-visibility 0` once kept placeholder squares alive at every
  coarse cascade level (#749), drawing small features as very large
  squares. The cascade now dithers on canonical polygon parts, retaining
  their identity through repair splits and earlier part drops. The `C2`
  recipe was dropped from the docs because of that bug and because `--simplify-factor`
  closes more of the gap at a lower cost.

  The archive decay check now follows the same tiny-square feature ids
  across zooms, excluding newly collapsed polygons and large source squares.
  Moldova `pv0` passes without an exemption (z8 cohort 70 → z5 2), while
  main's open-buildings verbatim defect still fails (148 → 145). This does
  not change the sweep measurements or Decision 12's export defaults.

- Polygon thinning: a thinning cell keeps one polygon by bbox center, so on
  NZ Parcels, a parcel inside a ring-shaped neighbor was removed from every
  coarse level and drew as a hole at all simplification settings (worst
  sampled z12 tile 94.0%). `--polygon-thinning 0` raised that tile to
  97.05% at no cost (NZ 106 s against 110 s, Moldova +2%, same memory,
  archive +0.6%), and tippecanoe does not thin polygons either.

**Decision:** ship `C1` with polygon thinning off, and the per-tile `merge`
valve, as the defaults.
The density budget thins points only (`--drop-lines` and `--drop-polygons`
apply the budget to lines and polygons); `CollapseMode::Auto` makes placeholder squares (points under
an entry-zoom ladder); `--size-valve merge` merges oversized tiles, with
`--size-valve drop` to preserve each retained feature's attributes. The default simplification
tolerance (Decision 1) is unchanged: slivers at the default are mostly
narrower than a pixel. The tolerance applies to every geometry class, so
reducing it increases memory use and file size across the dataset. The
values `0.25` and `0` were recipes from this sweep. For current choices,
see `docs/reference/tuning.md#geometry-detail`.
Issue #450 tracks simplifying shared borders identically.

## Decision 9: cap the compressed tile at 500K, with a 2M raw backstop (issue #761)

tippecanoe's `-M 500000` limits the gzip-compressed tile. tylertoo's default
limited the raw MVT to 500K, about twice as strict on dense polygons, which
compress roughly 2:1 (4:1 at `--simplify-factor 0`). The defaults are now
`--max-compressed-tile-size 500K` and `--max-tile-size 2M`. The raw cap is a
backstop for clients, which decode the raw tile; tippecanoe has none.

Measured with the coalesce benchmark (`benchmarks/coalesce/`, one repeat per
cell, the binary of PR #770), against the committed `baseline/full.json`:

| Input | Cap | Export | Merged features | Oversized tiles | PMTiles |
|---|---|---|---|---|---|
| Madagascar adm4 | 500K raw (before) | 2.07 s | 47,441 | 12 | 25.5 MB |
| | 500K gzip | 1.93 s | 2,943 | 1 | 27.0 MB |
| | 500K gzip + 2M raw | 1.97 s | 6,058 | 2 | 26.9 MB |
| FTW Moldova | 500K raw (before) | 6.83 s | 901,431 | 83 | 85 MB |
| | 500K gzip, with or without 2M raw | 6.44–6.57 s | 489,695 | 27 | 96 MB |
| NZ Parcels | 2 MB gzip (its benchmark cap) | 97.1 s | 2,487,951 | 55 | 1,425 MB |
| | 500K gzip, with or without 2M raw | 99.5 s | 8,392,039 | 382 | 1,198 MB |

- The raw backstop changed no byte on Moldova or NZ, and 3,115 merges on
  Madagascar.
- Coverage held within the noise floor everywhere. The rendered windows on
  Moldova are unchanged, and NZ Auckland z10 misses 27.3% of its area
  against 28.2%. Drawn share per tile on Moldova z6 is 78.6% against 78.9%,
  and on NZ z10 99.5% for both. Moldova's z8 seam colour changes fall
  from 0.39 to 0.00, since fewer features take on a neighbour's attributes.
- Archives grow 6–12% on Madagascar and Moldova: tiles keep more of their own
  features. Caps are flags, so a smaller archive is one setting away.
- NZ's benchmark keeps its 2 MB gzip cap; under the new default it would
  merge 3.4× as many features.

## Decision 10: the coverage fill is opt-in (issue #750)

After #745, placeholder squares stood in for polygons too small for a level,
but they sat where those polygons were. In dense blocks they overlapped one
another and left gaps: Auckland parcels missed 28% of their area at z8 and
z10. `export-pmtiles --coverage-fill` draws, under each tile's features, the
area its child tiles cover (`overview/export/coverage_fill.rs`).

Measured with #760's harness (`benchmarks/coalesce/run.py`, a `fill`
setting on the full profile's datasets), against the defaults:

- Coverage: Auckland city z8/z10/z12 missing 28.5% / 28.2% / 3.2% → 0.0% /
  0.1% / 0.1% (tippecanoe 5.7% / 0.0% / 0.6%); Upper North Island z3
  13.3% → 0.5% (tippecanoe 12.1%); Madagascar z3 23.5% → 0.2%. Added
  area stays at 1% or under on all three.
- Cost, end to end: NZ 107.0 s → 125.5 s (+17%); archives +4%; export
  peak memory +26% (6.4 → 8.0 GiB). Under #761's default caps (NZ's
  benchmark cap did not change), Madagascar export 1.99 s → 2.28 s
  (+10% end to end), export memory 0.44 → 0.76 GiB.
- FTW Moldova, whose fields are smaller than a pixel at coarse zooms: the
  missing share halves (z3 15.8% → 7.7%), but added area grows (+51% →
  +61%) and the archive grows 19%. Under #761's caps the export takes
  6.5 s → 11.2 s (1.55× end to end), export memory 1.8 → 2.4 GiB; under
  the old 500K raw cap it took 2.2× as long. tippecanoe cannot tile this
  input (#760).

What shaped the cost and the coverage:

- The fill takes only the room the tile's own features leave. The size
  valve fits them first, exactly as without a fill, and the fill sheds its
  smallest features until the tile fits, so it never makes the valve merge
  or drop a real feature. An earlier version sized the valve on the
  features' share of the cap left after the fill; on attribute-heavy tiles
  that merged real features to make room. So the fill needs headroom:
  Madagascar admin-4 at z4 misses 0.01% of the area z8 draws (tile by tile)
  under a 500K compressed cap, and 8.6% under a 500K raw cap, where the
  coarse tiles are nearly full (12.8% without the fill).
- Douglas–Peucker's shrinkage of convex blobs, a third of their area a few
  pixels across, is credited back as squares; without that the fill lost
  23% of its area by z5. The credit lands where the area was lost: a shaved
  run's area along the run, as trapezoids against the chord that replaced
  it. A cell's excess spills into nearby cells, so the fill keeps its area
  within about 2% from z11 to z3 on Moldova.
- Squares that touch are dissolved with each other and with the shapes they
  touch, and the fill takes at most a quarter of the cap. Before that the
  fill carried 14.4M vertices up the zooms on Moldova and the export took
  18.1 s against 6.7 s without the fill; after, 9.2M and 15.8 s. Most of the
  rest was the merge valve grinding on tiles that could not fit, fixed in
  #758.

The fill stays opt-in. The Moldova over-draw (#762) and the overview's
inability to tell a dense coverage from scattered sub-pixel polygons keep it
so.

## Decision 11 (superseded by 14): `--drop-rate 2.5` for the points-only budget

**Measurement (2026-11-13):** main @ `95cbd607` against tippecanoe 2.79.0,
changing only the drop rate from 1.65 to 2.5:

- On 882k Overture places around Mexico City, 1.65 kept 2-12x
  tippecanoe's distinct points at z0-z13 (12.1x at z6, 5.3x at z10,
  2.3x at z12). At 2.5, z6-z13 are within 1% of tippecanoe by distinct
  feature ids, and the archive shrinks from 81.4 MB to 57.3 MB.
- On 26k places over Baja California (10x10 degrees), 2.5 keeps
  0.92-1.08x tippecanoe's points at z9-z13. Below z9, the existing
  256-feature floor keeps about 256-335 points where tippecanoe keeps
  1-124, protecting sparse data.
- On the full 5.5M-place Overture file, one run each, wall time falls
  from 23.9 s to 16.4 s, archive size from 2.40 GB to 1.79 GB, and
  features the size valve dropped from 2.35M to 0.81M. Peak RSS is unchanged.
- For lines, `--drop-lines --drop-rate 2.5` reproduces tippecanoe
  `--drop-lines` almost exactly.

**Decision (2026-11-13):** default to `--drop-rate 2.5` (Python
`drop_rate`), matching tippecanoe's `-r 2.5`. Decision 2 calibrated 1.65
on Portland roads, but since #745 the budget thins only points by default.
Its claim that 2.5 over-thins came from lines anchored on the full canonical
count; it does not hold for points.

Gamma stays 1.5, and `MIN_DENSITY_LEVEL_FEATURES` stays 256. Lines and
polygons remain exempt unless you set `--drop-lines` or `--drop-polygons`.
`--preset tippecanoe` still sets 2.5 explicitly, now matching the default
for this row; it still changes gamma to 1, simplify factor, buffer, caps,
and the size valve.

## Decision 12: tile buffer 5 and line-only max-zoom simplification at 0.25

The default export buffer is now 5 tile pixels, matching tippecanoe's
`-b 5`, instead of 8. The automatic max-zoom simplification default is
0.25 × GSD for lines, about one tile unit at extent 4096 with the default
GSD base, matching tippecanoe's `-S 1`. Polygons stay unsimplified at the
max zoom because simplifying each polygon on its own separates shared
borders (#802).

Measured on main at `95cbd607`: z12–z14 hold 73–91% of every archive's
bytes, and z14 alone holds 28–64%. Reducing the buffer from 8 to 5 gave:

| Input | Archive reduction |
|---|---|
| 882k points | 4.3% |
| 302k-feature Portland roads | 4.8% |
| 476k-feature Guatemala roads | 4.1% |
| 632k Moldova fields | 4.7% |
| 794k Auckland parcels | 3.4% |
| Madagascar admin | 1.7% |

Nothing inside the tile changes. Distinct features per zoom stay the same,
except where the smaller buffer avoids a size-valve drop. Wall time and
peak RSS are unchanged.

Max-zoom simplification at 0.25 on lines gave:

| Input | Archive reduction | z14 vertex reduction |
|---|---|---|
| Portland roads | 6.7% | 31% |
| Guatemala roads | 2.6% | 14% |

Worst displacement at z14 was 0.12 px, compared with 0.04 px without
max-zoom simplification. Previously, these inputs had 1.20–1.49×
tippecanoe's z14 vertices; at 0.25 they have 1.03×. Both default changes
together reduce Portland roads by 11.2% and Guatemala roads by 6.6%.

Polygons at 0.25 saved 0% on Moldova, 0.7% on Madagascar, and 6.8% on
Auckland. Auckland parcels gained sliver gaps covering 0.13% of tile area:
sub-pixel at z14, but pinholes under overzoom. That tradeoff keeps polygons
off by default; shared-border-aware simplification is issue #802.

An explicit factor still applies to lines and polygons alike. Set it to `0`
to disable max-zoom simplification. To restore the previous default output,
use `--tile-buffer 8 --max-zoom-simplify-factor 0`, since the buffer default
also changed from 8 to 5 tile pixels.
Verbatim tiles and pyramid bands default to `0`; an explicit factor still
applies on top. The tippecanoe preset sets 0.25 for both kinds, because
`-S 1` simplifies both at max zoom unless `-pS` /
`--simplify-only-low-zooms` is set. Without `--detect-shared-borders`,
tippecanoe also simplifies each polygon on its own. Python's explicit
`None` selects the command's default, like `"auto"` for size caps.
Variable-depth stop tiles carry the finest level's features, so they get
the same simplification.

## Decision 13: exact number narrowing and libdeflate gzip at level 6

`PropertyValue::to_mvt_value` (`crates/core/src/mvt.rs`) now writes a double
as a 4-byte float when it fits exactly, and a negative integer as a zigzag
`sint`, matching tippecanoe (`mvt.cpp:719-724`). Whole-number doubles stay
floats; tippecanoe writes them as integers. `compress_gzip`
(`crates/core/src/compression.rs`) now compresses tiles and directories with
libdeflate at level 6 instead of flate2's zlib-rs backend at level 6. Output
is still plain gzip, and decompression stays on flate2. Nothing else in a
tile changes: per-zoom feature counts are identical on all nine inputs;
only size-valve merge counts move slightly where tiles near the 500K cap
get smaller.

Measured on main at `157e7a44`, with the default `tylertoo tiles IN OUT`
on a 64-core host and interleaved runs. Wall time is the median:

| Input | Archive change | Wall before -> after | Peak RSS before -> after |
|---|---|---|---|
| 302k Portland roads | -0.78% | 0.79 s -> 0.77 s | 1,579 MB -> 1,638 MB |
| 476k Guatemala roads | -1.03% | 1.20 s -> 1.18 s | 1,910 MB -> 1,962 MB |
| 882k Mexico City points | -2.95% | 0.87 s -> 0.87 s | 1,388 MB -> 1,400 MB |
| 17k Madagascar admin polygons | -1.17% | 1.08 s -> 1.02 s | 1,275 MB -> 1,171 MB |
| 632k Moldova fields | -1.78% | 4.31 s -> 4.27 s | 3,073 MB -> 3,098 MB |
| 794k Auckland parcels | -1.04% | 5.10 s -> 5.06 s | 2,225 MB -> 2,294 MB |
| 5.5M Overture places | -0.54% | 14.32 s -> 13.68 s | 11,954 MB -> 12,177 MB |
| 2.8M Overture road segments | -2.80% | 17.25 s -> 16.84 s | 5,314 MB -> 5,563 MB |
| 4.3M NZ parcels | -1.37% | 29.63 s -> 29.17 s | 8,538 MB -> 8,564 MB |

User+sys CPU fell on every input (1-12%; for example, 317.6 s -> 302.4 s
on the places and 296 s -> 281 s on the segments). Narrowing alone saved
1.26% on the Mexico City points (a `confidence` column) and changed no wall
time; libdeflate supplies the rest. In the Criterion microbenchmark, gzip
of a 50-, 500- and 2000-feature tile got 23%, 31% and 38% faster.

The accepted cost is higher peak RSS on very large inputs: about 2% on the
5.5M places (three runs each: 11,940-11,956 MB before, 12,143-12,224 MB
after) and about 5% on the 2.8M segments (5,202-5,322 MB before,
5,499-5,654 MB after). On the 4.3M NZ parcels it stays inside the before
range (8,418-8,596 MB before, 8,533-8,582 MB after), and on the smaller
inputs it moves by about 100 MB or less, in both directions. This comes
from the allocator keeping freed pages, rather than tylertoo's data: dhat
measured the places' peak live heap at 11,244.7 MB with zlib and
11,272.3 MB with libdeflate (+27.5 MB, 0.24%, which is libdeflate's
per-thread compressor state). Mimalloc's own statistics show the same peak
of pages in use, and with `MIMALLOC_PURGE_DELAY=0` the segments peak at
4,405-4,439 MB before and 4,427-4,449 MB after. Reusing the compressor or
the output buffer, leaving the buffer unzeroed, routing libdeflate's
memory through mimalloc, and other compression levels all left the
difference unchanged. Setting the purge delay to 0 is not a fix, because
it adds about 20% wall time.

Measured and rejected:

- Sorting the layer's value table, as tippecanoe does: sorting single-use
  strings saved 6% on the Mexico City points and 10% on the Overture
  places, but grew the 2.8M Overture road segments by 4.2% (z14's largest
  tiles by about 10%), because their per-feature id and JSON strings
  compress better next to the same feature's other values. Sorting every
  string also widened the tag varints of shared values on Madagascar,
  which pushed z3-z5 tiles past the 2M raw cap and nearly doubled the
  size-valve merges (6,007 -> 11,189). The sort also cost up to 4% more
  CPU. The table keeps first-seen order.
- Writing whole-number doubles as integers (tippecanoe does): a further
  0.17% at most, on NZ parcels, and it changes a column's type for typed
  readers.
- Stronger gzip: measured against zlib-rs, libdeflate level 9 saved
  0.9-2.2% at about 20-40% more CPU, and level 12 saved 1.6-4.1% at up to
  three times the CPU.

**Decision:** ship exact narrowing and libdeflate level 6 as the defaults;
accept the higher peak RSS on very large inputs.

## Decision 14: retune geometry defaults and choose max zoom from the data

See [How the defaults were chosen](../docs/reference/defaults.md) for the choices, render review, and results.
The discussion and evidence are in [issue #964](https://github.com/geoparquet-io/tylertoo/issues/964).

## Decision 15: points fill the busiest tile to 4,000 (issue #947)

The drop rate never looks at tiles, so small and middle-sized layers left
their coarse tiles nearly empty. A points budget now stops once the level's
busiest tile is down to `--drop-tile-target` points; every other tile keeps
the same share of its own.

Targets of 1,000, 2,000, 4,000 and 8,000 were built on seven point layers and
rendered. Contrast is the crowded tiles' density over the middle ones'.

| Level | Rate alone | Target 4,000 | Budget off |
|---|---|---|---|
| Airports z0, points | 982 (18% of the cap) | 4,000 (64%) | 6,179 (97%) |
| Airports z0, contrast | 13.0x | 12.5x | 8.5x |
| Airports z4, points | 9,227 | 30,120 | not measured |
| GEM solar z3, points | 3,620 | 16,594 | not measured |

Archives grow where the target binds: airports from 64 to 80 MB, Boise places
from 28 to 41 MB, and a mixed layer of 2.5M Swiss infrastructure features from
779 to 933 MB (19.0 to 23.4 s). Large layers whose tiles were already full, such
as 7.4M Overture addresses, come out byte-identical.

The Swiss times are medians of three alternating `tylertoo tiles IN OUT` runs
with no flags, on main at `16ec9cd6` and on the change at `2bfb50a9`, on a
64-core Arm Neoverse-V1 with 123 GiB of memory.

**Decision (2026-12-25):** 4,000. 2,000 looks thin at world zooms, and turning
the budget off flattens cities and shows tile edges, which #964 rejected.
