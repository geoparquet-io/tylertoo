use super::*;
use std::borrow::Cow;

/// Pass 2, one wave of partitions: **read the band once** (row groups pruned to
/// the wave's combined bbox), clip every feature into its tiles across the
/// wave's whole key range, and *route* each member to its owning partition.
/// Each partition is then grouped-by-tile and MVT-encoded in parallel exactly
/// as a standalone partition would be. Returns one `Vec<EncodedTile>` per
/// partition, in the wave's ascending partition order, each in ascending
/// PMTiles tile-id order.
///
/// This replaces the old per-partition re-read (issue #228): instead of `P`
/// independent band reads + decodes per level, a wave of `partition_wave`
/// partitions shares a single read + decode. Byte-identical to the per-partition
/// path — each partition receives exactly the members with key in its
/// `[key_lo, key_hi]` window (a tile's clipped geometry is window-independent),
/// and within-tile `(key, seq)` order is preserved because row-group pruning
/// keeps kept rows in band order regardless of how wide the read is.
pub(super) fn process_wave(
    ctx: &LevelCtx<'_>,
    wave: &[Partition],
    diagnostics: &crate::diagnostics::Diagnostics,
) -> Result<Vec<Vec<EncodedTile>>, ExportError> {
    let CollectedWave {
        buckets,
        rows_read,
        collect_secs,
    } = collect_wave(ctx, wave, diagnostics)?;
    let n_members: usize = buckets.iter().flatten().map(Run::len).sum();

    let t_encode = Instant::now();
    let tiles = encode_buckets(
        ctx.gzip_cache,
        buckets,
        ctx.zoom,
        &TileEncoding::single(ctx.opts).with_floors(ctx.floors),
        ctx.fills,
        ctx.timers,
        diagnostics,
    )?;
    let n_tiles: usize = tiles.iter().map(Vec::len).sum();
    log::debug!(target: LOG_TARGET,
        "[profile]     z{} wave [{:x}..{:x}] ({} partitions): rows_read={rows_read} \
         members={n_members} tiles={n_tiles} collect={collect_secs:.2}s \
         sort+encode={:.2}s",
        ctx.zoom,
        wave[0].key_lo,
        wave[wave.len() - 1].key_hi,
        wave.len(),
        t_encode.elapsed().as_secs_f64(),
    );
    Ok(tiles)
}

/// The read half of [`process_wave`]: the wave's members, bucketed per
/// partition.
pub(super) struct CollectedWave {
    pub(super) buckets: Vec<Vec<Run>>,
    pub(super) rows_read: u64,
    pub(super) collect_secs: f64,
}

/// Read the band once for a wave and clip and route its members, without
/// encoding them. See [`process_wave`].
pub(super) fn collect_wave(
    ctx: &LevelCtx<'_>,
    wave: &[Partition],
    diagnostics: &crate::diagnostics::Diagnostics,
) -> Result<CollectedWave, ExportError> {
    let t_collect = Instant::now();
    let mut buckets: Vec<Vec<Run>> = (0..wave.len()).map(|_| Vec::new()).collect();
    let rows_read = collect_into(ctx, wave, &mut buckets, diagnostics)?;
    Ok(CollectedWave {
        buckets,
        rows_read,
        collect_secs: t_collect.elapsed().as_secs_f64(),
    })
}

/// A level of several waves, read once (#740): its whole band, pruned to all
/// of its partitions, clipped and routed into a one-level [`MemberStore`]
/// (level index 0) that the wave loop drains one wave at a time.
///
/// PERF (#740): each wave used to read its band again, pruned to the wave's
/// partitions. Row-group bboxes overlap several waves' partitions, so the
/// finest level read its band 2.5-3.4 times on NZ parcels (z14, 6 waves)
/// and 2.4-2.5 times on Moldova at width 8, decoding and clipping every
/// re-read row again. Holding the read's members in RAM instead would keep
/// up to 5.6 waves resident (measured on NZ z14) against the wave sizing's
/// one, so the store spills unless told otherwise.
///
/// Byte-identical to the per-wave reads: a member's clipped geometry does
/// not depend on the key window it was clipped in, `seq` is the same input
/// row, and the encode sorts by `(key, seq)`.
pub(super) fn fill_level_store(
    ctx: &LevelCtx<'_>,
    plan: &LevelPlan,
    backing: StoreBacking,
    diagnostics: &crate::diagnostics::Diagnostics,
) -> Result<MemberStore, ExportError> {
    // Marked before any Rayon work: a held encode that waits for it must
    // not hold the only worker the fill needs.
    #[cfg(test)]
    ctx.work
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .fills_started
        .insert(ctx.level_idx);
    let t_collect = Instant::now();
    let mut store = MemberStore::new(
        std::slice::from_ref(plan),
        backing.backing,
        backing.ram_budget,
        ctx.opts.spill_dir.as_deref(),
    );
    store.resident = backing.resident;
    let rows_read = collect_into(
        ctx,
        &plan.partitions,
        &mut LevelStoreSink {
            store: &mut store,
            level: 0,
            plan,
        },
        diagnostics,
    )?;
    // On the pool, as its flush encodes.
    rayon::scope(|_| store.finish_fill())?;
    super::super::stream::add_nanos(&ctx.timers.spill_write, store.flush_time);
    #[cfg(test)]
    {
        let mut work = ctx.work.lock().unwrap_or_else(PoisonError::into_inner);
        *work.level_spill_bytes.entry(ctx.level_idx).or_default() += store.spilled_bytes();
    }
    log::debug!(target: LOG_TARGET,
        "[profile]     z{} level read ({} partitions, {} waves): rows_read={rows_read} \
         collect={:.2}s ({:?}, buffer {} MiB, resident {} MiB, spilled {} MiB)",
        ctx.zoom,
        plan.partitions.len(),
        plan.wave_count(),
        t_collect.elapsed().as_secs_f64(),
        backing.backing,
        store.buffer >> 20,
        backing.resident >> 20,
        store.spilled_bytes() >> 20,
    );
    Ok(store)
}

/// The most the members of the coarse levels may take ([`fill_coarse_levels`]).
pub(super) const COARSE_MEMBERS_MIB: usize = 512;

/// The most bytes of members the coarse levels' shared store takes, and what
/// backs it. `speed` keeps them all in RAM. The others hold no more than
/// `store_ram`, the store grant: with 512 MiB of its own, Moldova without
/// simplification peaked at 2.7 to 4.0 GB under `auto` where main peaks at
/// 2.6, and a run under a memory limit held that on top of the level groups,
/// priced at the same limit. `auto` keeps half of the grant once the store is
/// filled, which spares a small file most of the spill. `bounded` takes the
/// levels that fit the grant: with more, that Moldova export peaked a quarter
/// above main's. `auto` takes every level it may where each would read alone
/// (`one_reader`): on segments at 1 GiB two levels waited 3 and 4 s for theirs,
/// and 1.4 s for their share of this read. With three readers it saves nothing.
/// Elsewhere the members weigh no more than `read`, what a level's own read decodes.
pub(super) fn coarse_backing(
    profile: MemoryProfile,
    store_ram: usize,
    one_reader: bool,
    read: u64,
) -> (u64, StoreBacking) {
    let coarse_members = (COARSE_MEMBERS_MIB << 20) as u64;
    let (limit, backing, resident) = match profile {
        // Reading a spill back takes as much.
        MemoryProfile::Bounded => (
            (store_ram as u64).min(read),
            SinkBacking::Spill,
            (store_ram / 2).min(SPILL_READ_GROUP_BYTES as usize),
        ),
        MemoryProfile::Auto if one_reader => (u64::MAX, SinkBacking::Spill, store_ram / 2),
        MemoryProfile::Auto => (coarse_members.min(read), SinkBacking::Spill, store_ram / 2),
        MemoryProfile::Speed => (coarse_members.min(read), SinkBacking::Ram, 0),
    };
    let backing = StoreBacking {
        backing,
        ram_budget: store_ram - resident,
        resident,
    };
    (limit, backing)
}

/// How many of the coarsest `plans` to read at once, their members priced at
/// `limit` bytes or less: at least two, or none, and never the finest, whose
/// rows are most of the file.
pub(super) fn coarse_levels(plans: &[LevelPlan], member: MemberPrice, limit: u64) -> usize {
    let members = |plan: &LevelPlan| plan.partitions.iter().map(|p| p.members).sum::<usize>();
    let (mut coarse, mut held, mut drawing) = (0, 0, 0);
    for (level, plan) in plans[..plans.len().saturating_sub(1)].iter().enumerate() {
        let with = held + member.held.saturating_mul(members(plan) as u64);
        if with > limit {
            break;
        }
        // A level with no members is read only on the way to a finer one: a
        // coarse shard plans none past its split, a tile range none above it.
        if with > held {
            (coarse, held, drawing) = (level + 1, with, drawing + 1);
        }
    }
    if drawing < 2 {
        return 0;
    }
    coarse
}

