use super::*;

/// A clipped member's geometry, packed on the export's grid ([`Grid::pack`]),
/// until it is copied to its [`Run`].
#[derive(Clone)]
pub(super) enum MemberGeom {
    Point(geo::Point<f64>),
    /// The feature whole, as its row of the read batch holds it (#840).
    Row,
    /// The feature whole, one copy for every tile and level whose buffered
    /// bounds hold it (#815).
    Whole(Arc<[u8]>),
    Clipped(Box<[u8]>),
}

impl MemberGeom {
    fn pack<B: From<Vec<u8>>>(grid: Grid, g: &Geometry<f64>, kind: fn(B) -> Self) -> Self {
        if let Geometry::Point(p) = g {
            return MemberGeom::Point(grid.snap(p.0).into());
        }
        let mut bytes = Vec::with_capacity(64);
        grid.pack(&mut bytes, g);
        kind(bytes.into())
    }

    pub(super) fn whole(grid: Grid, g: &Geometry<f64>) -> Self {
        Self::pack(grid, g, MemberGeom::Whole)
    }

    pub(super) fn clipped(grid: Grid, g: &Geometry<f64>) -> Self {
        Self::pack(grid, g, MemberGeom::Clipped)
    }

    /// A row's own `bytes`, a valid packed geometry that spans `bbox`.
    pub(super) fn of_row(bytes: &[u8], bbox: &TileBounds) -> Self {
        if bytes[0] == 0 {
            return MemberGeom::Point(geo::Point::new(bbox.lng_min, bbox.lat_min));
        }
        MemberGeom::Row
    }

    /// The geometry to store, given its `row`'s own bytes.
    pub(super) fn to_store<'a>(&'a self, row: &'a [u8]) -> NewGeom<'a> {
        match self {
            MemberGeom::Point(p) => NewGeom::Point(*p),
            MemberGeom::Row => NewGeom::Packed(row, true),
            MemberGeom::Whole(bytes) => NewGeom::Packed(bytes, true),
            MemberGeom::Clipped(bytes) => NewGeom::Packed(bytes, false),
        }
    }
}

/// A feature's share of one tile: the feature whole, when the tile's
/// buffered bounds hold it, or its clip.
pub(super) enum TilePiece {
    Whole,
    Clipped(Geometry<f64>),
}

/// One tile member: a feature's clipped geometry destined for the tile with
/// key `key`, the feature's row in the convert's input (the within-tile
/// order), the feature's MVT properties (shared across the feature's tile
/// copies), and its resolved `--feature-id` (#443), if any -- also shared
/// across every tile/zoom copy of the feature, which is what makes the id
/// stable across tile and zoom boundaries.
///
/// The stores hold members packed in a [`Run`]; a tile's encode unpacks its
/// own ([`TileRuns::unpack`]).
#[cfg_attr(test, derive(Clone))]
pub(super) struct Member<G = Geometry<f64>> {
    pub(super) key: u64,
    pub(super) seq: u64,
    /// The feature's point-thinning rank (#768, [`point_rank`]): the same in
    /// every tile and zoom that holds the feature, so a drop that keeps the
    /// best-ranked points nests across zooms and agrees across tile edges.
    pub(super) rank: u64,
    pub(super) geom: G,
    pub(super) props: SharedProps,
    /// `Some` on every member when [`ExportOptions::feature_id`] is set
    /// (every row of the file validated up front, #443); `None` when it is
    /// not, in which case the MVT id is omitted.
    pub(super) id: Option<u64>,
    /// What the feature's gap in the tile is measured by (#745), on the
    /// unclipped geometry: see [`coalesce_valve`].
    pub(super) bbox: GapBox,
    /// The layer the member draws in, by its place in
    /// [`TileEncoding::layers`]; 0 in a layer's own export. The size valve
    /// merges only within one.
    pub(super) layer: u16,
}

impl<G> Member<G> {
    /// This member with `geom` for its geometry.
    pub(super) fn with_geom<H>(self, geom: H) -> Member<H> {
        Member {
            key: self.key,
            seq: self.seq,
            rank: self.rank,
            geom,
            props: self.props,
            id: self.id,
            bbox: self.bbox,
            layer: self.layer,
        }
    }
}

/// One level's result from the scan pass ([`scan_all_levels`]).
#[cfg_attr(test, derive(Debug, PartialEq))]
pub(super) struct LevelScan {
    /// Rows in the level band.
    pub(super) feature_count: usize,
    /// Union of feature bboxes (`None` when no feature has one).
    pub(super) bounds: Option<TileBounds>,
    /// Member count per tile key, ascending PMTiles tile id (#506; ascending
    /// `(x, y)` before it).
    pub(super) tile_counts: BTreeMap<u64, usize>,
}

/// A contiguous range of tile keys, processed (and written) as one unit.
pub(super) struct Partition {
    pub(super) key_lo: u64,
    pub(super) key_hi: u64,
    /// The partition's tile bounds plus a one-tile margin, used to prune row
    /// groups on the partition's read pass. Pruning is conservative: a
    /// feature assigned to a tile in this partition has a bbox intersecting
    /// that tile's bounds, hence intersecting this region.
    pub(super) bbox: PruneRegion,
    /// Summed member count (for balancing).
    pub(super) members: usize,
}

/// The region a read prunes row groups to: the union of tile bounds west
/// of the prime meridian and the union east of it, kept apart. A partition
/// whose tiles sit on both sides of the antimeridian (the Chatham Islands
/// and the NZ mainland, adjacent in tile order) is then two narrow
/// rectangles, where one union rectangle spans every longitude and selects
/// every row group at those latitudes. Splitting at the prime meridian
/// instead of at ±180 handles both: a region across the prime meridian is
/// two rectangles that meet, covering what its union did.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct PruneRegion {
    pub(super) west: Option<TileBounds>,
    pub(super) east: Option<TileBounds>,
}