/// Read the rows of the coarse `levels` in one pass over a file in input
/// order, and clip and route each level's members into one [`MemberStore`]
/// for the levels to drain.
///
/// PERF (#870): each level's own read of such a file decodes most of it, to
/// keep few rows. On segments, 14 such reads made `tiles` 18% slower than on
/// a level-banded file.
pub(super) fn fill_coarse_levels(
    levels: &[ExportLevelCtx<'_>],
    plans: &[LevelPlan],
    backing: StoreBacking,
    timers: &ExportTimers,
    diagnostics: &crate::diagnostics::Diagnostics,
) -> Result<MemberStore, ExportError> {
    let t_collect = Instant::now();
    let first = &levels[0];
    let (reader, band) = (first.reader, first.band);
    let mut store = MemberStore::new(
        plans,
        backing.backing,
        backing.ram_budget,
        first.options.spill_dir.as_deref(),
    );
    store.resident = backing.resident;
    let ctxs: Vec<LevelCtx<'_>> = levels.iter().map(|l| l.level_ctx(timers)).collect();
    let mut tr = FinishTrace::default();
    let mut step = |batches: Vec<RecordBatch>| -> Result<Option<GroupResidency>, ExportError> {
        // Every wait is an owner's ([`owner_map`](crate::owner_map)), on the pool.
        rayon::scope(|_| {
            crate::tile_trace::wait("fill_clip", |site| {
                let drawing = |ctx: &&LevelCtx<'_>| !plans[ctx.level_idx].partitions.is_empty();
                let drawing: Vec<&LevelCtx<'_>> = ctxs.iter().filter(drawing).collect();
                let pairs = (drawing.iter())
                    .flat_map(|ctx| batches.iter().map(|b| (b, ctx.level_idx)))
                    .collect();
                let mut drawn =
                    crate::owner_map::owner_map_into(pairs, |(b, level)| reader.drawn_at(b, level))
                        .into_iter();
                let mut groups = Vec::new();
                for ctx in drawing {
                    let mut own: Vec<RecordBatch> =
                        (drawn.by_ref().take(batches.len())).collect::<Result<_, _>>()?;
                    own.retain(|b| b.num_rows() > 0);
                    if !own.is_empty() {
                        groups.push(ClipGroup::new(ctx, &plans[ctx.level_idx].partitions, own)?);
                    }
                }
                let mut rows = clip_groups(&groups, site, diagnostics).into_iter();
                let mut held = GroupResidency {
                    arrow: batches.iter().map(RecordBatch::get_array_memory_size).sum(),
                    members: 0,
                    rows: batches.iter().map(RecordBatch::num_rows).sum(),
                    max_batch_rows: batches.iter().map(RecordBatch::num_rows).max().unwrap_or(0),
                };
                let clipped: Vec<(&LevelCtx<'_>, ClippedGroup)> = groups
                    .into_iter()
                    .map(|g| Ok((g.ctx, g.clipped(&mut rows)?)))
                    .collect::<Result<_, ExportError>>()?;
                for (ctx, group) in clipped {
                    let plan = &plans[ctx.level_idx];
                    let mut sink = LevelStoreSink {
                        store: &mut store,
                        level: ctx.level_idx,
                        plan,
                    };
                    let level = finish_group(
                        (ctx, &plan.partitions),
                        group,
                        &mut sink,
                        &mut tr,
                        (&[], site),
                        diagnostics,
                    )
                    .0?;
                    held.arrow += level.arrow;
                    held.members += level.members;
                }
                Ok(Some(held))
            })
        })
    };
    let boxes = drawn_boxes(levels, timers);
    let mut group = CollectGroup::sized(band.profile, &band.budget);
    let ahead = group.max_rows.div_ceil(EXPORT_BATCH_SIZE);
    let mut rows_read = 0;
    scoped_pipe(
        SINGLE_READ_IN_FLIGHT,
        |tx: &Sender<RecordBatch>| -> Result<(), ExportError> {
            let send = |batch, read| {
                add_nanos(&timers.band_read, read);
                // A closed channel is the consumer's error: stop cleanly.
                Ok(match tx.send(batch) {
                    Ok(()) => ReadFlow::Continue,
                    Err(_) => ReadFlow::Stop,
                })
            };
            reader
                .read_coarse(
                    levels.len(),
                    (&boxes, first.plane),
                    |p| tuning_at(band, ReadPass::Level, p),
                    ahead,
                    send,
                )
                .map_err(read_error)
        },
        |rx| {
            rx.into_iter().try_for_each(|batch: RecordBatch| {
                rows_read += batch.num_rows();
                let bytes = batch.get_array_memory_size();
                group.push(batch, bytes, &mut step)
            })
        },
    )?;
    if !group.batches.is_empty() {
        group.flush(&mut step)?;
    }
    // On the pool, as its flush encodes.
    rayon::scope(|_| store.finish_fill())?;
    add_nanos(&timers.spill_write, store.flush_time);
    log::debug!(target: LOG_TARGET,
        "[profile]     {} coarse levels read at once: rows_read={rows_read} collect={:.2}s \
         ({} member(s), {} MiB, spilled {} MiB)",
        levels.len(),
        t_collect.elapsed().as_secs_f64(),
        store.pushed_members,
        store.pushed_bytes >> 20,
        store.spilled_bytes() >> 20,
    );
    Ok(store)
}

/// Where the rows that any of `levels` draws may lie: a tile range leaves most
/// of the file out.
pub(super) fn drawn_boxes(levels: &[ExportLevelCtx<'_>], timers: &ExportTimers) -> Vec<TileBounds> {
    let drawing = levels.iter().filter(|l| !l.plan.partitions.is_empty());
    drawing
        .flat_map(|l| read_boxes(&l.level_ctx(timers), &l.plan.partitions))
        .collect()
}

/// Where the rows that `wave` of a level draws may lie: what a read of the
/// level prunes its row groups to.
fn read_boxes(ctx: &LevelCtx<'_>, wave: &[Partition]) -> Vec<TileBounds> {
    // Prune row groups to the *union* of the wave's partition regions (each
    // side of the prime meridian on its own, see [`PruneRegion`]), and of that
    // union shifted a world either way: the export draws a feature stored one
    // world width away at its wrapped position (#342, `wrap_shifts`), so its
    // row group's stats sit there, not over the wave's tiles.
    let mut region = wave[0].bbox;
    for p in &wave[1..] {
        region.expand(&p.bbox);
    }
    // #803: with variable depth the wave's tiles can be few and far apart (the
    // rest stopped), so prune to each tile, not their union.
    let regions: Vec<PruneRegion> = match ctx.tiles {
        Some(tiles) => tiles
            .range(wave[0].key_lo..=wave[wave.len() - 1].key_hi)
            .map(|(&key, _)| {
                let (x, y) = key_to_xy(key, ctx.zoom);
                let mut r = PruneRegion::of(tile_box(TileCoord::new(x, y, ctx.zoom)));
                r.grow(tile_width(ctx.zoom));
                r
            })
            .collect(),
        None => vec![region],
    };
    regions
        .iter()
        .flat_map(PruneRegion::rects)
        .flat_map(|b| [0.0, -WORLD, WORLD].map(|dx| shift_bbox(&b, dx)))
        .collect()
}

/// Read the band once, pruned to `wave`'s partitions, and clip and route
/// their members into `sink`. Returns the rows read.
pub(super) fn collect_into(
    ctx: &LevelCtx<'_>,
    wave: &[Partition],
    sink: &mut dyn MemberSink,
    diagnostics: &crate::diagnostics::Diagnostics,
) -> Result<u64, ExportError> {
    debug_assert!(!wave.is_empty(), "wave must be non-empty");

    // #535: `band_read` is the reader open (footer/page-index setup, paid
    // per wave on this path) plus each `next()` (read + Arrow decode);
    // [`ClipGroup::clip`] and `finish_group` charge their own `decode`/`clip`.
    let timers = ctx.timers;
    let t_collect = crate::tile_trace::mark();
    let mut tr = CollectTrace::default();

    // PERF (#535, #817): the read runs on reader threads ahead of the clip
    // ([`read_band`]), so the pool never waits for a read-then-clip loop.
    // Output is unchanged: the batches arrive in read order.
    let selected = ctx
        .reader
        .row_groups(ctx.level_idx, Some((&read_boxes(ctx, wave), ctx.plane)));
    let mut rows_read = 0u64;
    // PERF (#817): a group's ordered finish (member routing and the
    // sink appends) runs alongside the next group's decode and clip,
    // so the pool is not idle while this thread walks the rows.
    let mut group = CollectGroup::sized(ctx.band.profile, &ctx.band.budget);
    let mut clipped: Option<ClippedGroup> = None;
    // `bounded` finishes each group before clipping the next, so it never
    // holds two groups' geometry and members ([`COLLECT_GROUPS_HELD`]).
    let overlap = !matches!(ctx.band.profile, MemoryProfile::Bounded);
    // Returns what the group finished alongside held (#876), for `group`
    // to resize by.
    let mut step = |batches: Vec<RecordBatch>| -> Result<Option<GroupResidency>, ExportError> {
        let next = [ClipGroup::new(ctx, wave, batches)?];
        #[cfg(test)]
        if overlap && clipped.is_some() {
            ctx.work
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .collect_overlaps += 1;
        }
        let t_join = crate::tile_trace::mark();
        // #922: one owner on the pool finishes the last group and then helps clip
        // this one. It never steals, so no tile's work can hold the fill.
        let (finished, rows) = rayon::scope(|_| {
            tr.inject_ns += crate::tile_trace::since(t_join);
            crate::tile_trace::wait("fill_clip", |site| {
                let last = clipped.take();
                let alongside = if overlap { &next[..] } else { &[] };
                let (finished, mut rows) = match last {
                    Some(c) => {
                        let (held, rows) = finish_group(
                            (ctx, wave),
                            c,
                            sink,
                            &mut tr.finish,
                            (alongside, site),
                            diagnostics,
                        );
                        (Some(held), rows)
                    }
                    None => (None, Vec::new()),
                };
                if rows.is_empty() && !matches!(finished, Some(Err(_))) {
                    rows = clip_groups(&next, site, diagnostics);
                }
                tr.clip_core_ns += site.core_ns();
                (finished, rows)
            })
        });
        tr.groups += 1;
        tr.join_ns += crate::tile_trace::since(t_join);
        let finished = finished.transpose()?;
        let [next] = next;
        clipped = Some(next.clipped(&mut rows.into_iter())?);
        Ok(finished)
    };
    // #876: the time between batches is this thread blocked on the pipe.
    let mut last = crate::tile_trace::mark();
    read_band(
        ctx.band,
        (ctx.level_idx, &selected),
        timers,
        #[cfg(test)]
        ctx.work,
        |batch| {
            tr.recv_ns += crate::tile_trace::since(last);
            rows_read += batch.num_rows() as u64;
            let bytes = batch.get_array_memory_size();
            let r = group.push(batch, bytes, &mut step);
            last = crate::tile_trace::mark();
            r
        },
    )?;
    tr.recv_ns += crate::tile_trace::since(last);
    if !group.batches.is_empty() {
        group.flush(&mut step)?;
    }
    if let Some(c) = clipped.take() {
        let t = crate::tile_trace::mark();
        // It resizes nothing, but counts in the peaks.
        let m = rayon::scope(|_| {
            crate::tile_trace::wait("fill_clip", |site| {
                finish_group(
                    (ctx, wave),
                    c,
                    sink,
                    &mut tr.finish,
                    (&[], site),
                    diagnostics,
                )
                .0
            })
        })?;
        group.rescale(m);
        tr.serial_ns += crate::tile_trace::since(t);
    }
    crate::tile_trace::span("collect", t_collect, || {
        serde_json::json!({
            "level": ctx.level_idx,
            "zoom": ctx.zoom,
            "groups": tr.groups,
            "recv_ns": tr.recv_ns,
            "join_ns": tr.join_ns,
            "inject_ns": tr.inject_ns,
            "clip_core_ns": tr.clip_core_ns,
            "serial_ns": tr.serial_ns,
            "finish_chunks_ns": tr.finish.chunks_ns,
            "finish_chunks_core_ns": tr.finish.chunks_core_ns,
            "finish_append_ns": tr.finish.append_ns,
        })
    });
    #[cfg(test)]
    {
        let mut work = ctx.work.lock().unwrap_or_else(PoisonError::into_inner);
        *work.band_rows_read.entry(ctx.level_idx).or_default() += rows_read;
        work.collect_peak_scale = work.collect_peak_scale.max(group.peak_scale);
        work.collect_peak_arrow = work.collect_peak_arrow.max(group.peak_arrow as u64);
        work.collect_peak_members = work.collect_peak_members.max(group.peak_members as u64);
    }
    Ok(rows_read)
}

/// #876: where a traced [`collect_into`]'s driving thread spent its wall,
/// for its `collect` trace event. Untouched untraced.
#[derive(Default)]
struct CollectTrace {
    /// Finish-and-clip joins.
    groups: u64,
    /// Blocked on the reader pipe.
    recv_ns: u64,
    /// In the joins, and of that, before a worker started the injected join.
    join_ns: u64,
    inject_ns: u64,
    /// The clip's closure bodies' core time on every thread.
    clip_core_ns: u64,
    /// `finish_group` on this thread, outside a join.
    serial_ns: u64,
    /// Every `finish_group`'s stages.
    finish: FinishTrace,
}

/// #876: where a traced [`finish_group`]'s wall went: the parallel member
/// chunks (wall, and their bodies' core time), and the ordered appends to the
/// sink.
#[derive(Default)]
pub(super) struct FinishTrace {
    chunks_ns: u64,
    chunks_core_ns: u64,
    append_ns: u64,
}

/// The batches [`collect_into`] gathers before one [`clip_groups`]: never
/// past `max_rows` rows or `max_bytes` decoded, unless a single batch is
/// that large on its own ([`Self::sized`], [`Self::rescale`]).
pub(super) struct CollectGroup {
    pub(super) batches: Vec<RecordBatch>,
    pub(super) rows: usize,
    pub(super) bytes: usize,
    pub(super) max_rows: usize,
    pub(super) max_bytes: usize,
    /// Steps of [`COLLECT_GROUP_SCALE`] the caps are at, from 1.
    pub(super) scale: usize,
    /// The read share `auto` resizes the group within, in bytes; `None`
    /// for a fixed size.
    pub(super) share: Option<usize>,
    /// The largest scale a group was gathered at, and the most one
    /// finished group held ([`GroupResidency`]).
    pub(super) peak_scale: usize,
    pub(super) peak_arrow: usize,
    pub(super) peak_members: usize,
    pub(super) peak_resident: usize,
}

/// What one finished group held while it was clipped and finished: its
/// read batches' Arrow bytes and its clipped members' bytes
/// ([`Run::price`], the store's own accounting), over `rows`
/// rows in batches of at most `max_batch_rows`.
#[derive(Clone, Copy, Debug)]
pub(super) struct GroupResidency {
    pub(super) arrow: usize,
    pub(super) members: usize,
    pub(super) rows: usize,
    pub(super) max_batch_rows: usize,
}

impl CollectGroup {
    /// The empty group [`collect_into`] gathers under `profile`. At scale
    /// `s` a group is `s / 4` of [`COLLECT_GROUP_ROWS_PER_THREAD`] rows per
    /// pool thread under `s` reader batch byte caps
    /// ([`tylertoo_io::decoded_batch_limit`]). `speed` takes scale 4,
    /// `bounded` one read batch a group. `auto` starts at scale 1 (the
    /// group before #876) and [`Self::rescale`]s by what each finished
    /// group measured against the read share of `budget`'s allowance
    /// ([`MemoryPhase::Read`]).
    ///
    /// The bound (#876): under `auto`, once a group is measured, the next
    /// groups are sized so that [`COLLECT_GROUPS_HELD`] of them (one
    /// clipped, one gathering) at their measured bytes per row, Arrow
    /// plus clipped members, fit the read share. It is measured, so it is
    /// late: a group is measured when it finishes, while the next one is
    /// already gathered and clipping, so a group heavier than the share
    /// is caught after two groups of the size before it were built. The
    /// first groups are scale 1, as before #876. Each reader's read-ahead
    /// stays at the scale-1 group under `auto` ([`read_band`]).
    ///
    /// shortcut: the share is a query on the band's budget as the levels
    /// start, not a grant, so later level-store grants do not shrink it;
    /// scale 1 itself (two of #817's groups and their members) is not
    /// priced, and neither is a group's transient decoded geometry beyond
    /// its members. Charge a fill grant if a profile shows the fill's peak
    /// past its share.
    pub(super) fn sized(profile: MemoryProfile, budget: &MemoryBudget) -> Self {
        let (scale, share) = match profile {
            MemoryProfile::Bounded => (1, None),
            MemoryProfile::Speed => (COLLECT_GROUP_SCALE, None),
            MemoryProfile::Auto => (
                1,
                Some(budget.affordable(profile, MemoryPhase::Read, Price::model(1))),
            ),
        };
        let mut group = Self {
            batches: Vec::new(),
            rows: 0,
            bytes: 0,
            max_rows: 1,
            max_bytes: 0,
            scale,
            share,
            peak_scale: 0,
            peak_arrow: 0,
            peak_members: 0,
            peak_resident: 0,
        };
        group.set_scale(scale);
        if matches!(profile, MemoryProfile::Bounded) {
            group.max_rows = 1;
        }
        group
    }

    /// Rows a group gathers at `scale`.
    fn rows_at(scale: usize) -> usize {
        (COLLECT_GROUP_ROWS_PER_THREAD / COLLECT_GROUP_SCALE)
            .saturating_mul(scale)
            .saturating_mul(rayon::current_num_threads())
    }

    fn set_scale(&mut self, scale: usize) {
        self.scale = scale;
        self.max_rows = Self::rows_at(scale);
        self.max_bytes = usize::try_from(tylertoo_io::decoded_batch_limit())
            .unwrap_or(usize::MAX)
            .saturating_mul(scale);
    }

    /// Size the next groups by what a finished one held (`auto` only):
    /// the largest scale at which [`COLLECT_GROUPS_HELD`] groups, at `m`'s
    /// bytes per row and never smaller than one of its batches, fit the
    /// read share, at most one step above the current scale and never
    /// below 1. Called between groups, when none is gathering.
    pub(super) fn rescale(&mut self, m: GroupResidency) {
        let resident = m.arrow.saturating_add(m.members);
        self.peak_arrow = self.peak_arrow.max(m.arrow);
        self.peak_members = self.peak_members.max(m.members);
        self.peak_resident = self.peak_resident.max(resident);
        let Some(share) = self.share else {
            return;
        };
        let per_row = resident.div_ceil(m.rows.max(1));
        let fits = |scale: usize| {
            per_row
                .saturating_mul(Self::rows_at(scale).max(m.max_batch_rows))
                .saturating_mul(COLLECT_GROUPS_HELD)
                <= share
        };
        let target = (1..=COLLECT_GROUP_SCALE)
            .rev()
            .find(|&s| fits(s))
            .unwrap_or(1);
        self.set_scale(target.min(self.scale + 1));
    }

    /// Add `batch` (`bytes` decoded), handing each full group to `flush`:
    /// the gathered batches first when `batch` would take them past either
    /// cap, then the group once it reaches one. What `flush`
    /// measured of an earlier group resizes the next ([`Self::rescale`]).
    pub(super) fn push(
        &mut self,
        batch: RecordBatch,
        bytes: usize,
        flush: &mut impl FnMut(Vec<RecordBatch>) -> Result<Option<GroupResidency>, ExportError>,
    ) -> Result<(), ExportError> {
        // Either cap closes the group before a batch would pass it, so a
        // group holds no more than `rescale` priced (or one batch alone).
        if !self.batches.is_empty()
            && (self.bytes.saturating_add(bytes) > self.max_bytes
                || self.rows.saturating_add(batch.num_rows()) > self.max_rows)
        {
            self.flush(flush)?;
        }
        self.rows += batch.num_rows();
        self.bytes = self.bytes.saturating_add(bytes);
        self.batches.push(batch);
        if self.rows >= self.max_rows || self.bytes >= self.max_bytes {
            self.flush(flush)?;
        }
        Ok(())
    }

    pub(super) fn flush(
        &mut self,
        flush: &mut impl FnMut(Vec<RecordBatch>) -> Result<Option<GroupResidency>, ExportError>,
    ) -> Result<(), ExportError> {
        self.rows = 0;
        self.bytes = 0;
        self.peak_scale = self.peak_scale.max(self.scale);
        if let Some(m) = flush(std::mem::take(&mut self.batches))? {
            self.rescale(m);
        }
        Ok(())
    }
}

/// How the export reads a band: the overview file, whose reads all go
/// through the ordered multi-worker reader ([`read_in_order`]), and the
/// budget and profile that size its read-ahead.
#[derive(Clone, Copy)]
pub(super) struct BandRead<'a> {
    pub(super) file: &'a OverviewFile,
    pub(super) budget: MemoryBudget,
    pub(super) profile: MemoryProfile,
}

/// Read the row groups `selected` of the overview file in file order, in
/// [`EXPORT_BATCH_SIZE`] batches, and hand each to `on_batch` on this
/// thread. Up to [`resolve_pass_read_workers`] readers decode disjoint runs
/// of row groups ahead of the consumer, and the merge puts their batches
/// back in read order, so `on_batch` sees the rows exactly as one reader
/// would hand them over. `band_read` is charged the readers' core-seconds.
///
/// PERF (#817): several readers, as one reader thread cannot decompress
/// pages as fast as the pool clips them.
pub(super) fn read_band(
    band: BandRead<'_>,
    (level, selected): (usize, &[usize]),
    timers: &ExportTimers,
    #[cfg(test)] work: &Mutex<ExportWorkTally>,
    mut on_batch: impl FnMut(RecordBatch) -> Result<(), ExportError>,
) -> Result<(), ExportError> {
    // The collect takes a group at a time, so each reader needs about one
    // group queued, not the budget's depth: concurrent levels each read.
    // shortcut: the depth is fixed at the read's start, so under `auto` it
    // is the scale-1 group's even after the group grows; follow the scale
    // if a profile shows the larger groups waiting on the read.
    let ahead = CollectGroup::sized(band.profile, &band.budget)
        .max_rows
        .div_ceil(EXPORT_BATCH_SIZE);
    #[cfg(test)]
    let consumer = std::thread::current().id();
    // The read runs on its own thread: with one reader (few cores, a tight
    // budget, one segment) `read_in_order` reads on its caller's thread,
    // and the pool would wait on each read.
    scoped_pipe(
        SINGLE_READ_IN_FLIGHT,
        |tx: &Sender<RecordBatch>| -> Result<(), ExportError> {
            read_overview(
                band,
                level,
                selected,
                None,
                ReadPass::Level,
                ahead,
                |batch, read| {
                    add_nanos(&timers.band_read, read);
                    #[cfg(test)]
                    if std::thread::current().id() == consumer {
                        work.lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .band_reads_on_consumer += 1;
                    }
                    // A closed channel is the consumer's error: stop cleanly.
                    Ok(if tx.send(batch).is_ok() {
                        ReadFlow::Continue
                    } else {
                        ReadFlow::Stop
                    })
                },
            )
        },
        |rx| rx.into_iter().try_for_each(&mut on_batch),
    )
}

/// Read the row groups `selected` of `level` in input order
/// ([`OverviewFile::read`]), projected to `roots`
/// (`None`: every column), each reader at most `ahead` batches ahead, and
/// hand each batch and its read time to `on_batch` on this thread. Every
/// read of the overview file the export makes goes through here (#833).
pub(super) fn read_overview(
    band: BandRead<'_>,
    level: usize,
    selected: &[usize],
    roots: Option<&[usize]>,
    pass: ReadPass,
    ahead: usize,
    mut on_batch: impl FnMut(RecordBatch, Duration) -> Result<ReadFlow, ExportError>,
) -> Result<(), ExportError> {
    let tuning = band_tuning(band, level, selected, roots, pass)?;
    let mut failed = None;
    band.file
        .read(level, selected, roots, (tuning, ahead), |batch, read| {
            on_batch(batch, read).or_else(|e| {
                failed = Some(e);
                Ok(ReadFlow::Stop)
            })
        })
        .map_err(read_error)?;
    failed.map_or(Ok(()), Err)
}

/// Read every band of the overview, in band order, through
/// [`read_overview`] and send each batch down `tx` tagged with its band:
/// the scan's producer. Stops cleanly when the
/// consumer hangs up.
pub(super) fn send_bands(
    (reader, band): (&OverviewFile, BandRead<'_>),
    roots: Option<&[usize]>,
    pass: ReadPass,
    mut charge_read: impl FnMut(Duration),
    tx: &Sender<(usize, RecordBatch)>,
    #[cfg(test)] readers: &mut usize,
) -> Result<(), ExportError> {
    for j in 0..reader.num_levels() {
        let mut hung_up = false;
        read_overview(
            band,
            j,
            &reader.row_groups(j, None),
            roots,
            pass,
            BAND_READ_AHEAD_BATCHES,
            |batch, read| {
                charge_read(read);
                hung_up = tx.send((j, batch)).is_err();
                Ok(if hung_up {
                    ReadFlow::Stop
                } else {
                    ReadFlow::Continue
                })
            },
        )?;
        #[cfg(test)]
        {
            *readers = (*readers).max(super::super::read::last_read_workers());
        }
        if hung_up {
            return Ok(()); // consumer dropped the receiver
        }
    }
    Ok(())
}

/// How [`read_overview`] reads `selected` of `level` for `pass`, over the
/// `projection` columns (`None`: all of them).
pub(super) fn band_tuning(
    band: BandRead<'_>,
    level: usize,
    selected: &[usize],
    projection: Option<&[usize]>,
    pass: ReadPass,
) -> Result<ReadTuning, ExportError> {
    let footer = band
        .file
        .price(level, selected, projection)
        .map_err(read_error)?;
    Ok(tuning_at(band, pass, footer))
}

/// Whether the budget leaves the read of `level` one reader, on any number of
/// cores.
pub(super) fn reads_with_one(band: BandRead<'_>, level: usize) -> Result<bool, ExportError> {
    let groups = band.file.row_groups(level, None);
    let tuning = ReadTuning {
        workers: 2,
        ..band_tuning(band, level, &groups, None, ReadPass::Level)?
    };
    Ok(resolved_readers(tuning) == 1)
}

/// How to read for `pass` at the price `footer`.
fn tuning_at(
    band: BandRead<'_>,
    pass: ReadPass,
    footer: Option<super::super::read::FooterPrice>,
) -> ReadTuning {
    ReadTuning {
        budget: band.budget,
        batch_size: EXPORT_BATCH_SIZE,
        // `bounded` scans with one worker: concurrent reads each size their
        // read-ahead from the same budget, uncharged. It reads its levels one
        // at a time.
        // PERF (#870): with one worker there too, each read of a level of 3.7M
        // segments kept 15 of 16 cores waiting for 3 to 5 s; with four, `tiles`
        // took two thirds of the time at the same peak.
        workers: match (band.profile, pass) {
            (MemoryProfile::Bounded, ReadPass::Scan | ReadPass::Build) => 1,
            // PERF (#922): the scan only walks what it reads, so its read is
            // the longer half: a quarter of the cores, up to 16.
            (_, ReadPass::Scan) => resolve_pass_read_workers(pass, READ_WORKERS_AUTO)
                .max((super::super::convert::run_cores().unwrap_or(1) / 4).min(16)),
            _ => resolve_pass_read_workers(pass, READ_WORKERS_AUTO),
        },
        avg_geom_bytes: None,
        footer,
        profile: band.profile,
    }
}

/// A band read's [`ConvertError`] as the export's error, keeping its typed
/// cause: [`Classify`](crate::error::Classify) finds a hostile input in the
/// source chain.
pub(super) fn read_error(e: ConvertError) -> ExportError {
    match e {
        ConvertError::Parquet(e) | ConvertError::Input(InputError::Parquet(e)) => {
            ExportError::Reader(ReaderError::Parquet(e))
        }
        ConvertError::Io(e) | ConvertError::Input(InputError::Io(e)) => ExportError::Io(e),
        ConvertError::Core(e) => ExportError::Core(e),
        ConvertError::Arrow(e) | ConvertError::Input(InputError::Arrow(e)) => ExportError::Arrow(e),
        ConvertError::Input(InputError::Decode(e)) => {
            ExportError::Arrow(arrow_schema::ArrowError::ExternalError(Box::new(e)))
        }
        e => ExportError::Arrow(arrow_schema::ArrowError::ExternalError(Box::new(e))),
    }
}

/// Rows per pool thread that [`collect_into`] gathers, in whole batches,
/// before one [`clip_groups`] and [`finish_group`], at full size
/// ([`CollectGroup::sized`]): 64 threads collect sixteen 8,192-row batches
/// at a time, 4 threads one. Each group holds its batches and their
/// members until it is merged.
///
/// PERF (#876): 4x the 512 rows (and [`COLLECT_GROUP_SCALE`] byte caps)
/// of #817, as fewer, larger groups cut the joins and ordered finishes
/// per row. Swept at 40 threads under a 100 GiB limit, 4 balanced pairs,
/// output byte-identical in every run: x4 took FTW Brazil MT 21.13 ->
/// 19.56 s (-7.7%) and NZ parcels -1.8% for +0.25 / +0.35 GB peak RSS;
/// x8 gained -8.1% / -2.6% for +0.6 / +0.4 GB and x16 -6.9% / -2.2% for
/// +1.3 / +0.9 GB, so x4. `speed` takes it outright; `auto` grows to it
/// only while the groups' measured members fit its read share.
pub(super) const COLLECT_GROUP_ROWS_PER_THREAD: usize = 2_048;

/// Reader batch byte caps ([`tylertoo_io::decoded_batch_limit`]) a
/// full-size group may hold: 4, raised with
/// [`COLLECT_GROUP_ROWS_PER_THREAD`] (#876) so the bytes do not close a
/// group of wide rows first. Also the steps `auto` resizes a group in
/// ([`CollectGroup::rescale`]).
const COLLECT_GROUP_SCALE: usize = 4;

/// Groups a non-`bounded` [`collect_into`] holds at once: the clipped one
/// it finishes and the one it gathers and clips meanwhile.
const COLLECT_GROUPS_HELD: usize = 2;

/// The wave partition owning `key`. The wave's partitions are contiguous,
/// disjoint, ascending `[key_lo, key_hi]` ranges, and every emitted key was
/// scanned (so it lies in exactly one of them), giving an unambiguous home.
/// A key the scan did not plan is an internal error (#870): routed to a
/// neighbour, its tile would be written out of order, or twice.
#[inline]
pub(super) fn route_partition(wave: &[Partition], key: u64) -> Result<usize, ExportError> {
    // Rightmost partition whose `key_lo <= key`.
    let idx = wave.partition_point(|p| p.key_lo <= key).saturating_sub(1);
    if wave
        .get(idx)
        .is_some_and(|p| p.key_lo <= key && key <= p.key_hi)
    {
        Ok(idx)
    } else {
        Err(ExportError::Io(std::io::Error::other(format!(
            "internal error: tile id {key} is in no partition the scan planned"
        ))))
    }
}

/// Rows per parallel chunk of a batch's per-row collect work (#740): one
/// chunk per pool thread, but at least [`MIN_COLLECT_CHUNK_ROWS`] rows, so the
/// per-chunk setup (column slices, buckets) stays small next to the rows. The
/// chunking never shows in the output: every chunk's results are put back in
/// row order.
pub(super) fn collect_chunk_rows(rows: usize) -> usize {
    rows.div_ceil(rayon::current_num_threads())
        .max(MIN_COLLECT_CHUNK_ROWS)
        .min(rows.max(1))
}

/// The smallest [`collect_chunk_rows`] chunk of a batch larger than it. One
/// row under test, so the small test batches still split into chunks at
/// nonzero offsets and every byte-identity test covers the merge.
pub(super) const MIN_COLLECT_CHUNK_ROWS: usize = if cfg!(test) { 1 } else { 128 };

/// The row ranges [`collect_chunk_rows`] splits a batch of `rows` into, in
/// row order.
pub(super) fn collect_chunks(
    rows: usize,
) -> impl IndexedParallelIterator<Item = std::ops::Range<usize>> {
    let chunk = collect_chunk_rows(rows);
    (0..rows.div_ceil(chunk))
        .into_par_iter()
        .map(move |i| i * chunk..((i + 1) * chunk).min(rows))
}

/// Decode a batch's geometry column to `geo::Geometry` (geoarrow, no WKB
/// round trip), in world units. Shared by both pass-2 paths. #535: charged to
/// `decode`, per chunk (core-seconds).
///
/// PERF (#740): the decode runs over row chunks in the pool. It used to be
/// one serial pass on the wave's consumer thread, about 28% of that
/// thread's time on a 64-core Moldova export, while the pool waited for it.
/// Each chunk decodes a zero-copy slice of the column, and the chunks are
/// concatenated in row order, so the result is the serial one.
pub(super) fn decode_batch_geometries(
    batch: &RecordBatch,
    geom_idx: usize,
    plane: FilePlane,
    timers: &ExportTimers,
) -> Result<Vec<Geometry<f64>>, ExportError> {
    let column = batch.column(geom_idx).as_ref();
    let chunks: Vec<Vec<Geometry<f64>>> = collect_chunks(batch.num_rows())
        .map(|range| ExportTimers::time(&timers.decode, || file::unpack(column, range, plane)))
        .collect::<Result<_, _>>()?;
    Ok(chunks.into_iter().flatten().collect())
}

/// The finest level's zoom and junction pins (#802), at which
/// [`finest_zoom_geometry`] thins; `None` at every other level.
pub(super) type Finest<'p> = Option<(u8, Option<&'p JunctionNodes>)>;

/// Whether [`finest_level_pins`] reads the finest level.
pub(super) fn pins_finest_level(meta: &LevelsMeta, opts: &ExportOptions) -> bool {
    meta.has_canonical()
        && opts.shared_nodes
        && opts.max_zoom_simplify_factor.is_some_and(|f| f > 0.0)
}

/// #802: the junction pins of the finest level's polygons, which
/// [`finest_zoom_geometry`] keeps so that neighbours thin a shared border
/// alike. Convert's pins key the source's coordinates, which export may see
/// reprojected, so they are rebuilt here from the level itself. `None`
/// unless max-zoom simplification thins polygons, or when the pins outgrow
/// the budget (which records [`Diagnostic::SharedBordersUnpinned`]); the
/// pins are then charged to the budget.
///
/// [`Diagnostic::SharedBordersUnpinned`]: crate::diagnostics::Diagnostic::SharedBordersUnpinned
pub(super) fn finest_level_pins(
    (reader, band): (&OverviewFile, BandRead<'_>),
    plane: FilePlane,
    opts: &ExportOptions,
    budget: &mut MemoryBudget,
    diagnostics: &crate::diagnostics::Diagnostics,
) -> Result<Option<JunctionNodes>, ExportError> {
    if !pins_finest_level(reader.meta(), opts) {
        return Ok(None);
    }
    let geometry = reader.geometry_index();
    let finest = reader.num_levels() - 1;
    let selected = reader.row_groups(finest, None);
    let timers = ExportTimers::default();
    let (mut occ, mut fits) = (Vec::new(), true);
    read_overview(
        band,
        finest,
        &selected,
        Some(&[geometry]),
        ReadPass::Scan,
        BAND_READ_AHEAD_BATCHES,
        |batch, _| {
            let geometry = batch_geometry_index(&batch, Some(reader.geometry_name()))?;
            let geoms = decode_batch_geometries(&batch, geometry, plane, &timers)?;
            let mut chunks = junction::occurrences_of(&geoms);
            let fit = |bytes| budget.require(MemoryPhase::ExportCollect, bytes).is_ok();
            fits = junction::absorb(&mut occ, &mut chunks, fit, diagnostics);
            Ok(if fits {
                ReadFlow::Continue
            } else {
                ReadFlow::Stop
            })
        },
    )?;
    // #548: the whole build may have the memory, and would keep them.
    if !fits && crate::overview::memory_limit::memory_is_a_share() {
        return Err(ExportError::Io(std::io::Error::other(
            "the shared-border pins need more than this shard's part of the memory",
        )));
    }
    let pins = fits
        .then(|| JunctionNodes::from_occurrences(occ))
        .filter(|p| !p.keys().is_empty());
    if let Some(p) = &pins {
        budget.reserve_up_to(MemoryPhase::ExportCollect, p.resident_bytes());
    }
    Ok(pins)
}

/// A feature of the finest level, simplified by
/// [`ExportOptions::max_zoom_simplify_factor`] (#814): `factor × gsd(z)` at
/// that level's zoom (`finest`), the tolerance `--simplify-factor` gives
/// every coarser level. Unset, only lines are simplified, at
/// [`DEFAULT_LINE_MAX_ZOOM_SIMPLIFY_FACTOR`]. Borrowed unchanged at other
/// levels (`None`) and at factor 0.
///
/// DIVERGENCE FROM TIPPECANOE: tippecanoe's `-S` simplifies each tile's
/// clipped geometry, at every zoom, in tile units (`tile.cpp`,
/// `simplify_lines`). Coarser levels here are already simplified by convert,
/// so this touches only the finest one, and simplifies each feature once,
/// before clipping, so neighbouring tiles agree at their seam. It only
/// removes vertices: a feature, part or ring under the tolerance keeps its
/// own geometry rather than being dropped, and a polygon with no valid
/// candidate keeps its own (no repair), or, under pins, the candidate, which
/// the tile-space repair resolves.
/// Coarser levels keep `simplify_for_level`'s rules.
///
/// DIVERGENCE FROM TIPPECANOE: tippecanoe's default `-S 1` simplifies
/// polygons at the max zoom too. The default here leaves them alone, so
/// the finest zoom draws the source as is; `--max-zoom-simplify-factor 0.25`
/// or `--preset tippecanoe` simplifies both, polygons cut at `finest`'s
/// junction pins ([`finest_level_pins`], #802).
pub(super) fn finest_zoom_geometry<'g>(
    geom: &'g Geometry<f64>,
    finest: Finest<'_>,
    opts: &ExportOptions,
    diagnostics: &crate::diagnostics::Diagnostics,
) -> Cow<'g, Geometry<f64>> {
    use super::super::simplify::{level_tolerance, simplify_vertices_only};
    let line = matches!(geom, Geometry::LineString(_) | Geometry::MultiLineString(_));
    let factor = finest_factor(line, opts);
    let Some((zoom, pins)) = finest.filter(|_| factor > 0.0) else {
        return Cow::Borrowed(geom);
    };
    // Metres to world units, whatever the file's CRS.
    let gsd = super::super::level::gsd(zoom) / crate::tile::WEBMERC_HALF_M * HALF_WORLD;
    let tol = level_tolerance(gsd, factor);
    simplify_vertices_only(geom, tol, pins, diagnostics).map_or(Cow::Borrowed(geom), Cow::Owned)
}

/// The factor [`finest_zoom_geometry`] simplifies lines, or polygons, by.
pub(super) fn finest_factor(line: bool, opts: &ExportOptions) -> f64 {
    match opts.max_zoom_simplify_factor {
        Some(factor) => factor,
        None if line => DEFAULT_LINE_MAX_ZOOM_SIMPLIFY_FACTOR,
        None => 0.0,
    }
}

/// One feature's clipped pieces, one per tile key.
pub(super) type TileMembers = Vec<(u64, MemberGeom)>;

/// A group of consecutive read batches, decoded and clipped by
/// [`clip_groups`], waiting for [`finish_group`] to append their members to
/// the wave's per-partition buckets. Together the two clip every feature (in
/// parallel) into its intersecting tiles across the wave's whole key range,
/// route each member to its owning partition, then attach shared per-feature
/// properties in band order. `rows` restores the original overview addresses after pruning,
/// keeping identity stable between waves while preserving the relative
/// within-tile feature order.
///
/// PERF (#740): property extraction, member materialization and routing run
/// over row chunks in the pool ([`collect_member_chunk`]); only appending
/// each chunk's buckets, in chunk order, stays serial. The chunks are
/// merged in row order, so every bucket holds the same members in the same
/// order as the serial loop gave.
///
/// PERF (#817): the batches of a group ([`CollectGroup::sized`])
/// share each parallel step, so a 64-thread pool joins once per group, not
/// once per 8,192-row batch, whose joins would leave the pool spinning.
/// Batches and their chunks are still merged in row order.
pub(super) struct ClippedGroup {
    batches: Vec<RecordBatch>,
    geom_idxs: Vec<usize>,
    /// In row order.
    rows: Vec<ClippedRows>,
}

/// One of a [`ClipGroup`]'s ranges, clipped.
struct ClippedRows {
    batch: usize,
    /// Its first row in the batch.
    first: usize,
    /// Per row: its geometry's box, and its `(key, clipped geometry)` members.
    boxes: Vec<GapBox>,
    members: Vec<TileMembers>,
}

/// A group of read batches to clip, cut into the row ranges the pool claims.
struct ClipGroup<'a, 'b> {
    ctx: &'a LevelCtx<'b>,
    wave: &'a [Partition],
    batches: Vec<RecordBatch>,
    geom_idxs: Vec<usize>,
    /// The canonical level's own zoom, not `ctx.zoom`: a variable-depth probe
    /// clips canonical geometry at an ancestor's zoom (#803). `None` in a file
    /// cut at a zoom ceiling, which has no canonical level.
    finest: Finest<'a>,
    ranges: Vec<(usize, std::ops::Range<usize>)>,
}

/// The ranges per pool thread a [`ClipGroup`] is cut into, by rows and by bytes.
const CLIP_RANGES_PER_THREAD: usize = 8;

/// The packed bytes a range may hold whatever its group's size.
const MIN_CLIP_RANGE_BYTES: usize = if cfg!(test) { 1 } else { 16 << 10 };

impl<'a, 'b> ClipGroup<'a, 'b> {
    fn new(
        ctx: &'a LevelCtx<'b>,
        wave: &'a [Partition],
        batches: Vec<RecordBatch>,
    ) -> Result<Self, ExportError> {
        let geom_idxs: Vec<usize> = batches
            .iter()
            .map(|b| batch_geometry_index(b, ctx.published.geometry.as_deref()))
            .collect::<Result<_, _>>()?;
        let meta = ctx.reader.meta();
        let finest = (ctx.level_idx + 1 == ctx.reader.num_levels() && meta.has_canonical())
            .then(|| zoom_for_level(meta, ctx.level_idx).map(|z| (z, ctx.pins)))
            .transpose()?;
        let offsets: Vec<&[i32]> = (batches.iter().zip(&geom_idxs))
            .map(|(b, &gi)| b.column(gi).as_binary::<i32>().value_offsets())
            .collect();
        let ranges = clip_ranges(&offsets);
        Ok(Self {
            ctx,
            wave,
            batches,
            geom_idxs,
            finest,
            ranges,
        })
    }

    fn clip(
        &self,
        (batch, range): &(usize, std::ops::Range<usize>),
        site: &crate::tile_trace::Site,
        diagnostics: &crate::diagnostics::Diagnostics,
    ) -> Result<ClippedRows, ExportError> {
        let ctx = self.ctx;
        // #922: once per range, as every thread adds to this one cache line.
        let _charge = ExportTimers::scope(&ctx.timers.clip);
        let packed = self.batches[*batch]
            .column(self.geom_idxs[*batch])
            .as_binary::<i32>();
        let window = (self.wave[0].key_lo, self.wave[self.wave.len() - 1].key_hi);
        let gaps = valve_merges(ctx.opts);
        let mut out = ClippedRows {
            batch: *batch,
            first: range.start,
            boxes: Vec::with_capacity(range.len()),
            members: Vec::with_capacity(range.len()),
        };
        // #876: a clip a tile's thread runs is foreign to the tile.
        let zoom = || crate::tile_trace::Ctx::zoom(ctx.zoom);
        site.body(|| {
            crate::tile_trace::job(zoom, || {
                for row in range.clone() {
                    let (gap, mut members) = file::packed_tile_members(
                        packed.value(row),
                        self.finest,
                        ctx.zoom,
                        (ctx.plane, ctx.opts),
                        window,
                        diagnostics,
                    )?;
                    if let Some(tiles) = ctx.tiles {
                        members.retain(|(key, _)| tiles.contains_key(key));
                    }
                    out.boxes.push(if gaps { gap } else { GapBox::NONE });
                    out.members.push(members);
                }
                Ok(out)
            })
        })
    }

    /// The group with its share of `rows`, the results of [`clip_groups`].
    fn clipped(
        self,
        rows: &mut impl Iterator<Item = Result<ClippedRows, ExportError>>,
    ) -> Result<ClippedGroup, ExportError> {
        Ok(ClippedGroup {
            rows: rows.take(self.ranges.len()).collect::<Result<_, _>>()?,
            batches: self.batches,
            geom_idxs: self.geom_idxs,
        })
    }
}

/// Cut batches, given the offsets of their packed geometries, into ranges in
/// row order. A range ends before the row that takes it past its bytes, so a
/// huge geometry has a range to itself and holds no other row up.
pub(super) fn clip_ranges(offsets: &[&[i32]]) -> Vec<(usize, std::ops::Range<usize>)> {
    let parts = rayon::current_num_threads() * CLIP_RANGES_PER_THREAD;
    let bytes_of = |o: &&[i32]| (o[o.len() - 1] - o[0]) as usize;
    let rows: usize = offsets.iter().map(|o| o.len() - 1).sum();
    let bytes: usize = offsets.iter().map(bytes_of).sum();
    let max_rows = rows.div_ceil(parts).max(MIN_COLLECT_CHUNK_ROWS);
    let max_bytes = bytes.div_ceil(parts).max(MIN_CLIP_RANGE_BYTES) as i64;
    let mut ranges = Vec::new();
    for (batch, offsets) in offsets.iter().enumerate() {
        let (mut start, rows) = (0, offsets.len() - 1);
        while start < rows {
            let last = rows.min(start + max_rows);
            let within = |&end: &i32| i64::from(end) - i64::from(offsets[start]) <= max_bytes;
            let end = start + offsets[start + 1..=last].partition_point(within).max(1);
            ranges.push((batch, start..end));
            start = end;
        }
    }
    ranges
}

fn clip_tasks<'g, 'a, 'b>(
    groups: &'g [ClipGroup<'a, 'b>],
) -> Vec<(&'g ClipGroup<'a, 'b>, &'g (usize, std::ops::Range<usize>))> {
    (groups.iter())
        .flat_map(|g| g.ranges.iter().map(move |r| (g, r)))
        .collect()
}

/// The order-free half of the collect of `groups`: clip every feature into
/// its tiles, one flat map of row ranges over the pool, so one worker waits.
/// The results are in range order ([`ClipGroup::clipped`]).
fn clip_groups(
    groups: &[ClipGroup<'_, '_>],
    site: &crate::tile_trace::Site,
    diagnostics: &crate::diagnostics::Diagnostics,
) -> Vec<Result<ClippedRows, ExportError>> {
    crate::owner_map::owner_map_into(clip_tasks(groups), |(g, range)| {
        g.clip(range, site, diagnostics)
    })
}

/// The ordered half of a group's collect ([`clip_groups`] is the other):
/// materialize and route its members and append them to `sink` in row order,
/// while the pool clips `next`. Returns what the group held, its members' bytes
/// only under `auto`, the one profile that resizes by them, and `next`'s rows.
fn finish_group(
    (ctx, wave): (&LevelCtx<'_>, &[Partition]),
    group: ClippedGroup,
    sink: &mut dyn MemberSink,
    tr: &mut FinishTrace,
    (next, clip_site): (&[ClipGroup<'_, '_>], &crate::tile_trace::Site),
    diagnostics: &crate::diagnostics::Diagnostics,
) -> (
    Result<GroupResidency, ExportError>,
    Vec<Result<ClippedRows, ExportError>>,
) {
    let timers = ctx.timers;
    let ClippedGroup {
        batches,
        geom_idxs,
        rows,
    } = group;
    let measure = matches!(ctx.band.profile, MemoryProfile::Auto);
    let mut held = GroupResidency {
        arrow: batches.iter().map(RecordBatch::get_array_memory_size).sum(),
        members: 0,
        rows: batches.iter().map(RecordBatch::num_rows).sum(),
        max_batch_rows: batches.iter().map(RecordBatch::num_rows).max().unwrap_or(0),
    };
    #[cfg(test)]
    {
        let mut work = ctx.work.lock().unwrap_or_else(PoisonError::into_inner);
        work.collect_batches += batches.len() as u64;
        work.collect_groups += 1;
    }

    // Property extraction and member routing, per chunk in the pool. #535:
    // `decode`, timed per chunk and around the merge below.
    let attrs: Vec<AttrColumns<'_>> = batches
        .iter()
        .zip(&geom_idxs)
        .map(|(b, &gi)| {
            let published = ctx.published.at_level(ctx.level_idx);
            AttrColumns::new(&b.schema(), gi, published, ctx.feature_id, ctx.level_idx)
        })
        .collect();
    let t = crate::tile_trace::mark();
    crate::tile_trace::wait("fill_finish", |site| {
        // It owns the batches, so they go before `next` is clipped.
        let member_chunk = move |mut rows: ClippedRows| {
            site.body(|| {
                ExportTimers::time(&timers.decode, || {
                    let input = ChunkInput {
                        #[cfg(test)]
                        work: ctx.work,
                        wave,
                        batch: &batches[rows.batch],
                        geometry: geom_idxs[rows.batch],
                        grid: ctx.plane.grid,
                        attrs: &attrs[rows.batch],
                        boxes: &rows.boxes,
                    };
                    collect_member_chunk(&input, rows.first, &mut rows.members).map(|c| {
                        let bytes = if measure {
                            c.runs.iter().map(|(_, run)| run.price).sum()
                        } else {
                            0
                        };
                        (c, bytes)
                    })
                })
            })
        };
        let append = |chunks: Vec<Result<(ChunkMembers, usize), ExportError>>| {
            tr.chunks_core_ns += site.core_ns();
            tr.chunks_ns += crate::tile_trace::since(t);
            let t = crate::tile_trace::mark();
            for chunk in chunks {
                let (ChunkMembers { runs, losses }, bytes) = chunk?;
                held.members += bytes;
                // Recorded here, in row order, as the serial loop recorded them.
                ExportTimers::time(&timers.decode, || {
                    losses.into_iter().try_for_each(|(source_row, id)| {
                        diagnostics.source_member_loss(
                            source_row,
                            id,
                            ctx.zoom,
                            crate::diagnostics::SourceLossCause::ClipDropped,
                        )
                    })
                })?;
                // Not `decode`: a spilling sink charges its own writes to
                // `spill_write`.
                for (partition, run) in runs {
                    sink.append(partition, run)?;
                }
            }
            tr.append_ns += crate::tile_trace::since(t);
            Ok(held)
        };
        crate::owner_map::owner_map_then(
            (rows, member_chunk),
            append,
            (&clip_tasks(next), |(g, range)| {
                g.clip(range, clip_site, diagnostics)
            }),
        )
    })
}

/// Where [`finish_group`] puts a read's members: one call per
/// partition (an index into the partitions being read) and row chunk, in row
/// order. The per-wave read collects into one bucket per partition; a
/// multi-wave level's single read (#740) into a [`MemberStore`], whose waves
/// the drain then takes, or replays from spill, one at a time.
pub(super) trait MemberSink: Send {
    fn append(&mut self, partition: usize, run: Run) -> Result<(), ExportError>;
}

impl MemberSink for Vec<Vec<Run>> {
    fn append(&mut self, partition: usize, run: Run) -> Result<(), ExportError> {
        self[partition].push(run);
        Ok(())
    }
}

/// A level of a [`MemberStore`] as a [`MemberSink`] over all of the level's
/// partitions: a partition's members go to its wave's bucket.
pub(super) struct LevelStoreSink<'a> {
    pub(super) store: &'a mut MemberStore,
    /// The level of the store.
    pub(super) level: usize,
    /// The level whose waves that level's buckets are.
    pub(super) plan: &'a LevelPlan,
}