impl PruneRegion {
    pub(super) fn of(bounds: TileBounds) -> Self {
        let mut region = PruneRegion {
            west: None,
            east: None,
        };
        region.add(&bounds);
        region
    }
    /// Add one tile's bounds to the side it lies on. A tile lies on one
    /// side at every zoom but 0, whose one tile goes east.
    pub(super) fn add(&mut self, bounds: &TileBounds) {
        let side = if bounds.lng_max <= 0.0 {
            &mut self.west
        } else {
            &mut self.east
        };
        match side {
            Some(b) => b.expand(bounds),
            None => *side = Some(*bounds),
        }
    }
    pub(super) fn expand(&mut self, other: &PruneRegion) {
        for b in other.rects() {
            self.add(&b);
        }
    }
    /// Grow each rectangle by `margin` on every side.
    pub(super) fn grow(&mut self, margin: f64) {
        for b in [&mut self.west, &mut self.east].into_iter().flatten() {
            *b = TileBounds::new(
                b.lng_min - margin,
                b.lat_min - margin,
                b.lng_max + margin,
                b.lat_max + margin,
            );
        }
    }
    pub(super) fn rects(&self) -> impl Iterator<Item = TileBounds> {
        self.west.into_iter().chain(self.east)
    }
}

/// Shared per-level context for partition processing.
/// Deterministic work counts the #788 export tests pin (test builds only):
/// what the wave collect does, independent of timing.
#[cfg(test)]
#[derive(Debug, Default, Clone)]
pub(super) struct ExportWorkTally {
    /// Rows the wave reads delivered, per level index, summed over every
    /// wave of the level (#740). A level whose band is read once has exactly
    /// its band's row count here; each wave that re-reads row groups another
    /// wave already read adds them again.
    pub(super) band_rows_read: BTreeMap<usize, u64>,
    /// Rows whose per-row collect work (geometry decode, property
    /// materialization and member routing in [`finish_group`]) ran
    /// on the wave's consumer thread, outside the Rayon pool, so that no
    /// other core could share it (#740).
    pub(super) serial_collect_rows: u64,
    /// Bytes each multi-wave level's one-level member store spilled (#740).
    pub(super) level_spill_bytes: BTreeMap<usize, u64>,
    /// Read batches [`finish_group`] took, and the calls (each a
    /// set of pool joins) it took them in (#817).
    pub(super) collect_batches: u64,
    pub(super) collect_groups: u64,
    /// Band batches read on the thread that collects them, which then
    /// waits on the read (#817).
    pub(super) band_reads_on_consumer: u64,
    /// Groups clipped while an earlier group still waited to finish (#817).
    pub(super) collect_overlaps: u64,
    /// The largest scale a collect group was gathered at, and the most
    /// Arrow and clipped-member bytes one finished group held (#876).
    /// Member bytes are measured under `auto` only, so they read 0
    /// under `speed` and `bounded`.
    pub(super) collect_peak_scale: usize,
    pub(super) collect_peak_arrow: u64,
    pub(super) collect_peak_members: u64,
    /// Waves of multi-wave levels a level group collected and encoded in
    /// its pipeline, not the serial wave loop (#817).
    pub(super) group_waves: u64,
    /// [`Pass2Knobs::hold_for_fill`].
    pub(super) hold_for_fill: bool,
    /// Level indices whose one-level store has started to fill.
    pub(super) fills_started: std::collections::BTreeSet<usize>,
    /// Held last waves that saw the next level's store start to fill before
    /// they encoded.
    pub(super) fills_beside_encode: u64,
    /// Per one-level store fill: the members in flight and the units of the
    /// wave grant sized for them.
    pub(super) fill_grants: Vec<(usize, usize)>,
    /// Per wave a level group collected: the bytes the gate charged it and
    /// the bytes its members hold.
    pub(super) wave_charges: Vec<(u64, u64)>,
    /// [`Pass2Knobs::stall_first_wave`].
    pub(super) stall_first_wave: bool,
    /// The most encoded waves a level group held unwritten at once.
    pub(super) peak_queued_waves: usize,
}

pub(super) struct LevelCtx<'a> {
    pub(super) reader: &'a OverviewFile,
    /// How the band is read: [`read_band`].
    pub(super) band: BandRead<'a>,
    pub(super) level_idx: usize,
    pub(super) plane: FilePlane,
    pub(super) zoom: u8,
    pub(super) opts: &'a ExportOptions,
    pub(super) gzip_cache: &'a Arc<TileGzipCache>,
    /// MVT key per schema column (#359); identity unless the file records a
    /// reserved-column rename whose source name is free again.
    pub(super) published: &'a PublishedNames,
    /// The resolved `--feature-id` column (#443), if any.
    pub(super) feature_id: Option<&'a ResolvedFeatureId>,
    /// Profiling stage timers (#535); diagnostics only.
    pub(super) timers: &'a ExportTimers,
    /// The #750 coverage fill, when asked for.
    pub(super) fills: Option<&'a coverage_fill::FillMap>,
    /// #803: the only tiles to clip into. A partition's key range can span
    /// a stopped tile, whose members must not be drawn again. `None` draws
    /// every tile in the range, which then holds only planned tiles.
    pub(super) tiles: Option<&'a BTreeMap<u64, usize>>,
    /// #802: the finest level's junction pins ([`finest_level_pins`]).
    pub(super) pins: Option<&'a JunctionNodes>,
    /// #768: the valve floors, with `--valve-scope smooth|zoom`.
    pub(super) floors: Option<&'a valve_predict::ValveFloors>,
    /// The export's test-only work counts (#788).
    #[cfg(test)]
    pub(super) work: &'a Mutex<ExportWorkTally>,
}

/// One level's precomputed pass-2 plan: its Web Mercator zoom, its planned
/// partitions, and its resolved wave width. Computed once before pass 2 so the
/// member-store fills (#235) and the drain loop agree exactly on
/// partition boundaries and wave chunking.
pub(super) struct LevelPlan {
    pub(super) zoom: u8,
    pub(super) partitions: Vec<Partition>,
    /// Where each wave starts in `partitions`, ascending from 0 (#876): a
    /// wave holds the partitions up to the next start. Empty for an empty
    /// level. Waves are uneven when a dense partition narrows its own.
    pub(super) wave_starts: Vec<usize>,
    /// The member cap, not the ceiling, closed at least one wave: the #311
    /// density guard changed this level's waves.
    pub(super) narrowed: bool,
}

impl LevelPlan {
    /// `partitions` cut into waves of at most `ceiling` partitions and
    /// `member_cap` members ([`cut_waves`]).
    pub(super) fn cut(
        zoom: u8,
        partitions: Vec<Partition>,
        ceiling: usize,
        member_cap: usize,
    ) -> Self {
        let (wave_starts, narrowed) = cut_waves(&partitions, ceiling, member_cap);
        Self {
            zoom,
            partitions,
            wave_starts,
            narrowed,
        }
    }

    /// Wave `w`'s index range in `partitions`; empty past the last wave.
    pub(super) fn wave_range(&self, w: usize) -> std::ops::Range<usize> {
        let Some(&start) = self.wave_starts.get(w) else {
            return 0..0;
        };
        start
            ..self
                .wave_starts
                .get(w + 1)
                .copied()
                .unwrap_or(self.partitions.len())
    }

    /// Each wave's index range in `partitions`, in order.
    pub(super) fn wave_ranges(&self) -> impl Iterator<Item = std::ops::Range<usize>> + '_ {
        (0..self.wave_count()).map(|w| self.wave_range(w))
    }

    /// Wave `w`, in constant time; empty past the last wave (an empty
    /// level's one synthetic wave).
    pub(super) fn wave(&self, w: usize) -> &[Partition] {
        &self.partitions[self.wave_range(w)]
    }

    /// The level's waves, in partition (and so tile) order.
    pub(super) fn waves(&self) -> impl Iterator<Item = &[Partition]> + '_ {
        self.wave_ranges().map(|r| &self.partitions[r])
    }

    pub(super) fn wave_count(&self) -> usize {
        self.wave_starts.len()
    }

    /// The wave that holds partition `pidx`.
    pub(super) fn wave_of(&self, pidx: usize) -> usize {
        self.wave_starts
            .partition_point(|&s| s <= pidx)
            .saturating_sub(1)
    }

    /// The most partitions any one wave holds; 0 for an empty level.
    pub(super) fn widest_wave(&self) -> usize {
        self.waves().map(<[Partition]>::len).max().unwrap_or(0)
    }
}

/// Wave starts for `partitions` in order (#876): a new wave starts when the
/// current one holds `ceiling` partitions or the next partition would take
/// it past `member_cap` members. A partition over the cap alone is a wave of
/// its own. Order is unchanged, so every cut gives the same archive. Also
/// returns whether the cap, not the ceiling, closed any wave.
pub(super) fn cut_waves(
    partitions: &[Partition],
    ceiling: usize,
    member_cap: usize,
) -> (Vec<usize>, bool) {
    let ceiling = ceiling.max(1);
    let mut starts = Vec::new();
    let mut narrowed = false;
    let (mut len, mut members) = (0usize, 0usize);
    for (i, p) in partitions.iter().enumerate() {
        let full = len == ceiling;
        if starts.is_empty() || full || members.saturating_add(p.members) > member_cap {
            narrowed |= !starts.is_empty() && !full;
            starts.push(i);
            (len, members) = (0, 0);
        }
        len += 1;
        members = members.saturating_add(p.members);
    }
    (starts, narrowed)
}

// ============================================================================
// Pass-2 member store (issues #235, #740)
// ============================================================================
//
// A level of several waves, and the coarse levels together, are read once: that
// read clips every feature at each level's zoom and buffers the clipped members
// in a per-(level, wave) [`MemberStore`] until the drain loop encodes them in
// level/partition/tile order.
//
// **Byte identity.** A tile member's clipped geometry is key-window
// independent (pinned by `recursive_split_is_partition_range_invariant`), so
// clipping once over the full key range and routing by key yields the same
// members the per-wave range-restricted clips produced. Within-tile order is
// carried by `seq`, the input row, and
// the encode sorts by the unique `(key, seq)` before grouping, so buffer
// and spill order are irrelevant. The drain replays the identical ascending
// (level, partition, tile) write order.
//
// **Memory.** The store's RAM footprint follows the converter's pass-2 sink
// policy for the run's profile (#788): `speed` RAM,
// `bounded` spill, `auto` keeps small buffered sets in RAM and spills large
// ones' member records to one temp file. Under spill backing the in-RAM buckets are
// bounded by [`MEMBER_STORE_RAM_BUDGET`] during the fill (largest buckets are
// flushed first, in whole segments, so spill I/O stays chunky and sequential),
// and every bucket is flushed at fill end. The drain then holds only one
// wave's members at a time — the same `O(one wave of partitions)` ceiling as
// the per-wave read.