impl MemberSink for LevelStoreSink<'_> {
    fn append(&mut self, partition: usize, run: Run) -> Result<(), ExportError> {
        let wave = self.plan.wave_of(partition);
        self.store.push(self.level, wave, run)
    }
}

/// What every chunk of one batch's [`collect_member_chunk`] reads.
pub(super) struct ChunkInput<'a> {
    /// The export's test-only work counts (#788).
    #[cfg(test)]
    pub(super) work: &'a Mutex<ExportWorkTally>,
    pub(super) wave: &'a [Partition],
    pub(super) batch: &'a RecordBatch,
    /// The batch's geometry column, packed on `grid`.
    pub(super) geometry: usize,
    pub(super) grid: Grid,
    pub(super) attrs: &'a AttrColumns<'a>,
    /// The chunk's own rows', from its first.
    pub(super) boxes: &'a [GapBox],
}

/// One chunk's members, a run per wave partition, and the
/// `(input row, feature id)` of each of its rows that carries a
/// `--feature-id`, in row order.
pub(super) struct ChunkMembers {
    pub(super) runs: Vec<(usize, Run)>,
    pub(super) losses: Vec<(u64, u64)>,
}

/// Materialize the members of the rows `first..first + items.len()` of a
/// batch: each row's properties (once per row and partition) attached to
/// each of its clipped `(key, geometry)` items, routed to the item's wave
/// partition. Takes the items out of `items`.
pub(super) fn collect_member_chunk(
    input: &ChunkInput<'_>,
    first: usize,
    items: &mut [TileMembers],
) -> Result<ChunkMembers, ExportError> {
    #[cfg(test)]
    if rayon::current_thread_index().is_none() {
        input
            .work
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .serial_collect_rows += items.len() as u64;
    }
    let columns = input.batch.slice(first, items.len());
    let attrs = input.attrs.extract(&columns)?;
    let geometry = columns.column(input.geometry).as_binary::<i32>();
    let names = &attrs.names;
    let mut open: Vec<RunBuilder> = Vec::new();
    open.resize_with(input.wave.len(), RunBuilder::default);
    let mut out = ChunkMembers {
        runs: Vec::new(),
        losses: Vec::new(),
    };
    for (i, items) in items.iter_mut().enumerate() {
        let id = attrs.id(i)?;
        if let Some(id) = id {
            out.losses.push((attrs.input_row(i), id));
        }
        if items.is_empty() {
            continue;
        }
        let props = attrs.row_bytes(i);
        for (key, geom) in std::mem::take(items) {
            let partition = route_partition(input.wave, key)?;
            let member = NewMember {
                row: i,
                key,
                seq: attrs.input_row(i),
                id,
                bbox: input.boxes[i],
                props,
                geom: geom.to_store(geometry.value(i)),
            };
            let open = &mut open[partition];
            if !open.fits(&member) {
                let full = open.finish(names.clone(), input.grid);
                out.runs.push((partition, full));
            }
            open.push(&member)?;
        }
    }
    for (partition, mut open) in open.into_iter().enumerate() {
        if !open.is_empty() {
            let run = open.finish(names.clone(), input.grid);
            out.runs.push((partition, run));
        }
    }
    Ok(out)
}