/// In-RAM ceiling (estimated bytes) for the member store's not-yet-flushed
/// buckets under spill backing. Crossing it flushes the largest buckets down
/// to half the ceiling; the fill's buffered transient is therefore bounded
/// regardless of input size, while flushes stay large enough to keep the spill
/// file's segments chunky.
pub(super) const MEMBER_STORE_RAM_BUDGET: usize = 128 * 1024 * 1024;

/// Whole spill segments per bucket the member store's fill buffer holds
/// once its members are measured: two, so flushing the largest bucket down
/// to half the buffer writes at least about one full segment.
pub(super) const STORE_BUFFER_SEGMENTS: usize = 2;

/// How a [`MemberStore`] holds its members: in RAM, or spilled with a fill
/// buffer of at most `ram_budget` bytes of not-yet-flushed buckets, plus up
/// to `resident` bytes that stay in RAM after the fill instead of spilling.
#[derive(Debug, Clone, Copy)]
pub(super) struct StoreBacking {
    pub(super) backing: SinkBacking,
    pub(super) ram_budget: usize,
    pub(super) resident: usize,
}

/// How a level of several waves reads its rows (#740): once, into a one-level [`MemberStore`].
#[derive(Debug, Clone, Copy)]
pub(super) struct LevelRead {
    /// A backing the caller forced (tests), or `None` for the budget's
    /// choice ([`level_read_backing`]).
    pub(super) forced: Option<SinkBacking>,
    /// The fill buffer of a spilling store: the run's store grant.
    pub(super) ram_budget: usize,
    /// What one member costs, when known.
    pub(super) member: Option<MemberPrice>,
    /// Members in tiles that may encode at once, at any level: the levels
    /// before this one may still encode while it fills ([`encoding_members`]).
    pub(super) encoding: usize,
    /// The run's memory profile: `bounded` grants the wave only and
    /// spills the level, `speed` keeps the whole level in RAM, `auto` keeps
    /// what the budget affords.
    pub(super) profile: MemoryProfile,
}

/// A multi-wave level's store backing (#740): what `budget` affords beside the
/// drain's widest wave stays in RAM, nothing under `bounded`, and the rest
/// spills. Returns the grants the level holds until its last wave is written.
pub(super) fn level_read_backing(
    read: LevelRead,
    plan: &LevelPlan,
    budget: &mut MemoryBudget,
    wave_floor: usize,
) -> (StoreBacking, Vec<Grant>) {
    let spill = StoreBacking {
        backing: SinkBacking::Spill,
        ram_budget: read.ram_budget,
        resident: 0,
    };
    if let Some(backing) = read.forced {
        return (StoreBacking { backing, ..spill }, Vec::new());
    }
    let (Some(member), Some(_)) = (read.member, budget.limit) else {
        return (spill, Vec::new());
    };
    let per_member = member.held;
    let price = Price::new(per_member, PriceBasis::Footer);
    let members = |ps: &[Partition]| ps.iter().map(|p| p.members).sum::<usize>();
    let level_members = members(&plan.partitions);
    let wave_members = plan.waves().map(members).max().unwrap_or(0).max(wave_floor);
    // The wave the drain holds while it encodes, which the wave width was
    // sized to fit; the level's members share what is left.
    let wave = budget.fit(
        read.profile,
        MemoryPhase::ExportCollect,
        Price::new(member.mean(wave_members, read.encoding), PriceBasis::Footer),
        wave_members,
        wave_members,
    );
    let affordable = budget.affordable(read.profile, MemoryPhase::ExportCollect, price);
    let level = budget.fit(
        read.profile,
        MemoryPhase::ExportCollect,
        price,
        level_members,
        0,
    );
    let room = (affordable as u64).saturating_mul(per_member);
    let affordable = if affordable == usize::MAX {
        "unlimited".to_string()
    } else {
        format!("{} MiB", room >> 20)
    };
    log::debug!(target: LOG_TARGET,
        "[profile]     z{} level store grants: wave {} MiB ({wave_members} members), \
         level {} of {} MiB wanted ({level_members} members at {per_member} B), \
         {affordable} was affordable",
        plan.zoom,
        wave.bytes() >> 20,
        level.bytes() >> 20,
        (level_members as u64).saturating_mul(per_member) >> 20,
    );
    // Members can weigh more than their price, so a level that fits is still held to `room`.
    let resident = if level.units >= level_members {
        room
    } else {
        level.bytes()
    };
    let backing = StoreBacking {
        backing: if read.profile == MemoryProfile::Speed {
            SinkBacking::Ram
        } else {
            SinkBacking::Spill
        },
        resident: usize::try_from(resident).unwrap_or(usize::MAX),
        ..spill
    };
    (backing, vec![wave, level])
}

/// Bounded-channel depth between the band reader thread and the clip/route
/// consumer of the coarse levels' shared fill — the read/compute overlap and
/// backpressure knob.
pub(super) const SINGLE_READ_IN_FLIGHT: usize = 4;

/// Bounded-channel depth between the reader thread and the consumer of one
/// wave ([`process_wave`], #535) and of the bbox
/// scan ([`scan_all_levels`]).
///
/// Deliberately shallower than [`SINGLE_READ_IN_FLIGHT`]. The wave path also
/// holds a whole wave's members in RAM, and the scan runs before any wave
/// preflight, so in-flight batches on either land outside what the wave-width
/// preflight ([`memory_safe_wave_members`]) budgets. Two is all the overlap
/// needs — one batch being consumed while the next is read.
///
/// The live Arrow batches per pipe are bounded by **depth + 2**, not depth:
/// `depth` queued in the channel, one the producer has finished decoding and
/// is blocked sending, and one the consumer is working on — so up to four
/// `EXPORT_BATCH_SIZE` batches here. For a wave that is noise next to its own
/// member buffer and is not folded into the preflight estimate; the scan
/// additionally projects its read to the geometry column
/// ([`read_in_order_capped`] with a projection), so its batches carry no
/// property columns.
pub(super) const WAVE_READ_IN_FLIGHT: usize = 2;