#[derive(Clone, Copy)]
pub(super) struct TileTarget<'a> {
    pub(super) zoom: u8,
    pub(super) opts: &'a ExportOptions,
    pub(super) key_lo: u64,
    pub(super) key_hi: u64,
    pub(super) assume_simple: bool,
    pub(super) diagnostics: &'a crate::diagnostics::Diagnostics,
    /// The geometry the clip started from: a piece that is still it is
    /// [`TilePiece::Whole`].
    pub(super) source: &'a Geometry<f64>,
    /// Sorted keys: only these tiles of the window are wanted (#919), so
    /// the cascade skips the subtrees between them.
    pub(super) wanted: Option<&'a [u64]>,
}

impl TileTarget<'_> {
    /// Whether a tile with a key in `keys` is wanted.
    fn wants(&self, keys: std::ops::RangeInclusive<u64>) -> bool {
        let (lo, hi) = (*keys.start(), *keys.end());
        lo <= self.key_hi
            && self.key_lo <= hi
            && self.wanted.is_none_or(|w| {
                w.get(w.partition_point(|&k| k < lo))
                    .is_some_and(|&k| k <= hi)
            })
    }
}

/// Clip (or fast-path pass through) one feature into every tile it intersects
/// at `zoom` whose key falls within `[key_lo, key_hi]`, via a **top-down
/// recursive quadtree cascade** (issue #226, tippecanoe's tiling model).
///
/// ## Why recursion (the tiles×vertices blowup)
///
/// The straightforward loop — enumerate every tile the feature bbox covers and
/// clip the feature's **full** geometry against each — costs
/// `Σ_features (tiles_spanned × vertices)`. A large admin polygon covering a
/// fraction `F` of the map touches `≈ (F·2^z)²` tiles at zoom `z`, each a full
/// ring clip; at z12–14 this is billions of clip-vertex ops (the adm4 export
/// DNF'd at 3h13m). This is the spatial analogue of #218's repeated work.
///
/// Instead we walk the tile pyramid from the root down to `zoom`. At each node
/// we clip the parent's **already-reduced** geometry to the node's bounds plus
/// buffer, then split into four children. Because a child's buffered bounds are
/// contained in its parent's (the pixel buffer in world units doubles per level
/// up, so `child ± buf(child) ⊆ parent ± buf(parent)` on both axes, Mercator
/// latitude included), the cascade is a proper superset chain and
/// `clip(clip(G, parent), leaf) = clip(G, leaf)` — the leaf result is the same
/// clip as the direct loop would produce (modulo float-noise / ring-normalization
/// on genuine seam-crossers; interior features pass through byte-identical). Each
/// vertex now takes part in `O(depth)` clips, not `O(tiles_spanned)`.
///
/// ## Identical leaf set
///
/// The recursion is bounded by [`member_ranges`] — the same helper the scan
/// pass uses — so the emitted key set equals
/// `member_ranges(feature_bbox, zoom, opts) ∩ [key_lo, key_hi]`, minus the
/// candidates the clip rejects. That keeps the scan pass's per-tile counts
/// valid: every emitted key lies in a planned partition.
///
/// ## World-edge wrap (#342)
///
/// A feature whose bbox reaches past ±180°, or into the buffer of the tile
/// column on the far side of the antimeridian, is tiled once per
/// [`wrap_shifts`] copy: as stored, and shifted ±360°. Each copy goes through
/// the same membership and clip as an ordinary feature, so a cell stored as
/// `x: 178 … 181` keeps its 178°–180° part in the east-edge tile and draws its
/// 180°–181° part at -180°…-179° in the west-edge tile. Where two copies land
/// in one tile (z0 holds the whole world), their pieces join into one
/// multi-geometry, so a feature still emits at most one member per key.
pub(super) fn feature_tile_pieces(
    geom: &Geometry<f64>,
    zoom: u8,
    opts: &ExportOptions,
    key_lo: u64,
    key_hi: u64,
    wanted: Option<&[u64]>,
    diagnostics: &crate::diagnostics::Diagnostics,
) -> Vec<(u64, TilePiece)> {
    let Some(rect) = geom.bounding_rect() else {
        return Vec::new();
    };
    let bbox = TileBounds::new(rect.min().x, rect.min().y, rect.max().x, rect.max().y);
    // Ring simplicity survives a pure x translation, so one check covers every
    // copy (issue #237, RC3).
    let assume_simple = geometry_is_simple(geom);
    let buffer = buffer_at_zoom(zoom, opts);
    let mut out = Vec::new();
    if !near_world_edge(&bbox, buffer) {
        copy_tile_members(
            geom,
            &bbox,
            TileTarget {
                zoom,
                opts,
                key_lo,
                key_hi,
                assume_simple,
                diagnostics,
                source: geom,
                wanted,
            },
            &mut out,
        );
        return out;
    }
    // A piece of the stored copy (shift 0) that no other copy joins stays
    // whole.
    let mut by_key: BTreeMap<u64, TilePiece> = BTreeMap::new();
    for shift in wrap_shifts(&bbox, buffer) {
        let copy = shift_x(geom, shift);
        copy_tile_members(
            &copy,
            &shift_bbox(&bbox, shift),
            TileTarget {
                zoom,
                opts,
                key_lo,
                key_hi,
                assume_simple,
                diagnostics,
                source: &copy,
                wanted,
            },
            &mut out,
        );
        let owned = |piece| match piece {
            TilePiece::Whole => copy.clone().into_owned(),
            TilePiece::Clipped(g) => g,
        };
        for (key, piece) in out.drain(..) {
            let piece = match by_key.remove(&key) {
                Some(TilePiece::Whole) => {
                    TilePiece::Clipped(join_wrapped_pieces(geom.clone(), owned(piece)))
                }
                Some(TilePiece::Clipped(prev)) => {
                    TilePiece::Clipped(join_wrapped_pieces(prev, owned(piece)))
                }
                None if shift == 0.0 => piece,
                None => TilePiece::Clipped(owned(piece)),
            };
            by_key.insert(key, piece);
        }
    }
    by_key.into_iter().collect()
}

/// [`feature_tile_pieces`] with each whole piece a copy of `geom`.
pub(super) fn feature_tile_members(
    geom: &Geometry<f64>,
    zoom: u8,
    opts: &ExportOptions,
    key_lo: u64,
    key_hi: u64,
    diagnostics: &crate::diagnostics::Diagnostics,
) -> Vec<(u64, Geometry<f64>)> {
    owned_members(
        geom,
        feature_tile_pieces(geom, zoom, opts, key_lo, key_hi, None, diagnostics),
    )
}

/// [`feature_tile_members`] of the tiles `keys` (sorted) names alone: the
/// cascade skips the tiles between them, which a key range would clip and
/// hold (#919).
pub(super) fn feature_tile_members_of(
    geom: &Geometry<f64>,
    zoom: u8,
    opts: &ExportOptions,
    keys: &[u64],
    diagnostics: &crate::diagnostics::Diagnostics,
) -> Vec<(u64, Geometry<f64>)> {
    let (Some(&lo), Some(&hi)) = (keys.first(), keys.last()) else {
        return Vec::new();
    };
    let pieces = feature_tile_pieces(geom, zoom, opts, lo, hi, Some(keys), diagnostics);
    owned_members(geom, pieces)
}

fn owned_members(geom: &Geometry<f64>, pieces: Vec<(u64, TilePiece)>) -> Vec<(u64, Geometry<f64>)> {
    pieces
        .into_iter()
        .map(|(key, piece)| match piece {
            TilePiece::Whole => (key, geom.clone()),
            TilePiece::Clipped(g) => (key, g),
        })
        .collect()
}

/// `src`'s members at `zoom`, at its finest-zoom simplification when `finest`
/// is set, packed. The tiles that hold the feature whole share one packed
/// copy, `whole`, which the caller keeps for the feature's other levels.
/// Packing snaps a clipped piece's own vertices, at tile edges and crossings,
/// to the grid.
pub(super) fn shared_tile_members(
    (src, whole): (&Geometry<f64>, &mut Option<MemberGeom>),
    finest: Finest<'_>,
    zoom: u8,
    (grid, opts): (Grid, &ExportOptions),
    (key_lo, key_hi): (u64, u64),
    diagnostics: &crate::diagnostics::Diagnostics,
) -> TileMembers {
    let geom = finest_zoom_geometry(src, finest, opts, diagnostics);
    let mut simplified = None;
    let whole = match geom {
        Cow::Owned(_) => &mut simplified,
        Cow::Borrowed(_) => whole,
    };
    feature_tile_pieces(&geom, zoom, opts, key_lo, key_hi, None, diagnostics)
        .into_iter()
        .map(|(key, piece)| {
            let geom = match piece {
                TilePiece::Whole => whole
                    .get_or_insert_with(|| MemberGeom::whole(grid, &geom))
                    .clone(),
                TilePiece::Clipped(g) => MemberGeom::clipped(grid, &g),
            };
            (key, geom)
        })
        .collect()
}

/// The x shift of each world copy of a feature with `bbox` that reaches
/// the tile grid at a zoom whose edge buffer is `buffer` (#342).
///
/// The stored copy (shift 0) comes first, unless it lies wholly outside the
/// world grown by the buffer: `tile_ranges` would collapse such a copy onto
/// the edge column, where the clip drops it, so planning it only inflates
/// that column's counts. A copy a world away joins when it overlaps the buffered
/// world with positive width: a feature past +180° draws its
/// overhang at the west edge, a feature at 0..360 lands at its -180..0 twin,
/// and a feature within `buffer` of +180° fills the west-edge tile's buffer.
/// This is tippecanoe's world-edge rule: `clip_to_tile` at z0 appends a copy
/// shifted by one world width whenever the feature's bbox reaches within the
/// buffer of either edge (tile.cpp, "If the geometry extends off the edge of
/// the world"), and the children inherit both copies. Testing against the
/// zoom's own buffer rather than z0's skips only copies the clip would cut
/// away anyway, so the tiles are the same. A copy that only touches the
/// buffered world's edge holds no area inside it and is left out.
pub(super) fn wrap_shifts(bbox: &TileBounds, buffer: f64) -> impl Iterator<Item = f64> + '_ {
    [0.0, -WORLD, WORLD]
        .into_iter()
        .filter(move |&shift: &f64| {
            let (lo, hi) = (bbox.lng_min + shift, bbox.lng_max + shift);
            if shift == 0.0 {
                // Edge contact counts for the stored copy, as it always has.
                hi >= -HALF_WORLD - buffer && lo <= HALF_WORLD + buffer
            } else {
                hi > -HALF_WORLD - buffer && lo < HALF_WORLD + buffer
            }
        })
}

/// `false` when [`wrap_shifts`] yields only the stored copy: the bbox stays
/// more than `buffer` inside both world edges. Every shifted copy test implies
/// this one, so it is the cheap gate that keeps ordinary features off the
/// wrap path (no copy, no per-key join).
#[inline]
pub(super) fn near_world_edge(bbox: &TileBounds, buffer: f64) -> bool {
    bbox.lng_min < -HALF_WORLD + buffer || bbox.lng_max > HALF_WORLD - buffer
}

/// `geom` moved `shift` east. The stored copy borrows, so a large
/// polygon on the world edge is not cloned for it.
pub(super) fn shift_x(geom: &Geometry<f64>, shift: f64) -> Cow<'_, Geometry<f64>> {
    if shift == 0.0 {
        return Cow::Borrowed(geom);
    }
    Cow::Owned(geom.map_coords(|c| geo::Coord {
        x: c.x + shift,
        y: c.y,
    }))
}

/// `bbox` moved `shift` east.
pub(super) fn shift_bbox(bbox: &TileBounds, shift: f64) -> TileBounds {
    TileBounds::new(
        bbox.lng_min + shift,
        bbox.lat_min,
        bbox.lng_max + shift,
        bbox.lat_max,
    )
}

/// Join two world copies' pieces of one feature in one tile (#342). Pieces
/// of one family join into its multi type; mixed families, which no clip of
/// a single geometry produces, fall back to a collection, which the MVT
/// encoder splits by kind.
pub(super) fn join_wrapped_pieces(a: Geometry<f64>, b: Geometry<f64>) -> Geometry<f64> {
    use geo::{MultiLineString, MultiPoint, MultiPolygon};
    fn polygons(g: &Geometry<f64>) -> Option<Vec<geo::Polygon<f64>>> {
        match g {
            Geometry::Polygon(p) => Some(vec![p.clone()]),
            Geometry::MultiPolygon(m) => Some(m.0.clone()),
            _ => None,
        }
    }
    fn lines(g: &Geometry<f64>) -> Option<Vec<geo::LineString<f64>>> {
        match g {
            Geometry::LineString(l) => Some(vec![l.clone()]),
            Geometry::MultiLineString(m) => Some(m.0.clone()),
            _ => None,
        }
    }
    fn points(g: &Geometry<f64>) -> Option<Vec<geo::Point<f64>>> {
        match g {
            Geometry::Point(p) => Some(vec![*p]),
            Geometry::MultiPoint(m) => Some(m.0.clone()),
            _ => None,
        }
    }
    if let (Some(mut x), Some(y)) = (polygons(&a), polygons(&b)) {
        x.extend(y);
        return Geometry::MultiPolygon(MultiPolygon(x));
    }
    if let (Some(mut x), Some(y)) = (lines(&a), lines(&b)) {
        x.extend(y);
        return Geometry::MultiLineString(MultiLineString(x));
    }
    if let (Some(mut x), Some(y)) = (points(&a), points(&b)) {
        x.extend(y);
        return Geometry::MultiPoint(MultiPoint(x));
    }
    Geometry::GeometryCollection(geo::GeometryCollection(vec![a, b]))
}