pub(super) fn put_u32(buf: &mut Vec<u8>, v: u32) {
    buf.extend_from_slice(&v.to_le_bytes());
}

pub(super) fn put_u64(buf: &mut Vec<u8>, v: u64) {
    buf.extend_from_slice(&v.to_le_bytes());
}

/// The "spill decode failed" error: the temp file is written and read by this
/// process only, so any mismatch is a bug (or disk corruption), never user
/// input.
pub(super) fn spill_corrupt() -> ExportError {
    ExportError::Io(std::io::Error::new(
        std::io::ErrorKind::InvalidData,
        "member spill decode: truncated or corrupt record",
    ))
}

/// Bounds-checked reader over one spill segment's bytes.
pub(super) struct SpillCursor<'a> {
    pub(super) buf: &'a [u8],
    pub(super) pos: usize,
}

impl<'a> SpillCursor<'a> {
    pub(super) fn new(buf: &'a [u8]) -> Self {
        SpillCursor { buf, pos: 0 }
    }

    pub(super) fn is_empty(&self) -> bool {
        self.pos == self.buf.len()
    }

    pub(super) fn take(&mut self, n: usize) -> Result<&'a [u8], ExportError> {
        let end = self.pos.checked_add(n).filter(|&e| e <= self.buf.len());
        let Some(end) = end else {
            return Err(spill_corrupt());
        };
        let out = &self.buf[self.pos..end];
        self.pos = end;
        Ok(out)
    }

    /// `count` items of at least `min_item` bytes each, as an allocation
    /// size: never more than the bytes left could hold, so a corrupt count
    /// cannot ask for more memory than the segment is long.
    pub(super) fn bounded(&self, count: u64, min_item: usize) -> usize {
        let room = (self.buf.len() - self.pos) / min_item;
        usize::try_from(count).map_or(room, |c| c.min(room))
    }

    pub(super) fn u8(&mut self) -> Result<u8, ExportError> {
        Ok(self.take(1)?[0])
    }

    pub(super) fn u32(&mut self) -> Result<u32, ExportError> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into().unwrap()))
    }

    pub(super) fn u64(&mut self) -> Result<u64, ExportError> {
        Ok(u64::from_le_bytes(self.take(8)?.try_into().unwrap()))
    }
}

/// Schema tables retained beside the process-private spill. No names or
/// values are reconstructed per member when a segment is reloaded.
#[derive(Default)]
pub(super) struct SpillNames {
    pub(super) tables: Vec<PropertyNames>,
}

impl SpillNames {
    /// Keeps the caller's own handle, so [`Self::id`] hits on pointer
    /// identity before it falls back to comparing names.
    pub(super) fn register(&mut self, table: &PropertyNames) {
        if !self
            .tables
            .iter()
            .any(|t| Arc::ptr_eq(t, table) || t == table)
        {
            self.tables.push(table.clone());
        }
    }

    pub(super) fn id(&self, table: &PropertyNames) -> u32 {
        self.tables
            .iter()
            .position(|t| Arc::ptr_eq(t, table) || t == table)
            .expect("registered spill schema") as u32
    }
}

pub(super) fn decode_segment(buf: &[u8], names: &SpillNames) -> Result<Vec<Run>, ExportError> {
    let mut cur = SpillCursor::new(buf);
    let n = cur.u64()?;
    // A run is never smaller than its fixed header, so a count the buffer
    // cannot hold is corrupt; never trust it for an allocation.
    let mut runs = Vec::with_capacity(cur.bounded(n, RUN_WIRE_MIN));
    for _ in 0..n {
        runs.push(Run::read(&mut cur, names)?);
    }
    if !cur.is_empty() {
        return Err(spill_corrupt());
    }
    Ok(runs)
}

/// The single spill file behind a [`MemberStore`]: bucket flushes append
/// length-indexed segments; `segments[level][wave]` records each segment in
/// append order.
pub(super) struct MemberSpill {
    pub(super) names: SpillNames,
    pub(super) writer: BufWriter<File>,
    pub(super) read: File,
    /// Keeps the anonymous temp file alive (unlinked on drop).
    pub(super) temp: NamedTempFile,
    pub(super) offset: u64,
    pub(super) segments: Vec<Vec<Vec<SpillSegment>>>,
}

impl MemberSpill {
    /// An empty file with room for the segments of each of `buckets`.
    fn open(buckets: &[Vec<Vec<Run>>], spill_dir: Option<&Path>) -> Result<Self, ExportError> {
        let temp = spill_temp_file(spill_dir)?;
        Ok(MemberSpill {
            names: SpillNames::default(),
            writer: BufWriter::new(temp.reopen()?),
            read: temp.reopen()?,
            temp,
            offset: 0,
            segments: buckets.iter().map(|w| vec![Vec::new(); w.len()]).collect(),
        })
    }

    fn write_error(&self, e: std::io::Error) -> std::io::Error {
        let dir = self.temp.path().parent().unwrap_or(Path::new("."));
        let what = format!("cannot write a spill file in {}: {e}", dir.display());
        std::io::Error::new(e.kind(), what)
    }
}