/// One world copy's share of [`feature_tile_members`]: clip `geom` (whose
/// bbox is `bbox`) into every tile it belongs to at `zoom` within
/// `[key_lo, key_hi]`, appending to `out`.
pub(super) fn copy_tile_members(
    geom: &Geometry<f64>,
    bbox: &TileBounds,
    inputs: TileTarget<'_>,
    out: &mut Vec<(u64, TilePiece)>,
) {
    let TileTarget { zoom, opts, .. } = inputs;
    let bbox = *bbox;
    // Target leaf-tile ranges at `zoom` — the authority for which tiles this
    // feature belongs to. Derived from the BUFFER-EXPANDED bbox so a feature
    // sitting in a neighbouring tile's buffer is a member of that tile; the
    // bare `bbox` is still what the containment fast paths test against, and
    // candidates that turn out not to intersect the buffered tile are dropped
    // by the clip below.
    let ranges = member_ranges(&bbox, zoom, opts);

    // Dispatch on the *direct* path's cost — the ticket's own model,
    // `tiles_spanned × vertex_count`. The recursive cascade wins big when that
    // product explodes (few huge admin polygons: high span AND high vertex
    // count, the adm4 blowup), but its per-node overhead (an intermediate clip
    // at every pyramid node) is dead weight
    // for the common case of many features that are already small — overview
    // levels are pre-simplified, so a deep-zoom feature carries few vertices and
    // the plain per-tile clip is cheaper. Routing those through the direct loop
    // keeps them byte-identical to the pre-#226 path and avoids a regression on
    // dense corpora, while the giant polygons that actually caused the DNF take
    // the cascade.
    // `assume_simple` is the feature's ring simplicity, validated **once** by
    // the caller and threaded through every clip this feature performs (issue
    // #237, RC3). The O((n + m) log n) self-intersection sweep that
    // `clip_polygon` used to run on *every* tile now runs a single time per
    // feature; a continental
    // polygon touching thousands of tiles pays it once instead of thousands of
    // times. The clip output is unchanged — see `clip::clip_geometry_simple`.
    let direct_cost = tile_span(&ranges).saturating_mul(geom.coords_count() as u64);
    if direct_cost <= DIRECT_CLIP_BUDGET {
        feature_tile_members_direct(geom, &bbox, inputs, &ranges, out);
    } else {
        // Start the descent at the feature's covering tile (the deepest tile
        // whose bounds contain the whole feature bbox) rather than the world
        // root: every level above it is a single-child pass-through, so
        // skipping them is free and yields an identical leaf set.
        let root = covering_tile(&ranges, zoom);
        split_feature_into_tiles(root, geom, &bbox, inputs, &ranges, out);
    }
}

/// The edge buffer at `zoom` in world units, `tile width * buffer px / 256`
/// on both axes, as tippecanoe buffers a tile.
///
/// Tile MEMBERSHIP must be computed from the buffer-expanded bbox, not the bare
/// one: a feature lying outside a tile but inside its buffer still has to reach
/// that tile, or the neighbour has nothing to draw the overlapping part from and
/// the feature is sliced at the seam. Points showed this most starkly — with the
/// bare bbox every point lands in exactly one tile and a symbol straddling a
/// seam renders as a half circle.
#[inline]
pub(super) fn buffer_at_zoom(zoom: u8, opts: &ExportOptions) -> f64 {
    tile_width(zoom) * buffer_fraction(opts)
}

/// `bbox` grown by `buffer` on every side.
#[inline]
pub(super) fn expand_bbox(bbox: &TileBounds, buffer: f64) -> TileBounds {
    TileBounds::new(
        bbox.lng_min - buffer,
        bbox.lat_min - buffer,
        bbox.lng_max + buffer,
        bbox.lat_max + buffer,
    )
}

/// The leaf-tile ranges a feature with `bbox` belongs to at `zoom` — the buffer
/// widening applied in ONE place.
///
/// The scan (`size_bboxes`, which plans the partitions) and the emit
/// (`feature_tile_members`, which fills them) must agree on this set exactly:
/// the export requires every emitted key to land in a planned partition, and
/// `route_partition` fails the run on one that does not. Sharing one helper
/// makes them agree by construction rather than by matching edits.
#[inline]
pub(super) fn member_ranges(bbox: &TileBounds, zoom: u8, opts: &ExportOptions) -> BboxTileRanges {
    tile_ranges(&expand_bbox(bbox, buffer_at_zoom(zoom, opts)), zoom)
}

/// The keys within `window` of the tiles a feature in `bbox` is a member of,
/// if each holds it whole and no world copy of it has any.
pub(super) fn tiles_if_whole(
    bbox: &TileBounds,
    zoom: u8,
    opts: &ExportOptions,
    (key_lo, key_hi): (u64, u64),
) -> Option<Vec<u64>> {
    let buffer = buffer_at_zoom(zoom, opts);
    if near_world_edge(bbox, buffer) {
        return None;
    }
    let mut keys = Vec::new();
    for tc in tiles_in_ranges(&member_ranges(bbox, zoom, opts), zoom) {
        if !bbox_within_buffered(bbox, &tile_box(tc), buffer) {
            return None;
        }
        let key = tile_key(tc.x, tc.y, zoom);
        if (key_lo..=key_hi).contains(&key) {
            keys.push(key);
        }
    }
    Some(keys)
}

/// Direct-path cost budget, in `tiles_spanned × vertices` clip-vertex ops. At
/// or below it the per-tile direct clip beats the recursive cascade's per-node
/// overhead; above it the cascade's `O(depth)` vertex participation wins. Tuned
/// so pre-simplified overview features (low vertex count, modest span) stay on
/// the direct — and byte-identical — path, and only genuinely huge polygons
/// recurse.
pub(super) const DIRECT_CLIP_BUDGET: u64 = 100_000;

/// Cascade depth (levels remaining below a node) above which the four child
/// subtrees are split across Rayon threads (issue #237, RC4).
///
/// The wave already runs one `par_iter` task per feature, but a single
/// continental polygon — the adm4 straggler carries ~100k vertices and covers
/// thousands of tiles — serializes an entire level on one core while the other
/// 15 sit idle once the small features finish. Forking its cascade lets those
/// idle cores steal the subtrees. Only the coarse top of a large cascade forks
/// (a node this shallow roots ≥ `4^DEPTH` leaves, so the fork amortizes); the
/// dense lower levels recurse sequentially to avoid drowning the pool in
/// microtasks. Small features take the direct path and never reach here.
pub(super) const CASCADE_PARALLEL_DEPTH: u32 = 3;

/// Vertices in a cascade node's piece at which its children fork whatever
/// the depth (M1, #817): every child clips the whole piece, so a monster
/// coastline at a coarse zoom otherwise clips on one thread. The same
/// break-even reasoning as [`PARALLEL_ENCODE_MIN_COORDS`].
pub(super) const CASCADE_PARALLEL_COORDS: usize = 4096;

#[cfg(test)]
thread_local! {
    /// Cascade nodes that split their children across Rayon tasks.
    pub(super) static CASCADE_FORKS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Number of leaf tiles the feature's bbox covers at the target zoom (both
/// x-bands when it crosses the antimeridian).
#[inline]
pub(super) fn tile_span(ranges: &BboxTileRanges) -> u64 {
    let x1 = (ranges.x.1 - ranges.x.0 + 1) as u64;
    let x2 = ranges.x2.map_or(0, |(a, b)| (b - a + 1) as u64);
    let y = (ranges.y.1 - ranges.y.0 + 1) as u64;
    (x1 + x2) * y
}

/// The pre-#226 direct path: enumerate every tile the feature bbox covers and
/// clip the feature's full geometry against each (fast-pathing interior
/// features). Used for features whose direct cost is under
/// [`DIRECT_CLIP_BUDGET`]; its output is byte-identical to the historical
/// export. Appends `(key, geom)` members within `[key_lo, key_hi]` to `out`.
/// `assume_simple` is the per-feature ring-simplicity hint (issue #237, RC3).
pub(super) fn feature_tile_members_direct(
    geom: &Geometry<f64>,
    bbox: &TileBounds,
    inputs: TileTarget<'_>,
    ranges: &BboxTileRanges,
    out: &mut Vec<(u64, TilePiece)>,
) {
    let TileTarget {
        zoom,
        opts,
        assume_simple,
        diagnostics,
        ..
    } = inputs;
    for tc in tiles_in_ranges(ranges, zoom) {
        let key = tile_key(tc.x, tc.y, zoom);
        if !inputs.wants(key..=key) {
            continue;
        }
        let tb = tile_box(tc);
        let buffer = tb.width() * buffer_fraction(opts);
        if bbox_within_buffered(bbox, &tb, buffer) {
            out.push((key, TilePiece::Whole));
        } else if let Some(clipped) = clip_geometry_simple(
            geom,
            &tb,
            buffer,
            assume_simple,
            opts.simple_clip_fastpath,
            diagnostics,
        ) {
            out.push((key, TilePiece::Clipped(clipped)));
        }
    }
}

/// Every leaf tile in `ranges` at `zoom`, both x-bands when the bbox wraps.
/// The enumeration authority for the direct path, so it and the cascade (which
/// prunes on the same `ranges`) agree on the leaf set by construction.
pub(super) fn tiles_in_ranges(
    ranges: &BboxTileRanges,
    zoom: u8,
) -> impl Iterator<Item = TileCoord> + '_ {
    let bands = std::iter::once(ranges.x).chain(ranges.x2);
    bands.flat_map(move |(x0, x1)| {
        (x0..=x1)
            .flat_map(move |x| (ranges.y.0..=ranges.y.1).map(move |y| TileCoord::new(x, y, zoom)))
    })
}

/// The deepest tile whose subtree contains every tile the feature covers — the
/// common ancestor of the target range corners. Starting the cascade here
/// instead of at the world root skips the pure single-child descent while
/// producing an identical leaf set. Antimeridian-crossing ranges (two x-bands)
/// have no single covering tile below the root, so fall back to `(0, 0, 0)`.
#[inline]
pub(super) fn covering_tile(ranges: &BboxTileRanges, zoom: u8) -> TileCoord {
    if ranges.x2.is_some() {
        return TileCoord::new(0, 0, 0);
    }
    let (x_lo, x_hi) = ranges.x;
    let (y_lo, y_hi) = ranges.y;
    // Smallest shift `s` at which both corners share a tile = deepest common
    // ancestor (at zoom `zoom - s`).
    let mut s = 0u8;
    while s < zoom && !((x_lo >> s) == (x_hi >> s) && (y_lo >> s) == (y_hi >> s)) {
        s += 1;
    }
    TileCoord::new(x_lo >> s, y_lo >> s, zoom - s)
}

/// `true` when tile node `(x, y, z)`'s descendant-leaf footprint at `zoom`
/// overlaps the target ranges (i.e. the node's subtree contains at least one
/// tile the feature bbox covers).
#[inline]
pub(super) fn node_overlaps_ranges(node: TileCoord, zoom: u8, ranges: &BboxTileRanges) -> bool {
    let shift = (zoom - node.z) as u32;
    let x_lo = (node.x as u64) << shift;
    let x_hi = (((node.x as u64) + 1) << shift) - 1;
    let y_lo = (node.y as u64) << shift;
    let y_hi = (((node.y as u64) + 1) << shift) - 1;
    let overlaps = |a: (u32, u32), b: (u64, u64)| a.0 as u64 <= b.1 && b.0 <= a.1 as u64;
    if !overlaps(ranges.y, (y_lo, y_hi)) {
        return false;
    }
    overlaps(ranges.x, (x_lo, x_hi)) || ranges.x2.is_some_and(|x2| overlaps(x2, (x_lo, x_hi)))
}

/// `true` when tile node `(x, y, z)`'s descendant-leaf key range overlaps the
/// partition key window `[inputs.key_lo, inputs.key_hi]`. Keys are PMTiles tile ids
/// (#506), so a node's subtree spans an EXACT contiguous interval at `zoom`
/// — [`crate::tile::node_id_range`] — rather than the conservative,
/// gap-riddled bounding box the row-major key used to produce. The test is
/// therefore now precise, not just safe: it never skips a needed tile (the
/// exact leaf key guard still drops any non-member on top of this), and it no
/// longer visits branches whose subtree merely bounds, without overlapping,
/// the window. It is what keeps a giant feature's per-partition work bounded
/// to the partition's slice instead of re-walking the whole subtree once per
/// partition it spans. With [`TileTarget::wanted`], the subtree must also
/// hold a wanted key (#919).
#[inline]
pub(super) fn node_key_overlaps(node: TileCoord, inputs: &TileTarget<'_>) -> bool {
    inputs.wants(crate::tile::node_id_range(node, inputs.zoom))
}

/// One node of the cascade: emit `node`'s tile when it is a leaf, or return
/// what its children clip, borrowed when it is `cur` itself.
fn reduce_to_node<'a>(
    node: TileCoord,
    cur: &'a Geometry<f64>,
    cur_bbox: &TileBounds,
    inputs: TileTarget<'_>,
    ranges: &BboxTileRanges,
    out: &mut Vec<(u64, TilePiece)>,
) -> Option<(Cow<'a, Geometry<f64>>, TileBounds)> {
    let TileTarget {
        zoom,
        opts,
        assume_simple,
        diagnostics,
        source,
        ..
    } = inputs;
    // Prune: outside the feature's target tiles, or outside this partition.
    if !node_overlaps_ranges(node, zoom, ranges) || !node_key_overlaps(node, &inputs) {
        return None;
    }

    let tb = tile_box(node);
    let buffer = tb.width() * buffer_fraction(opts);

    if node.z == zoom {
        // Leaf tile. The prune above already proved this tile is in the
        // feature's target set; enforce the exact partition key window here.
        let key = tile_key(node.x, node.y, zoom);
        if !inputs.wants(key..=key) {
            return None;
        }
        // Fast path (H3(c) lever 4): a feature whose bbox lies entirely within
        // the buffered tile is unaffected by clipping — emit as-is. For a
        // feature interior to the leaf this reproduces the direct loop's
        // `geom.clone()` byte-for-byte, since every ancestor also fast-pathed
        // and `cur` is still the original geometry.
        if bbox_within_buffered(cur_bbox, &tb, buffer) {
            let piece = if std::ptr::eq(cur, source) {
                TilePiece::Whole
            } else {
                TilePiece::Clipped(cur.clone())
            };
            out.push((key, piece));
        } else if let Some(clipped) = clip_geometry_simple(
            cur,
            &tb,
            buffer,
            assume_simple,
            opts.simple_clip_fastpath,
            diagnostics,
        ) {
            out.push((key, TilePiece::Clipped(clipped)));
        }
        return None;
    }

    // Internal node: shrink `cur` to this node's buffered bounds before
    // splitting, so each child clips an already-halved geometry. Clipping to
    // `node ± buffer` (not the bare node) preserves the superset chain that
    // makes the cascade equal to a direct leaf clip.
    if bbox_within_buffered(cur_bbox, &tb, buffer) {
        // Feature already inside this node's buffered bounds — no clip needed;
        // descend with the same geometry (this is what makes the coarse top of
        // the pyramid essentially free).
        return Some((Cow::Borrowed(cur), *cur_bbox));
    }
    let clipped = clip_geometry_simple(
        cur,
        &tb,
        buffer,
        assume_simple,
        opts.simple_clip_fastpath,
        diagnostics,
    )?;
    let r = clipped.bounding_rect()?;
    let bbox = TileBounds::new(r.min().x, r.min().y, r.max().x, r.max().y);
    // `None` above: `cur` does not intersect this node's buffered bounds —
    // whole subtree pruned.
    Some((Cow::Owned(clipped), bbox))
}