/// One spill segment: runs at `(offset, len)` in the file.
#[derive(Clone, Copy)]
pub(super) struct SpillSegment {
    pub(super) offset: u64,
    pub(super) len: u64,
}

/// Members a spill segment closes at. A flush encodes, and `take_wave` decodes, its
/// segments in parallel (#740), so a bucket is cut into many: under spill a
/// multi-wave level's whole band passes through here, and serially the
/// encode and decode were 37 core-seconds on the consumer thread of an NZ
/// parcels export.
pub(super) const SPILL_SEGMENT_MEMBERS: usize = 4096;

/// Raw segment bytes [`MemberStore::take_wave`] reads ahead of its parallel
/// decode: a bound on the read buffer next to the wave's decoded members.
pub(super) const SPILL_READ_GROUP_BYTES: u64 = 32 * 1024 * 1024;

/// Per-(level, wave) buffered tile members, with RAM or spill backing. See the section comment above for
/// the ordering and memory arguments.
pub(super) struct MemberStore {
    /// `[level][wave]` in-RAM buckets of members.
    pub(super) buckets: Vec<Vec<Vec<Run>>>,
    /// Estimated bytes held by each in-RAM bucket.
    pub(super) bucket_bytes: Vec<Vec<usize>>,
    /// Total estimated bytes across all in-RAM buckets.
    pub(super) buffered_bytes: usize,
    /// Whether buckets past the ceiling below spill.
    pub(super) spills: bool,
    /// The spill file and its place, opened by the first flush.
    pub(super) spill: Option<MemberSpill>,
    pub(super) spill_dir: Option<PathBuf>,
    /// The in-RAM ceiling for not-yet-flushed buckets under spill backing.
    /// It starts at the run's [`MemoryPhase::ExportCollect`] grant (a model
    /// price, [`MEMBER_STORE_RAM_BUDGET`]) and, once the first
    /// [`SPILL_SEGMENT_MEMBERS`] members are measured, narrows to
    /// [`STORE_BUFFER_SEGMENTS`] segments per bucket at their measured mean
    /// size: enough for every flush to write whole segments.
    pub(super) buffer: usize,
    /// Bytes of buckets the fill leaves in RAM instead of spilling them
    /// (#740): a multi-wave level's grant beyond the fill buffer. Zero for
    /// the export-wide store, whose drain holds one wave at a time.
    pub(super) resident: usize,
    /// Members pushed so far and their estimated bytes: the measurement
    /// [`Self::buffer`] is priced from.
    pub(super) pushed_members: usize,
    pub(super) pushed_bytes: usize,
    /// `[level][wave]` buckets in all.
    pub(super) bucket_count: usize,
    /// Profiling only (#535): cumulative time spent in [`Self::flush_bucket`]
    /// (serialize + write of spill segments). Read by the fill to charge it
    /// to `spill_write` rather than to the routing that triggered it.
    pub(super) flush_time: Duration,
}

impl MemberStore {
    /// `spill_dir` places the spill file (#427); `None` is the process temp
    /// dir.
    pub(super) fn new(
        plans: &[LevelPlan],
        backing: SinkBacking,
        ram_budget: usize,
        spill_dir: Option<&Path>,
    ) -> Self {
        let shape: Vec<usize> = plans.iter().map(LevelPlan::wave_count).collect();
        let buckets = shape
            .iter()
            .map(|&w| (0..w).map(|_| Vec::new()).collect())
            .collect();
        let bucket_bytes = shape.iter().map(|&w| vec![0usize; w]).collect();
        let bucket_count = shape.iter().sum();
        MemberStore {
            buckets,
            bucket_bytes,
            buffered_bytes: 0,
            spills: matches!(backing, SinkBacking::Spill),
            spill: None,
            spill_dir: spill_dir.map(Path::to_path_buf),
            buffer: ram_budget,
            resident: 0,
            pushed_members: 0,
            pushed_bytes: 0,
            bucket_count,
            flush_time: Duration::ZERO,
        }
    }

    /// Whether the store was filled for `level`.
    pub(super) fn holds(&self, level: usize) -> bool {
        level < self.buckets.len()
    }

    /// The fill's in-RAM ceiling: the buffer plus the resident grant.
    pub(super) fn ram_budget(&self) -> usize {
        self.buffer.saturating_add(self.resident)
    }

    /// Bytes written to the spill file so far.
    pub(super) fn spilled_bytes(&self) -> u64 {
        self.spill.as_ref().map_or(0, |s| s.offset)
    }

    /// #810: bytes of `level`'s members still on disk (all of them before
    /// its first wave is taken).
    pub(super) fn level_spilled_bytes(&self, level: usize) -> u64 {
        self.spill.as_ref().map_or(0, |s| {
            s.segments[level].iter().flatten().map(|seg| seg.len).sum()
        })
    }

    pub(super) fn push(&mut self, level: usize, wave: usize, run: Run) -> Result<(), ExportError> {
        let (est, members) = (run.price, run.len());
        self.buckets[level][wave].push(run);
        self.bucket_bytes[level][wave] += est;
        self.buffered_bytes += est;
        let unmeasured = self.pushed_members < SPILL_SEGMENT_MEMBERS;
        self.pushed_members += members;
        self.pushed_bytes += est;
        if unmeasured && self.pushed_members >= SPILL_SEGMENT_MEMBERS {
            // A measured price: the members this store already holds.
            let per_member = self.pushed_bytes / self.pushed_members;
            let need = self
                .bucket_count
                .saturating_mul(STORE_BUFFER_SEGMENTS * SPILL_SEGMENT_MEMBERS)
                .saturating_mul(per_member);
            self.buffer = self.buffer.min(need);
        }
        if self.spills && self.buffered_bytes > self.ram_budget() {
            // Flush half of the fill buffer at a time, so a store with a
            // resident grant spills only what does not fit.
            self.flush_largest_until(self.ram_budget() - self.buffer / 2)?;
        }
        Ok(())
    }

    /// Flush the largest in-RAM buckets (whole segments — chunky, sequential
    /// spill writes) until the buffered estimate drops to `floor`.
    pub(super) fn flush_largest_until(&mut self, floor: usize) -> Result<(), ExportError> {
        while self.buffered_bytes > floor {
            let mut best = (0usize, 0usize, 0usize);
            for (li, level) in self.bucket_bytes.iter().enumerate() {
                for (wi, &b) in level.iter().enumerate() {
                    if b > best.2 {
                        best = (li, wi, b);
                    }
                }
            }
            if best.2 == 0 {
                break;
            }
            self.flush_bucket(best.0, best.1)?;
        }
        Ok(())
    }

    /// Serialize one bucket's members as a single appended spill segment and
    /// clear the bucket.
    pub(super) fn flush_bucket(&mut self, level: usize, wave: usize) -> Result<(), ExportError> {
        use std::io::Write;
        let runs = std::mem::take(&mut self.buckets[level][wave]);
        let bytes = std::mem::take(&mut self.bucket_bytes[level][wave]);
        self.buffered_bytes -= bytes;
        if runs.is_empty() {
            return Ok(());
        }
        let t_flush = Instant::now();
        let spill = match &mut self.spill {
            Some(spill) => spill,
            none => none.insert(MemberSpill::open(&self.buckets, self.spill_dir.as_deref())?),
        };
        for run in &runs {
            spill.names.register(&run.names);
        }
        // A few segments per pool thread at a time, at most 16, so the
        // encoded bytes held before their write stay a small, bounded
        // transient next to the bucket (dhat: encoding a whole bucket into
        // one buffer was half of a Moldova export's peak live heap).
        let group = rayon::current_num_threads().clamp(1, 16);
        let mut runs = runs.into_iter();
        while runs.len() > 0 {
            let segment = |_| {
                let (mut chunk, mut members) = (Vec::new(), 0);
                while members < SPILL_SEGMENT_MEMBERS {
                    let Some(run) = runs.next() else { break };
                    members += run.len();
                    chunk.push(run);
                }
                chunk
            };
            let chunks: Vec<Vec<Run>> = (0..group)
                .map(segment)
                .take_while(|chunk| !chunk.is_empty())
                .collect();
            // #922: each chunk's members are freed where it is encoded.
            let encoded = crate::owner_map::owner_map_into(chunks, |chunk| {
                let mut buf =
                    Vec::with_capacity(8 + chunk.iter().map(Run::wire_len).sum::<usize>());
                put_u64(&mut buf, chunk.len() as u64);
                for run in &chunk {
                    run.write(&mut buf, &spill.names);
                }
                buf
            });
            for buf in encoded {
                (spill.writer.write_all(&buf)).map_err(|e| spill.write_error(e))?;
                spill.segments[level][wave].push(SpillSegment {
                    offset: spill.offset,
                    len: buf.len() as u64,
                });
                spill.offset += buf.len() as u64;
            }
        }
        self.flush_time += t_flush.elapsed();
        Ok(())
    }

    /// The mean packed bytes of the members pushed so far.
    pub(super) fn mean_member_bytes(&self) -> Option<u64> {
        self.pushed_bytes
            .checked_div(self.pushed_members)
            .map(|b| b as u64)
    }

    /// Finish the fill phase. Under spill backing the buckets above the
    /// store's resident grant are flushed, the largest first, and with no
    /// grant every bucket is (the store was chosen *because* the buffered
    /// set is large; the tail is negligible and this keeps the drain's RAM
    /// at one wave). The writer is then flushed so `take_wave` reads observe
    /// every segment.
    pub(super) fn finish_fill(&mut self) -> Result<(), ExportError> {
        use std::io::Write;
        if self.spills {
            if self.resident > 0 {
                self.flush_largest_until(self.resident)?;
            } else {
                for li in 0..self.buckets.len() {
                    for wi in 0..self.buckets[li].len() {
                        self.flush_bucket(li, wi)?;
                    }
                }
            }
            let t_flush = Instant::now();
            if let Some(spill) = &mut self.spill {
                spill.writer.flush().map_err(|e| spill.write_error(e))?;
            }
            self.flush_time += t_flush.elapsed();
        }
        Ok(())
    }

    /// Take one wave's members out of the store: spill segments (in append
    /// order) followed by any in-RAM remainder. Member order is irrelevant to
    /// the output: the encode sorts by the unique `(key, seq)`.
    ///
    /// Segments are read in groups of about [`SPILL_READ_GROUP_BYTES`] and
    /// each group's segments decoded in parallel (#740).
    pub(super) fn take_wave(&mut self, level: usize, wave: usize) -> Result<Vec<Run>, ExportError> {
        use std::io::{Read, Seek, SeekFrom};
        let mut out = Vec::new();
        if let Some(spill) = self.spill.as_mut() {
            let segments = std::mem::take(&mut spill.segments[level][wave]);
            let mut rest = segments.as_slice();
            while !rest.is_empty() {
                let mut group_bytes = 0u64;
                let take = rest
                    .iter()
                    .take_while(|s| {
                        let first = group_bytes == 0;
                        group_bytes += s.len;
                        first || group_bytes <= SPILL_READ_GROUP_BYTES
                    })
                    .count();
                let (group, tail) = rest.split_at(take);
                rest = tail;
                let mut bufs = Vec::with_capacity(group.len());
                for seg in group {
                    spill.read.seek(SeekFrom::Start(seg.offset))?;
                    let mut buf = vec![0u8; seg.len as usize];
                    spill.read.read_exact(&mut buf)?;
                    bufs.push(buf);
                }
                let decoded: Vec<Vec<Run>> = bufs
                    .into_par_iter()
                    .map(|buf| decode_segment(&buf, &spill.names))
                    .collect::<Result<_, _>>()?;
                for mut runs in decoded {
                    out.append(&mut runs);
                }
            }
        }
        let bytes = std::mem::take(&mut self.bucket_bytes[level][wave]);
        self.buffered_bytes -= bytes;
        out.append(&mut std::mem::take(&mut self.buckets[level][wave]));
        Ok(out)
    }
}