/// Whether a node at `node_z` hands its children, each clipping `geom`, to
/// other workers: near the top of a large cascade (issue #237, RC4), or under
/// a piece of [`CASCADE_PARALLEL_COORDS`] vertices (M1, #817).
fn cascade_forks(node_z: u8, zoom: u8, geom: &Geometry<f64>) -> bool {
    (zoom - node_z) as u32 > CASCADE_PARALLEL_DEPTH
        || geom.coords_count() >= CASCADE_PARALLEL_COORDS
}

/// Clip `cur` into the tiles under `node`. A node that forks starts a flat
/// walk: every node of a depth is one item of one map, whatever its parent.
/// Emission order is irrelevant: `finish_group` buckets members by tile key,
/// and a feature emits at most one member per key.
///
/// #922: a map per forking node would park a worker at each; this parks one
/// per feature.
pub(super) fn split_feature_into_tiles(
    node: TileCoord,
    cur: &Geometry<f64>,
    cur_bbox: &TileBounds,
    inputs: TileTarget<'_>,
    ranges: &BboxTileRanges,
    out: &mut Vec<(u64, TilePiece)>,
) {
    let Some((geom, bbox)) = reduce_to_node(node, cur, cur_bbox, inputs, ranges, out) else {
        return;
    };
    let (geom, bbox) = (&*geom, &bbox);
    let children = node.children().expect("non-leaf node has children");
    if !cascade_forks(node.z, inputs.zoom, geom) {
        for child in children {
            split_feature_into_tiles(child, geom, bbox, inputs, ranges, out);
        }
        return;
    }
    #[cfg(test)]
    CASCADE_FORKS.with(|c| c.set(c.get() + 1));
    // The nodes of one depth, each with the piece it clips (`None`: `geom`).
    type Piece = Option<Arc<(Geometry<f64>, TileBounds)>>;
    let mut depth: Vec<(TileCoord, Piece)> = children.map(|c| (c, None)).into();
    while !depth.is_empty() {
        let walked = crate::owner_map::owner_map_into(depth, |(node, piece)| {
            let (mut members, mut deeper) = (Vec::new(), Vec::new());
            let (cur, cur_bbox) = piece.as_deref().map_or((geom, bbox), |(g, b)| (g, b));
            if let Some((clipped, b)) =
                reduce_to_node(node, cur, cur_bbox, inputs, ranges, &mut members)
            {
                let piece = match clipped {
                    Cow::Owned(g) => Some(Arc::new((g, b))),
                    Cow::Borrowed(_) => piece.clone(),
                };
                let (cur, cur_bbox) = piece.as_deref().map_or((geom, bbox), |(g, b)| (g, b));
                let children = node.children().expect("non-leaf node has children");
                if cascade_forks(node.z, inputs.zoom, cur) {
                    deeper.extend(children.map(|c| (c, piece.clone())));
                } else {
                    for child in children {
                        split_feature_into_tiles(
                            child,
                            cur,
                            cur_bbox,
                            inputs,
                            ranges,
                            &mut members,
                        );
                    }
                }
            }
            (members, deeper)
        });
        depth = Vec::new();
        for (mut members, mut deeper) in walked {
            out.append(&mut members);
            depth.append(&mut deeper);
        }
    }
}

/// Test helper: run the direct path unconditionally (bypassing the dispatch
/// budget) and collect its members — the oracle the recursive cascade is
/// verified against.
#[cfg(test)]
pub(super) fn members_direct_vec(
    geom: &Geometry<f64>,
    zoom: u8,
    opts: &ExportOptions,
    key_lo: u64,
    key_hi: u64,
) -> Vec<(u64, Geometry<f64>)> {
    let Some(rect) = geom.bounding_rect() else {
        return Vec::new();
    };
    let bbox = TileBounds::new(rect.min().x, rect.min().y, rect.max().x, rect.max().y);
    let ranges = member_ranges(&bbox, zoom, opts);
    let assume_simple = geometry_is_simple(geom);
    let mut out = Vec::new();
    feature_tile_members_direct(
        geom,
        &bbox,
        TileTarget {
            zoom,
            opts,
            key_lo,
            key_hi,
            assume_simple,
            diagnostics: &crate::diagnostics::Diagnostics::default(),
            source: geom,
            wanted: None,
        },
        &ranges,
        &mut out,
    );
    out.into_iter()
        .map(|(key, piece)| match piece {
            TilePiece::Whole => (key, geom.clone()),
            TilePiece::Clipped(g) => (key, g),
        })
        .collect()
}