/// A feature's MVT properties, shared across its tile members.
///
/// One byte buffer per row, with names shared through a schema table.
/// The encoder borrows strings directly from this buffer.
pub(super) type PropertyNames = Arc<[Arc<str>]>;
pub(super) type SharedProps = packed_props::PackedProps;

/// Pass-2 drain for one wave from a store: take the wave's
/// buffered members, bucket them per partition (exactly as
/// [`finish_group`] routes), and encode each partition as
/// [`process_wave`] would — same parallel section, same ascending output
/// order.
pub(super) fn encode_wave_from_store(
    store: &mut MemberStore,
    store_level: usize,
    ctx: &LevelCtx<'_>,
    wave_idx: usize,
    wave: &[Partition],
    diagnostics: &crate::diagnostics::Diagnostics,
) -> Result<Vec<Vec<EncodedTile>>, ExportError> {
    let runs = ExportTimers::time(&ctx.timers.spill_read, || {
        store.take_wave(store_level, wave_idx)
    })?;
    encode_buckets(
        ctx.gzip_cache,
        bucket_runs(runs, wave)?,
        ctx.zoom,
        &TileEncoding::single(ctx.opts).with_floors(ctx.floors),
        ctx.fills,
        ctx.timers,
        diagnostics,
    )
}

/// Route a wave's runs, each of one partition, to their partitions, as
/// [`finish_group`] routes members.
pub(super) fn bucket_runs(
    runs: Vec<Run>,
    wave: &[Partition],
) -> Result<Vec<Vec<Run>>, ExportError> {
    let mut buckets: Vec<Vec<Run>> = wave.iter().map(|_| Vec::new()).collect();
    for run in runs {
        let Some(key) = run.keys().next() else {
            continue;
        };
        let partition = route_partition(wave, key)?;
        let of = &wave[partition];
        // Only a spill read can spoil a key.
        if (run.keys()).any(|key| !(of.key_lo..=of.key_hi).contains(&key)) {
            return Err(spill_corrupt());
        }
        buckets[partition].push(run);
    }
    Ok(buckets)
}

/// Encode a wave's partition buckets in parallel. The tiles come back in
/// ascending partition order.
pub(super) fn encode_buckets(
    gzip_cache: &Arc<TileGzipCache>,
    buckets: Vec<Vec<Run>>,
    zoom: u8,
    opts: &TileEncoding<'_>,
    fills: Option<&coverage_fill::FillMap>,
    timers: &ExportTimers,
    diagnostics: &crate::diagnostics::Diagnostics,
) -> Result<Vec<Vec<EncodedTile>>, ExportError> {
    encode_buckets_each(
        gzip_cache,
        buckets,
        zoom,
        opts,
        fills,
        (timers, diagnostics),
        |_, _, tiles| tiles,
    )
    .into_iter()
    .collect()
}

/// [`encode_buckets`], handing each partition's index, member count and tiles
/// to `done` on the thread that encoded it, as soon as it did.
pub(super) fn encode_buckets_each<R: Send>(
    gzip_cache: &Arc<TileGzipCache>,
    buckets: Vec<Vec<Run>>,
    zoom: u8,
    opts: &TileEncoding<'_>,
    fills: Option<&coverage_fill::FillMap>,
    (timers, diagnostics): (&ExportTimers, &crate::diagnostics::Diagnostics),
    done: impl Fn(usize, usize, Result<Vec<EncodedTile>, ExportError>) -> R + Sync,
) -> Vec<R> {
    let buckets = buckets.into_iter().enumerate().collect();
    crate::tile_trace::wait("encode_buckets", |site| {
        crate::owner_map::stealing_map(buckets, |(part, runs): (usize, Vec<Run>)| {
            let n = runs.iter().map(Run::len).sum();
            let tiles = site.part(part, || {
                encode_layer_members(gzip_cache, runs, zoom, opts, fills, timers, diagnostics)
            });
            done(part, n, tiles)
        })
    })
}

/// Where a store holds its members until their tiles are built.
#[derive(Clone, Copy, Debug)]
pub(super) enum SinkBacking {
    Ram,
    /// A temporary file.
    Spill,
}

/// A spill file under `spill_dir`, or the process temp dir when none is
/// given (#427). Named so a leftover from a killed run is recognizable.
pub(super) fn spill_temp_file(
    spill_dir: Option<&Path>,
) -> std::io::Result<tempfile::NamedTempFile> {
    let dir = spill_dir.map_or_else(std::env::temp_dir, Path::to_path_buf);
    tempfile::Builder::new()
        .prefix("tylertoo-spill-")
        .suffix(".arrow")
        .tempfile_in(&dir)
        .map_err(|e| {
            std::io::Error::new(
                e.kind(),
                format!("cannot create a spill file in {}: {e}", dir.display()),
            )
        })
}