/// Test helper: run the recursive cascade unconditionally (bypassing the
/// dispatch budget) and collect its members.
#[cfg(test)]
pub(super) fn members_recursive_vec(
    geom: &Geometry<f64>,
    zoom: u8,
    opts: &ExportOptions,
    key_lo: u64,
    key_hi: u64,
) -> Vec<(u64, Geometry<f64>)> {
    let Some(rect) = geom.bounding_rect() else {
        return Vec::new();
    };
    let bbox = TileBounds::new(rect.min().x, rect.min().y, rect.max().x, rect.max().y);
    // Same widening as `feature_tile_members`, or the oracle compares the
    // cascade over a narrower tile set than the direct path walks.
    let ranges = member_ranges(&bbox, zoom, opts);
    let root = covering_tile(&ranges, zoom);
    let assume_simple = geometry_is_simple(geom);
    let mut out = Vec::new();
    split_feature_into_tiles(
        root,
        geom,
        &bbox,
        TileTarget {
            zoom,
            opts,
            key_lo,
            key_hi,
            assume_simple,
            diagnostics: &crate::diagnostics::Diagnostics::default(),
            source: geom,
            wanted: None,
        },
        &ranges,
        &mut out,
    );
    out.into_iter()
        .map(|(key, piece)| match piece {
            TilePiece::Whole => (key, geom.clone()),
            TilePiece::Clipped(g) => (key, g),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use geo::LineString;

    use super::super::tests::*;
    use super::*;

    // --- recursive splitter equivalence (issue #226) -------------------------

    /// #750: the fill may take a quarter of a tile's size limit (a compressed
    /// limit read as twice that many raw bytes), so the size valve does not
    /// have to squeeze the tile's own features into half of it.
    #[test]
    fn the_fill_tile_bytes_are_a_quarter_of_the_limit() {
        let raw = ExportOptions {
            tile_size_limit: Some(1000),
            compressed_tile_size_limit: None,
            ..ExportOptions::default()
        };
        assert_eq!(fill_tile_bytes(&raw), 250);
        let gz = ExportOptions {
            tile_size_limit: None,
            compressed_tile_size_limit: Some(1000),
            ..ExportOptions::default()
        };
        assert_eq!(fill_tile_bytes(&gz), 500);
        let none = ExportOptions {
            tile_size_limit: None,
            compressed_tile_size_limit: None,
            ..ExportOptions::default()
        };
        assert_eq!(fill_tile_bytes(&none), usize::MAX);
    }

    /// #750: fill features are drawn but not counted as tile features, so the
    /// report and tilestats count the data's own features, and a tile whose
    /// features all failed to encode is not written for its fill alone.
    #[test]
    fn fill_features_do_not_count_as_tile_features() {
        let tb = tile_box(TileCoord::new(512, 300, 10));
        let fill = [fill_square(7, 0, 0, 100)];
        let mvt = build_mvt::<Member>(
            &test_gzip_cache(),
            &[],
            &tb,
            &ExportOptions::default(),
            &[&fill[0]],
            &crate::diagnostics::Diagnostics::default(),
        );
        assert_eq!(mvt.features, 0);
        assert!(!mvt.data.is_empty(), "the fill is still encoded");
        assert_eq!(
            mvt.source_ids,
            vec![7],
            "drawn fill retains its host source identity"
        );
    }

    /// A z10 tile of 400 small, merge-able squares with a tag each, and a
    /// fill of 80 squares between them.
    fn crowded_tile() -> (TileBounds, Vec<Member>, Vec<FillFeature>) {
        let tb = tile_box(TileCoord::new(512, 300, 10));
        let (dx, dy) = (
            (tb.lng_max - tb.lng_min) / 40.0,
            (tb.lat_max - tb.lat_min) / 40.0,
        );
        let members: Vec<Member> = (0..400u64)
            .zip(GapBox::stepping(std::iter::repeat(1)))
            .map(|(i, bbox)| {
                let (c, r) = ((i % 20) as f64, (i / 20) as f64);
                let (x, y) = (tb.lng_min + 2.0 * c * dx, tb.lat_min + 2.0 * r * dy);
                Member {
                    key: 0,
                    seq: i,
                    rank: point_rank(i),
                    geom: Geometry::Polygon(
                        geo::Rect::new(
                            geo::coord! { x: x, y: y },
                            geo::coord! { x: x + dx, y: y + dy },
                        )
                        .to_polygon(),
                    ),
                    props: SharedProps::new(vec![(Arc::from("n"), PropertyValue::UInt(i))]),
                    id: Some(i),
                    bbox,
                    layer: 0,
                }
            })
            .collect();
        let fill: Vec<FillFeature> = (0..80)
            .map(|i| fill_square(i as u64, 50 * (i % 40) + 2000, 100 * (i / 40) + 2000, 40))
            .collect();
        (tb, members, fill)
    }

    /// #788 phase 1: this guard is already green on main. Fill geometry is
    /// encoded once; the repeated work is the tile builder and fit checks.
    #[test]
    fn phase1_first_fit_encodes_fill_polygons_once() {
        coverage_fill::cost_probe::take();
        let (tb, members, fill) = crowded_tile();
        let polygons: usize = fill.iter().map(|f| f.polygons).sum();
        let mut tally = FillTally::default();
        let mvt = encode_tile(
            &test_gzip_cache(),
            &members,
            &tb,
            &ExportOptions::default(),
            &fill,
            &mut tally,
            &crate::diagnostics::Diagnostics::default(),
        );
        let counts = coverage_fill::cost_probe::take();
        assert_eq!(tally.polygons, polygons);
        assert_eq!(mvt.valve.passes, 2, "one base encode plus one fill pass");
        assert_eq!(counts.fill_polygons_encoded, polygons, "{counts:?}");
        assert_eq!(counts.fill_passes, 1, "{counts:?}");
    }

    /// #767: the base tile already has gzip bytes after its valve fit check.
    /// `with_fill` must reuse that answer before attempting its first fill.
    #[test]
    fn phase1_fill_does_not_recompress_the_cached_base_tile() {
        coverage_fill::cost_probe::take();
        let (tb, members, fill) = crowded_tile();
        let mut tally = FillTally::default();
        let mvt = encode_tile(
            &test_gzip_cache(),
            &members,
            &tb,
            &ExportOptions {
                compressed_tile_size_limit: Some(500_000),
                ..Default::default()
            },
            &fill,
            &mut tally,
            &crate::diagnostics::Diagnostics::default(),
        );
        let counts = coverage_fill::cost_probe::take();
        assert!(mvt.gzip.is_some());
        assert_eq!(counts.fill_passes, 1);
        assert_eq!(
            counts.cached_gzip_rechecks, 0,
            "a cached base tile was sent through gzip again: {counts:?}"
        );
    }

    /// #750: the fill takes only the room the tile's own features leave. A
    /// tile whose features fit, but not with all of its fill, sheds fill;
    /// no feature is merged or dropped for it.
    #[test]
    fn the_fill_only_takes_the_slack_its_features_leave() {
        let (tb, members, fill) = crowded_tile();
        let bare = encode_tile(
            &test_gzip_cache(),
            &members,
            &tb,
            &ExportOptions::default(),
            &[],
            &mut FillTally::default(),
            &crate::diagnostics::Diagnostics::default(),
        );
        let all: Vec<&FillFeature> = fill.iter().collect();
        let full = build_mvt(
            &test_gzip_cache(),
            &members,
            &tb,
            &ExportOptions::default(),
            &all,
            &crate::diagnostics::Diagnostics::default(),
        );
        let limit = bare.data.len() + (full.data.len() - bare.data.len()) / 2;
        for valve in [SizeValve::Merge, SizeValve::Drop] {
            let opts = ExportOptions {
                tile_size_limit: Some(limit),
                compressed_tile_size_limit: None,
                size_valve: valve,
                ..ExportOptions::default()
            };
            let mut tally = FillTally::default();
            let mvt = encode_tile(
                &test_gzip_cache(),
                &members,
                &tb,
                &opts,
                &fill,
                &mut tally,
                &crate::diagnostics::Diagnostics::default(),
            );
            assert_eq!((mvt.valve.merged, mvt.valve.dropped), (0, 0), "{valve:?}");
            assert_eq!(mvt.features, members.len(), "{valve:?}");
            assert!(
                mvt.data.len() <= limit,
                "{valve:?}: {} > {limit}",
                mvt.data.len()
            );
            assert!(tally.shed > 0 && tally.polygons > 0, "{valve:?}: {tally:?}");
        }
    }

    /// #922: a tile that merges gives its source points back after the first
    /// pass that draws them. One that fits at once needs them for its fill.
    #[test]
    fn a_merging_tile_gives_its_source_points_back() {
        let (tb, members, fill) = crowded_tile();
        let released = |limit| {
            let opts = ExportOptions {
                tile_size_limit: limit,
                compressed_tile_size_limit: None,
                ..ExportOptions::default()
            };
            let cache = test_gzip_cache();
            let encode = || {
                encode_tile(
                    &cache,
                    &members,
                    &tb,
                    &opts,
                    &fill,
                    &mut FillTally::default(),
                    &crate::diagnostics::Diagnostics::default(),
                )
            };
            let (mvt, counts) = crate::valve_counter::measure(encode);
            (mvt.valve.passes > 2, counts.released)
        };
        assert_eq!(released(None), (false, 0));
        assert_eq!(released(Some(6_000)), (true, members.len()));
    }

    /// #922: on the coarsest grid only dropping whole features is left. The
    /// fill is then added to what was drawn, for the source points are gone.
    #[test]
    fn the_last_drops_leave_their_drawing_for_the_fill() {
        let (tb, mut members, fill) = crowded_tile();
        // Nothing merges, and two features alone are over: every cut leaves
        // both, so the cuts run out with more than one left.
        for (i, m) in members.iter_mut().enumerate() {
            m.bbox = GapBox::NONE;
            if i < 2 {
                let text = PropertyValue::String(["x", "y"][i].repeat(15_100));
                m.props = SharedProps::new(vec![(Arc::from(format!("t{i}")), text)]);
                let Geometry::Polygon(p) = &m.geom else {
                    unreachable!()
                };
                let mut ring = p.exterior().0.clone();
                ring.insert(1, (ring[0] + ring[1]) / 2.0);
                m.geom = Geometry::Polygon(geo::Polygon::new(ring.into(), vec![]));
            }
        }
        let opts = ExportOptions {
            extent: MIN_VALVE_EXTENT,
            tile_size_limit: Some(30_000),
            compressed_tile_size_limit: None,
            ..ExportOptions::default()
        };
        let mut tally = FillTally::default();
        let mvt = encode_tile(
            &test_gzip_cache(),
            &members,
            &tb,
            &opts,
            &fill[..1],
            &mut tally,
            &crate::diagnostics::Diagnostics::default(),
        );
        assert!(mvt.valve.passes > MAX_DROP_PASSES + 1, "{:?}", mvt.valve);
        assert_eq!((mvt.valve.merged, mvt.valve.over_limit), (0, 0));
        assert!(mvt.data.len() <= 30_000 && tally.polygons > 0, "{tally:?}");
    }

    /// #750: a tile with no room for any of its fill is written without it,
    /// and the encodes spent trying still count as valve passes, so the
    /// work ratchets see them.
    #[test]
    fn fill_that_never_fits_still_counts_its_encodes() {
        let (tb, members, fill) = crowded_tile();
        let bare = encode_tile(
            &test_gzip_cache(),
            &members,
            &tb,
            &ExportOptions::default(),
            &[],
            &mut FillTally::default(),
            &crate::diagnostics::Diagnostics::default(),
        );
        let opts = ExportOptions {
            tile_size_limit: Some(bare.data.len()),
            compressed_tile_size_limit: None,
            ..ExportOptions::default()
        };
        let mut tally = FillTally::default();
        let mvt = encode_tile(
            &test_gzip_cache(),
            &members,
            &tb,
            &opts,
            &fill,
            &mut tally,
            &crate::diagnostics::Diagnostics::default(),
        );
        assert_eq!(mvt.data, bare.data, "the tile goes without its fill");
        assert_eq!(tally.polygons, 0);
        assert!(mvt.valve.passes > 1, "{:?}", mvt.valve);
    }

    /// #750: on a tile over its limit without the fill, the valve decides
    /// exactly as with no fill at all.
    #[test]
    fn the_fill_does_not_change_what_the_valve_keeps() {
        let (tb, members, fill) = crowded_tile();
        let bare_size = encode_tile(
            &test_gzip_cache(),
            &members,
            &tb,
            &ExportOptions::default(),
            &[],
            &mut FillTally::default(),
            &crate::diagnostics::Diagnostics::default(),
        )
        .data
        .len();
        for valve in [SizeValve::Merge, SizeValve::Drop] {
            let opts = ExportOptions {
                tile_size_limit: Some(bare_size / 2),
                compressed_tile_size_limit: None,
                size_valve: valve,
                ..ExportOptions::default()
            };
            let without = encode_tile(
                &test_gzip_cache(),
                &members,
                &tb,
                &opts,
                &[],
                &mut FillTally::default(),
                &crate::diagnostics::Diagnostics::default(),
            );
            let with = encode_tile(
                &test_gzip_cache(),
                &members,
                &tb,
                &opts,
                &fill,
                &mut FillTally::default(),
                &crate::diagnostics::Diagnostics::default(),
            );
            assert!(
                without.valve.merged + without.valve.dropped > 0,
                "{valve:?}"
            );
            assert_eq!(
                (with.valve.merged, with.valve.dropped, with.features),
                (
                    without.valve.merged,
                    without.valve.dropped,
                    without.features
                ),
                "{valve:?}"
            );
            assert!(
                with.data.len() <= bare_size / 2 || with.data == without.data,
                "{valve:?}"
            );
        }
    }

    /// #750: each fill polygon is drawn with the id and tags of the feature
    /// it lies in, one fill feature per host, so an attribute-styled map
    /// colours the fill like its neighbours.
    #[test]
    fn fill_polygons_carry_their_host_features_tags() {
        let zoom = 10;
        let tb = tile_box(TileCoord::new(512, 300, zoom));
        let mid = (tb.lng_min + tb.lng_max) / 2.0;
        let half = |lng0: f64, lng1: f64, name: &str, id: u64| Member {
            key: 0,
            seq: 0,
            rank: point_rank(0),
            geom: Geometry::Polygon(
                geo::Rect::new(
                    geo::coord! { x: lng0, y: tb.lat_min },
                    geo::coord! { x: lng1, y: tb.lat_max },
                )
                .to_polygon(),
            ),
            props: SharedProps::new(vec![(
                Arc::from("name"),
                PropertyValue::String(name.to_string()),
            )]),
            id: Some(id),
            bbox: GapBox::NONE,
            layer: 0,
        };
        let members = [
            half(tb.lng_min, mid, "west", 7),
            half(mid, tb.lng_max, "east", 9),
        ];
        let square =
            |x: i32, y: i32| vec![vec![(x, y), (x + 100, y), (x + 100, y + 100), (x, y + 100)]];
        // Two polygons in the west half, one in the east half.
        let polys = vec![square(100, 100), square(3000, 2000), square(300, 3000)];
        let (fill, tally) = fill_features(
            &polys,
            &members,
            &tb,
            &ExportOptions::default(),
            &crate::diagnostics::Diagnostics::default(),
        );
        assert_eq!(
            tally,
            FillTally {
                polygons: 3,
                vertices: 12,
                shed: 0
            }
        );
        let tagged: Vec<(Option<u64>, String)> = fill
            .iter()
            .map(|f| match f.props.iter().next().unwrap().1 {
                PropertyRef::String(s) => (f.id, s.to_owned()),
                other => panic!("unexpected tag {other:?}"),
            })
            .collect();
        assert_eq!(
            tagged,
            vec![(Some(7), "west".to_string()), (Some(9), "east".to_string())]
        );
        assert!(fill.iter().all(|f| !f.cmds.is_empty()));
    }

    /// The recursive cascade must emit the same tile-key set as the direct
    /// (full-geometry, per-tile) oracle, and each tile's encoded MVT bytes must
    /// match.
    fn assert_recursive_matches_direct(geom: &Geometry<f64>, zoom: u8, opts: &ExportOptions) {
        let rec = members_by_key(members_recursive_vec(geom, zoom, opts, 0, u64::MAX));
        let dir = members_by_key(members_direct_vec(geom, zoom, opts, 0, u64::MAX));
        let mut rk: Vec<u64> = rec.keys().copied().collect();
        rk.sort_unstable();
        let mut dk: Vec<u64> = dir.keys().copied().collect();
        dk.sort_unstable();
        assert_eq!(rk, dk, "tile key set diverges at z{zoom}");
        for k in rk {
            let (kx, ky) = key_to_xy(k, zoom);
            assert_eq!(
                tile_mvt(k, &rec[&k], zoom, opts),
                tile_mvt(k, &dir[&k], zoom, opts),
                "tile ({kx}, {ky}) MVT diverges at z{zoom}",
            );
        }
    }

    /// M1 (#817): a monster coastline holds tens of thousands of vertices in
    /// one feature. At a coarse zoom its whole cascade ran on one thread:
    /// each child re-clips the parent's piece, four times per node.
    #[test]
    fn a_huge_feature_forks_its_cascade_at_coarse_zooms() {
        let coast = Geometry::LineString(LineString::from(
            (0..20_000)
                .map(|k| {
                    let t = f64::from(k) / 20_000.0;
                    (-150.0 + 300.0 * t, 60.0 * (t * 40.0).sin())
                })
                .collect::<Vec<_>>(),
        ));
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(1)
            .build()
            .unwrap();
        let forks = pool.install(|| {
            CASCADE_FORKS.with(|c| c.set(0));
            members_recursive_vec(&coast, 3, &ExportOptions::default(), 0, u64::MAX);
            CASCADE_FORKS.with(|c| c.get())
        });
        assert!(forks > 0, "the z3 cascade never forked");
        assert_recursive_matches_direct(&coast, 3, &ExportOptions::default());
    }

    /// Cross-check the recursive cascade against the direct oracle across a
    /// corpus that exercises interior, seam-crossing, concave, wide, dense and
    /// antimeridian features at a range of zooms (incl. depth-14 cascades). The
    /// full unbounded key range stands in for a single all-covering partition.
    #[test]
    fn recursive_split_matches_direct_oracle() {
        // Pin the fast path OFF: this oracle asserts the recursive cascade and
        // the direct clip produce byte-identical MVT, which is a property of the
        // splitter (#226) and holds only under the deterministic i_overlay clip.
        // With `simple_clip_fastpath` on (the default), Sutherland–Hodgman
        // rotates a clipped simple ring to a different start vertex, and the
        // rotation differs between the recursive-halving and direct-clip paths —
        // render-equivalent but not byte-identical, so the two paths legitimately
        // diverge in bytes here. That render-equivalence is covered separately by
        // the `clip.rs` `fastpath_*_render_equivalent` tests.
        let opts = ExportOptions {
            simple_clip_fastpath: false,
            ..Default::default()
        };
        for (name, geom, zooms) in equivalence_corpus() {
            for z in zooms {
                // Panics carry the feature name via the zoom-tagged messages;
                // prefix here for quick triage.
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    assert_recursive_matches_direct(&geom, z, &opts);
                }))
                .unwrap_or_else(|_| panic!("equivalence failed for feature '{name}' at z{z}"));
            }
        }
    }

    /// `tile_buffer` is documented — and named — in TILE PIXELS, the unit
    /// tippecanoe's `--buffer` uses. It was divided by `extent`, the MVT
    /// coordinate resolution, making the real buffer 16x narrower than the
    /// number said (the default 8 "pixels" was half a pixel) and coupling it to
    /// a knob that has nothing to do with it: raising `extent` narrowed the
    /// buffer.
    ///
    /// Pinned in MVT units so the expected value is legible: the default 5 px
    /// (tippecanoe's `-b 5`) of a nominal 256 px tile is 80 units at extent
    /// 4096.
    #[test]
    fn tile_buffer_is_tile_pixels_not_extent_units() {
        let opts = ExportOptions::default();
        assert_eq!(opts.tile_buffer, 5);
        assert_eq!(opts.extent, 4096);

        let in_mvt_units = buffer_fraction(&opts) * f64::from(opts.extent);
        assert!(
            (in_mvt_units - 80.0).abs() < 1e-9,
            "5 tile pixels must be 80 MVT units at extent 4096, got {in_mvt_units}"
        );

        // Raising the extent must not change how wide the buffer is on the
        // ground — it only changes how finely that width is expressed.
        let finer = ExportOptions {
            extent: 8192,
            ..Default::default()
        };
        assert!(
            (buffer_fraction(&finer) - buffer_fraction(&opts)).abs() < 1e-12,
            "extent must not affect the buffer width"
        );
    }

    /// A feature just inside a neighbouring tile's edge buffer must be a member
    /// of that tile too, or the neighbour has nothing to draw the overlapping
    /// part from and the feature is sliced at the seam. `--tile-buffer` is
    /// documented as "carried across tile seams so features don't clip at
    /// boundaries", which only holds if buffer widens tile MEMBERSHIP and not
    /// just the clip rectangle of tiles the feature already occupies.
    ///
    /// The z1 seam is at lng 0, with tile (0,0) to its west and (1,0) to its
    /// east. A point just east of the seam is inside (0,0) once that tile is
    /// grown by its 8 px buffer, so both tiles must carry it. tippecanoe emits
    /// it in both. A point comfortably beyond the buffer must NOT be in (0,0) —
    /// without that half the assertion passes for any buffer at all, including
    /// a wildly too-wide one.
    #[test]
    fn point_in_neighbour_buffer_is_a_member_of_that_tile() {
        let opts = ExportOptions::default();
        let zoom = 1;
        // Buffer in degrees at z1: tile_width * buffer_px / 256
        // = 180 * 8 / 256 = 5.625°.
        let buffer_deg = buffer_at_zoom(zoom, &opts);
        let west = tile_key(0, 0, zoom);
        let east = tile_key(1, 0, zoom);

        // Inside (0,0)'s buffer, and inside (1,0) proper.
        let inside = 0.9 * buffer_deg;
        let keys = members_by_key(feature_tile_members(
            &Geometry::Point(geo::Point::new(inside, 10.0)),
            zoom,
            &opts,
            0,
            u64::MAX,
            &crate::diagnostics::Diagnostics::default(),
        ));
        assert!(keys.contains_key(&east), "must be in its own tile (1,0)");
        assert!(
            keys.contains_key(&west),
            "point {inside}° is within tile (0,0)'s {buffer_deg}° buffer but was \
             not made a member of it; emitted tiles: {:?}",
            keys.keys().collect::<Vec<_>>()
        );

        // Beyond the buffer: (1,0) only. Pins the buffer's WIDTH, not just that
        // some widening happens.
        let outside = 1.5 * buffer_deg;
        let keys = members_by_key(feature_tile_members(
            &Geometry::Point(geo::Point::new(outside, 10.0)),
            zoom,
            &opts,
            0,
            u64::MAX,
            &crate::diagnostics::Diagnostics::default(),
        ));
        assert!(keys.contains_key(&east), "must be in its own tile (1,0)");
        assert!(
            !keys.contains_key(&west),
            "point {outside}° is {buffer_deg}° beyond tile (0,0) and must not be \
             a member of it; emitted tiles: {:?}",
            keys.keys().collect::<Vec<_>>()
        );
    }

    /// A bbox lying wholly outside the lon/lat domain must not come back from
    /// [`expand_bbox`] looking wrapped.
    ///
    /// Clamping each edge on its own crosses them over — `lng_min` floored at
    /// -180, `lng_max` capped at +180 — and `tile_ranges_for_bbox` reads
    /// `lng_min > lng_max` as an antimeridian crossing and returns EVERY tile
    /// column: 16,385 of them at z14, for a feature that belongs to none. A
    /// dataset on the 0..360 convention, or one stray Pacific point at lng
    /// 180.001, is enough. It fires at `--tile-buffer 0` too, so the defect is
    /// in the clamp rather than the buffer width.
    #[test]
    fn out_of_domain_bbox_does_not_claim_every_tile_column() {
        for tile_buffer in [0, 8, 128] {
            let opts = ExportOptions {
                tile_buffer,
                ..Default::default()
            };
            for zoom in [1u8, 10, 14] {
                for lng in [180.5, -180.5] {
                    let bbox = plane::lonlat::boxed(lng, -17.0, lng, -17.0);
                    let widened = expand_bbox(&bbox, buffer_at_zoom(zoom, &opts));
                    assert!(
                        widened.lng_min <= widened.lng_max,
                        "expand_bbox manufactured a wrapped bbox at lng {lng}, z{zoom}, \
                         buffer {tile_buffer}: {widened:?}"
                    );
                    let ranges = member_ranges(&bbox, zoom, &opts);
                    assert!(
                        ranges.x2.is_none(),
                        "out-of-domain bbox at lng {lng}, z{zoom}, buffer {tile_buffer} \
                         took the antimeridian branch: {ranges:?}"
                    );
                    let span = u64::from(ranges.x.1 - ranges.x.0 + 1);
                    assert!(
                        span <= 2,
                        "out-of-domain bbox at lng {lng}, z{zoom}, buffer {tile_buffer} \
                         claims {span} tile columns"
                    );
                }
            }
        }
    }
}
