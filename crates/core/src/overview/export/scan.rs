use super::*;

/// Scan **every** level in a single streaming read of the file (issue #233).
///
/// Each level's rows are read once ([`send_bands`]) and sized at its zoom. A
/// level's bounds union is component-wise `min`/`max` and its per-tile
/// counts are integer sums, both independent of the order the rows come in.
/// Peak memory is what [`scan_holds`] grants and the readers' queues, plus the
/// per-level `O(#tiles)` count maps.
///
/// PERF (#730): a feature's box is walked from its packed bytes
/// ([`file::packed_boxes`]), without unpacking the geometry.
///
/// DIVERGENCE FROM TIPPECANOE: the box is over every vertex, where a clip
/// follows a polygon's shell. The two differ only for an invalid polygon with
/// a hole outside its shell: the scan then counts the feature in a few tiles
/// it emits nothing to, and the archive's advertised bounds can grow to
/// include the hole. The counts still cover every key the clip emits.
#[expect(
    clippy::too_many_arguments,
    reason = "#768: the valve predictor rides along like variable depth"
)]
pub(super) fn scan_all_levels(
    reader: &OverviewFile,
    mut band: BandRead<'_>,
    plane: FilePlane,
    opts: &ExportOptions,
    timers: &ExportTimers,
    mut vd: Option<&mut variable_depth::VdScan>,
    mut predict: Option<&mut valve_predict::Scan>,
    diagnostics: &crate::diagnostics::Diagnostics,
) -> Result<Vec<LevelScan>, ExportError> {
    let t_scan = Instant::now();
    let num_levels = reader.num_levels();
    let zooms: Vec<u8> = (0..num_levels)
        .map(|k| zoom_for_level(reader.meta(), k))
        .collect::<Result<_, _>>()?;
    let mut scans: Vec<LevelScan> = (0..num_levels)
        .map(|_| LevelScan {
            feature_count: 0,
            bounds: None,
            tile_counts: BTreeMap::new(),
        })
        .collect();

    // PERF (#535): same read/compute overlap as [`process_wave`] — the read
    // runs off the consumer's thread while the decode + sizing fans out
    // over the Rayon pool: reading and sizing alternately on one thread left
    // the pool parked for the whole read. The scan was 3.9 of the 16 s export
    // wall on a 3.07 M-feature z0–13 run. Every band goes down one channel in
    // band order, so variable depth folds
    // batches in the order the serial loop did; the `LevelScan`s are sums
    // and min/max, identical however the consumer groups the rows.
    //
    // The scan needs only each feature's box, so the read is projected to
    // `input_row` and the geometry.
    let geometry = Some(reader.geometry_name());
    let mut roots = vec![reader.geometry_index()];
    // #803: rule A′ also reads the cluster and release columns.
    for name in vd.as_deref().into_iter().flat_map(|vd| vd.columns()) {
        roots.push(variable_depth::column_index(reader.schema(), name)?);
    }
    roots.sort_unstable();
    roots.dedup();
    let scans_ref = &mut scans;
    let zooms_ref = &zooms;
    #[cfg(test)]
    let mut readers = 0;
    #[cfg(test)]
    let readers_ref = &mut readers;
    // #768 predict: the gap walk rides in the consumer, fed each batch's
    // row-aligned bboxes in order. Not on a thread of its own: its Rayon
    // work could then wait on the only pool worker, held by this scan.
    // PERF (#768): the predictor counts every tile's members already, so the
    // sizing below keeps only the bounds and takes its counts at the end.
    let count_tiles = predict.is_none();
    let predict_ref = &mut predict;
    // PERF (#817): each band is read by the ordered parallel reader, in
    // the same batches one reader makes; `bounded` keeps the one reader.
    // What sheds the predictor, and so the output, is not the batches in flight.
    let predictor_budget = band.budget;
    let (mut group, depth) = scan_holds(&mut band, &roots)?;
    scoped_pipe(
        depth,
        |tx: &Sender<(usize, RecordBatch)>| -> Result<(), ExportError> {
            send_bands(
                (reader, band),
                Some(&roots),
                ReadPass::Scan,
                |read| add_nanos(&timers.scan_read, read),
                tx,
                #[cfg(test)]
                readers_ref,
            )
        },
        |rx: Receiver<(usize, RecordBatch)>| -> Result<(), ExportError> {
            // PERF (#817, #922): a pool's worth of a band's batches is boxed
            // and sized at once: a fork-join a batch, from outside the pool,
            // was half of this thread's time and kept the scan to ten cores.
            // Counts, unions and feature counts are sums and min/max, and the
            // predictor's state follows the rows in order, so the scans are
            // identical however rows are grouped.
            // Reused, so that it is not zeroed and copied for every group.
            let mut boxes: Vec<Option<RowBox>> = Vec::new();
            let mut input: Vec<u64> = Vec::new();
            let mut size_group = |j: usize, group: Vec<RecordBatch>| {
                let Some(first) = group.first() else {
                    return Ok(None);
                };
                let geometry = batch_geometry_index(first, geometry)?;
                let packed: Vec<&dyn arrow_array::Array> =
                    group.iter().map(|b| b.column(geometry).as_ref()).collect();
                ExportTimers::time(&timers.scan_decode, || {
                    file::packed_boxes(&packed, (plane, zooms_ref[j]), &mut boxes)
                })?;
                if let Some(vd) = vd.as_deref_mut() {
                    let mut at = 0;
                    for (batch, packed) in group.iter().zip(&packed) {
                        let of_batch = &boxes[at..at + batch.num_rows()];
                        at += batch.num_rows();
                        ExportTimers::time(&timers.scan_size, || {
                            vd.fold(j, batch, of_batch, || file::packed_points(*packed), opts)
                        })?;
                    }
                }
                if let Some(p) = predict_ref.as_deref_mut() {
                    input.clear();
                    for batch in &group {
                        input.extend_from_slice(file::input_rows(batch));
                    }
                    p.batch(j, &boxes, &input, zooms_ref, opts);
                    shed_over_budget(p, (&predictor_budget, band.profile), opts, diagnostics);
                }
                #[cfg(test)]
                SCAN_SIZE_FLUSHES.with(|n| n.set(n.get() + 1));
                ExportTimers::time(&timers.scan_size, || {
                    let scan = &mut scans_ref[j];
                    scan.feature_count += boxes.len();
                    let (bounds, counts) = size_bboxes(&boxes, zooms_ref[j], opts, count_tiles);
                    if let Some(b) = bounds {
                        match &mut scan.bounds {
                            Some(acc) => acc.expand(&b),
                            None => scan.bounds = Some(b),
                        }
                    }
                    for (key, v) in counts {
                        *scan.tile_counts.entry(key).or_insert(0) += v;
                    }
                });
                Ok(None)
            };
            let mut group_band = 0;
            for (j, batch) in rx.iter() {
                if j != group_band {
                    group.flush(&mut |g| size_group(group_band, g))?;
                    group_band = j;
                }
                let bytes = batch.get_array_memory_size();
                group.push(batch, bytes, &mut |g| size_group(j, g))?;
            }
            group.flush(&mut |g| size_group(group_band, g))
        },
    )?;
    // The tile counts stay in the predictor until its floors are built
    // ([`scan_with_floors`]).
    if let Some(p) = predict {
        p.flush(zooms_ref, opts);
        shed_over_budget(p, (&predictor_budget, band.profile), opts, diagnostics);
    }
    #[cfg(test)]
    BAND_READ_WORKERS.with(|w| w.set(readers));
    for scan in &mut scans {
        scan.bounds = scan.bounds.as_ref().map(|b| plane.lnglat_bounds(b));
    }
    log::info!(target: LOG_TARGET,
        "[export] scan complete: {num_levels} levels, single read, {:.2}s",
        t_scan.elapsed().as_secs_f64()
    );
    Ok(scans)
}

/// Batches that wait for the scan's consumer under `auto` and `speed`.
const SCAN_QUEUE: usize = 4;

/// The group [`scan_all_levels`] sizes at once, and the batches that wait for
/// it. Both are charged to `band`'s budget, which its readers are then sized
/// by.
pub(super) fn scan_holds(
    band: &mut BandRead<'_>,
    roots: &[usize],
) -> Result<(CollectGroup, usize), ExportError> {
    let mut price = Price::model(1);
    for j in 0..band.file.num_levels() {
        let groups = band.file.row_groups(j, None);
        let tuning = band_tuning(*band, j, &groups, Some(roots), ReadPass::Scan)?;
        let of_level = super::super::read::read_batch_price(tuning);
        if of_level.bytes > price.bytes {
            price = of_level;
        }
    }
    let (profile, read) = (band.profile, MemoryPhase::Read);
    let (max_rows, queue) = match profile {
        MemoryProfile::Bounded => (1, WAVE_READ_IN_FLIGHT),
        MemoryProfile::Auto | MemoryProfile::Speed => (valve_predict::FLUSH_ROWS, SCAN_QUEUE),
    };
    let queue = (band.budget).fit(profile, read, price, queue, WAVE_READ_IN_FLIGHT);
    let limit = usize::try_from(tylertoo_io::decoded_batch_limit()).unwrap_or(usize::MAX);
    let bytes = (band.budget).fit(profile, read, Price::model(1), limit, 1);
    let group = CollectGroup {
        max_rows,
        max_bytes: bytes.units,
        share: None,
        ..CollectGroup::sized(profile, &band.budget)
    };
    Ok((group, queue.units))
}

/// Read-ahead per reader of [`send_bands`], in batches: the scan's
/// projected batches are small and its consumer keeps up, so the floor is
/// enough.
pub(super) const BAND_READ_AHEAD_BATCHES: usize = 4;

#[cfg(test)]
thread_local! {
    /// Most reader threads one band read of this thread's last scan used
    /// (test counter, #817, #833).
    pub(super) static BAND_READ_WORKERS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// Sizing passes this thread's scans ran, summed (test counter, #817).
    pub(super) static SCAN_SIZE_FLUSHES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// A bbox in the file's CRS as lon/lat [`TileBounds`], for the shard plan.
pub(crate) fn lnglat_bbox(
    x0: f64,
    y0: f64,
    x1: f64,
    y1: f64,
    crs: crate::overview::level::Crs,
) -> TileBounds {
    if matches!(crs, crate::overview::level::Crs::Epsg3857) {
        let (lng_min, lat_min) = webmerc_to_lnglat(x0, y0);
        let (lng_max, lat_max) = webmerc_to_lnglat(x1, y1);
        TileBounds::new(lng_min, lat_min, lng_max, lat_max)
    } else {
        TileBounds::new(x0, y0, x1, y1)
    }
}

/// What a row reaches: its box, and the boxes of its parts where only those
/// are drawn. The parts of a multi-geometry and the members of a collection
/// may lie a world apart, with nothing in the tiles between them.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct RowBox {
    pub(super) all: TileBounds,
    /// `None` for a geometry of one part, or of parts that fill much of
    /// `all`.
    parts: Option<Arc<[TileBounds]>>,
}

impl From<TileBounds> for RowBox {
    fn from(all: TileBounds) -> Self {
        Self { all, parts: None }
    }
}

impl RowBox {
    /// Of a row whose `parts` have these boxes, to be sized at `zoom` or
    /// coarser. A line or polygon may miss tiles of its own box anyway, so
    /// where there is one the parts count only if that saves half of the
    /// row's tiles: boxes that lie on one another would each be listed.
    fn new(all: TileBounds, mut parts: Vec<TileBounds>, zoom: u8) -> Self {
        // A buffer is whole 256ths of a tile, so boxes whose corners share
        // those are in the same tiles.
        let near = tile_width(zoom) / 256.0;
        let corners = |b: &TileBounds| {
            [b.lng_min, b.lat_min, b.lng_max, b.lat_max].map(|v| (v / near).floor() as i64)
        };
        parts.sort_by_cached_key(corners);
        parts.dedup_by_key(|b| corners(b));
        let point = |b: &TileBounds| b.lng_min == b.lng_max && b.lat_min == b.lat_max;
        let reached = || parts.iter().map(|b| tiles_about(b, zoom)).sum::<f64>();
        if !parts.iter().all(point) && 2.0 * reached() > tiles_about(&all, zoom) {
            return all.into();
        }
        Self {
            all,
            parts: (parts.len() > 1).then(|| parts.into()),
        }
    }

    /// Of the packed geometry `bytes`, which spans `all`.
    pub(super) fn of_packed(
        bytes: &[u8],
        all: TileBounds,
        (plane, zoom): (FilePlane, u8),
    ) -> Result<Self, crate::world::GridError> {
        let few = tiles_about(&all, zoom) <= FEW_TILES;
        if !matches!(
            (bytes.first(), few),
            (Some(4 | 7), _) | (Some(5 | 6), false)
        ) {
            return Ok(all.into());
        }
        let parts = plane.grid.member_spans(bytes)?.into_iter();
        Ok(Self::new(
            all,
            parts.map(|c| plane.cells_box(c)).collect(),
            zoom,
        ))
    }

    /// Of `geom`, on the plane.
    pub(super) fn of(geom: &Geometry<f64>, zoom: u8) -> Option<Self> {
        fn boxed(
            g: &impl BoundingRect<f64, Output: Into<Option<geo::Rect<f64>>>>,
        ) -> Option<TileBounds> {
            let r = g.bounding_rect().into()?;
            Some(TileBounds::new(r.min().x, r.min().y, r.max().x, r.max().y))
        }
        fn parts(g: &Geometry<f64>, out: &mut Vec<TileBounds>) {
            match g {
                Geometry::MultiPoint(m) => out.extend(m.0.iter().filter_map(boxed)),
                Geometry::MultiLineString(m) => out.extend(m.0.iter().filter_map(boxed)),
                Geometry::MultiPolygon(m) => out.extend(m.0.iter().filter_map(boxed)),
                Geometry::GeometryCollection(c) => c.0.iter().for_each(|g| parts(g, out)),
                g => out.extend(boxed(g)),
            }
        }
        let all = boxed(geom)?;
        let few = tiles_about(&all, zoom) <= FEW_TILES;
        match geom {
            Geometry::MultiPoint(_) | Geometry::GeometryCollection(_) => {}
            Geometry::MultiLineString(_) | Geometry::MultiPolygon(_) if !few => {}
            _ => return Some(all.into()),
        }
        let mut boxes = Vec::new();
        parts(geom, &mut boxes);
        Some(Self::new(all, boxes, zoom))
    }

    /// The boxes of the parts, if the row has several.
    pub(super) fn parts(&self) -> &[TileBounds] {
        self.parts.as_deref().unwrap_or_default()
    }
}

/// A multilinestring or multipolygon that reaches no more is counted by its
/// box, with no look at its parts.
const FEW_TILES: f64 = 16.0;

/// About how many tiles at `zoom` a box reaches, wherever it lies.
fn tiles_about(b: &TileBounds, zoom: u8) -> f64 {
    let along = |lo: f64, hi: f64| (hi - lo) / tile_width(zoom) + 1.0;
    along(b.lng_min, b.lng_max) * along(b.lat_min, b.lat_max)
}

/// Every tile key one feature with `row` is a member of at `zoom`, once each.
/// Counts must match what `feature_tile_pieces` will emit, so both go
/// through `wrap_shifts` and `member_ranges`.
#[inline]
pub(super) fn for_each_member_key(
    row: &RowBox,
    zoom: u8,
    opts: &ExportOptions,
    f: impl FnMut(u64),
) {
    if row.parts().is_empty() {
        return for_each_box_key(&row.all, zoom, opts, f);
    }
    for_each_part_key(row, zoom, opts, |_| true, f);
}

#[cfg(test)]
thread_local! {
    /// Quadtree nodes [`for_each_part_key`] visited.
    pub(super) static PART_NODES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// [`for_each_member_key`] of a row's parts, for the keys `wants` alone: it is
/// asked of a node's whole range of keys, so what it refuses is not listed.
pub(super) fn for_each_part_key(
    row: &RowBox,
    zoom: u8,
    opts: &ExportOptions,
    wants: impl Fn(std::ops::RangeInclusive<u64>) -> bool,
    mut f: impl FnMut(u64),
) {
    let buffer = buffer_at_zoom(zoom, opts);
    let ranges: Vec<BboxTileRanges> = row
        .parts()
        .iter()
        .flat_map(|b| {
            wrap_shifts(b, buffer).map(|shift| member_ranges(&shift_bbox(b, shift), zoom, opts))
        })
        .collect();
    // Each node with the parts that reach into its parent.
    let mut nodes = vec![(TileCoord::new(0, 0, 0), Arc::new(ranges))];
    while let Some((node, near)) = nodes.pop() {
        #[cfg(test)]
        PART_NODES.with(|n| n.set(n.get() + 1));
        let keys = crate::tile::node_id_range(node, zoom);
        let key = *keys.start();
        if !wants(keys) {
            continue;
        }
        let reaches = |r: &&BboxTileRanges| node_overlaps_ranges(node, zoom, r);
        let Some(children) = node.children().filter(|_| node.z < zoom) else {
            if near.iter().any(|r| reaches(&r)) {
                f(key);
            }
            continue;
        };
        let near: Vec<_> = near.iter().filter(reaches).copied().collect();
        if !near.is_empty() {
            let near = Arc::new(near);
            nodes.extend(children.map(|child| (child, near.clone())));
        }
    }
}

fn for_each_box_key(bbox: &TileBounds, zoom: u8, opts: &ExportOptions, mut f: impl FnMut(u64)) {
    let buffer = buffer_at_zoom(zoom, opts);
    if !near_world_edge(bbox, buffer) {
        let ranges = member_ranges(bbox, zoom, opts);
        for tc in tiles_in_ranges(&ranges, zoom) {
            f(tile_key(tc.x, tc.y, zoom));
        }
        return;
    }
    let copies: Vec<BboxTileRanges> = wrap_shifts(bbox, buffer)
        .map(|shift| member_ranges(&shift_bbox(bbox, shift), zoom, opts))
        .collect();
    for (i, ranges) in copies.iter().enumerate() {
        for tc in tiles_in_ranges(ranges, zoom) {
            // A tile two copies share is one member (#342).
            if copies[..i].iter().any(|r| ranges_contain(r, tc)) {
                continue;
            }
            f(tile_key(tc.x, tc.y, zoom));
        }
    }
}

/// Whether [`for_each_member_key`] would call back with `key`: one range
/// test per copy, not one callback per tile the row reaches.
pub(super) fn is_member_key(row: &RowBox, zoom: u8, opts: &ExportOptions, key: u64) -> bool {
    match row.parts() {
        [] => is_box_key(&row.all, zoom, opts, key),
        parts => parts.iter().any(|b| is_box_key(b, zoom, opts, key)),
    }
}

fn is_box_key(bbox: &TileBounds, zoom: u8, opts: &ExportOptions, key: u64) -> bool {
    let (x, y) = key_to_xy(key, zoom);
    let tc = TileCoord::new(x, y, zoom);
    let buffer = buffer_at_zoom(zoom, opts);
    if !near_world_edge(bbox, buffer) {
        return ranges_contain(&member_ranges(bbox, zoom, opts), tc);
    }
    wrap_shifts(bbox, buffer)
        .any(|shift| ranges_contain(&member_ranges(&shift_bbox(bbox, shift), zoom, opts), tc))
}

/// At least as many tiles as [`for_each_member_key`] calls back for: the
/// same copies, a tile two copies share counted twice. Cheap, so a caller
/// can bound what it holds per member before it enumerates them.
pub(super) fn member_tiles_bound(row: &RowBox, zoom: u8, opts: &ExportOptions) -> u64 {
    let all = box_bound(&row.all, zoom, opts);
    match row.parts() {
        [] => all,
        parts => all.min(parts_bound(parts, zoom, opts)),
    }
}

fn parts_bound(parts: &[TileBounds], zoom: u8, opts: &ExportOptions) -> u64 {
    let bounds = parts.iter().map(|b| box_bound(b, zoom, opts));
    bounds.fold(0, u64::saturating_add)
}

fn box_bound(bbox: &TileBounds, zoom: u8, opts: &ExportOptions) -> u64 {
    let tiles = |b: &TileBounds| {
        let r = member_ranges(b, zoom, opts);
        let width = |(lo, hi): (u32, u32)| u64::from(hi - lo) + 1;
        (width(r.x) + r.x2.map_or(0, width)) * width(r.y)
    };
    let buffer = buffer_at_zoom(zoom, opts);
    if !near_world_edge(bbox, buffer) {
        return tiles(bbox);
    }
    wrap_shifts(bbox, buffer)
        .map(|shift| tiles(&shift_bbox(bbox, shift)))
        .sum()
}

/// Fewest bboxes one [`size_bboxes`] task sizes. Sizing a bbox costs well
/// under a microsecond, so finer splits only buy accumulator maps to merge
/// and a pool to wake: splitting a batch to the thread count leaves a large
/// pool spinning in Rayon (#817).
pub(super) const SIZE_BBOXES_MIN_ROWS: usize = 2048;

#[cfg(test)]
thread_local! {
    /// [`size_bboxes`] accumulators this thread started (test counter, #817).
    pub(super) static SIZE_ACCUMULATORS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Size a batch of (already-reprojected) feature bboxes at `zoom`: union their
/// bounds and count one member per tile each spans. Sizing is embarrassingly
/// parallel per feature (issue #227): fold into per-thread `(bounds, counts)`
/// accumulators, then reduce. Both reductions (bbox union, per-tile count sum)
/// are commutative and associative, so the merged result is identical
/// regardless of thread scheduling or how features were grouped into batches.
/// Without `count`, only the bounds.
pub(super) fn size_bboxes(
    bboxes: &[Option<RowBox>],
    zoom: u8,
    opts: &ExportOptions,
    count: bool,
) -> (Option<TileBounds>, HashMap<u64, usize>) {
    bboxes
        .par_iter()
        .with_min_len(SIZE_BBOXES_MIN_ROWS)
        .fold(
            || {
                #[cfg(test)]
                SIZE_ACCUMULATORS.with(|n| n.set(n.get() + 1));
                (None::<TileBounds>, HashMap::<u64, usize>::new())
            },
            |(mut bounds, mut counts), bbox| {
                if let Some(bbox) = bbox {
                    advertise(&mut bounds, &bbox.all);
                    // The accumulated `bounds` above stay the true (wrapped)
                    // extent, since they become the archive's advertised bbox.
                    // PERF (#768): the predictor counts the tiles itself.
                    if count {
                        for_each_member_key(bbox, zoom, opts, |key| {
                            *counts.entry(key).or_insert(0) += 1;
                        });
                    }
                }
                (bounds, counts)
            },
        )
        .reduce(
            || (None::<TileBounds>, HashMap::<u64, usize>::new()),
            |(b_a, c_a), (b_b, c_b)| {
                let bounds = match (b_a, b_b) {
                    (Some(mut a), Some(b)) => {
                        a.expand(&b);
                        Some(a)
                    }
                    (Some(a), None) | (None, Some(a)) => Some(a),
                    (None, None) => None,
                };
                // Merge the smaller map into the larger to minimize rehashing.
                let (mut dst, src) = if c_a.len() >= c_b.len() {
                    (c_a, c_b)
                } else {
                    (c_b, c_a)
                };
                for (k, v) in src {
                    *dst.entry(k).or_insert(0) += v;
                }
                (bounds, dst)
            },
        )
}

/// The parts of a feature with `bbox` that lie inside the world once wrapped
/// (#342): its in-domain part as stored, plus each copy a world away that
/// overlaps the domain with positive width. A bbox already inside
/// the domain comes back unchanged. These are what the archive advertises, so
/// a cell stored as `x: 178 … 181` reports `[178, 180]` and `[-180, -179]`,
/// never lng 181.
pub(super) fn wrapped_extents(bbox: &TileBounds) -> impl Iterator<Item = TileBounds> + '_ {
    wrap_shifts(bbox, 0.0).map(move |shift| {
        let lo = bbox.lng_min + shift;
        let hi = bbox.lng_max + shift;
        TileBounds::new(
            lo.max(-HALF_WORLD),
            bbox.lat_min,
            hi.min(HALF_WORLD),
            bbox.lat_max,
        )
    })
}

/// Grow what a level advertises by a feature's [`wrapped_extents`]: the one
/// owner of a scan's bounds, read from the file or taken in pass 2.
pub(super) fn advertise(bounds: &mut Option<TileBounds>, bbox: &TileBounds) {
    for extent in wrapped_extents(bbox) {
        match bounds {
            Some(all) => all.expand(&extent),
            None => *bounds = Some(extent),
        }
    }
}

/// `true` when tile `tc` lies in `ranges`.
#[inline]
pub(super) fn ranges_contain(ranges: &BboxTileRanges, tc: TileCoord) -> bool {
    let within = |(lo, hi): (u32, u32), v: u32| lo <= v && v <= hi;
    within(ranges.y, tc.y)
        && (within(ranges.x, tc.x) || ranges.x2.is_some_and(|x2| within(x2, tc.x)))
}

/// What [`scan_all_levels`] should say of level `level_idx`: the boxes of its
/// unpacked geometries, sized one batch at a time.
#[cfg(test)]
pub(super) fn scan_level(
    reader: &OverviewFile,
    level_idx: usize,
    plane: FilePlane,
    zoom: u8,
    opts: &ExportOptions,
) -> Result<LevelScan, ExportError> {
    let mut scan = LevelScan {
        feature_count: 0,
        bounds: None,
        tile_counts: BTreeMap::new(),
    };
    let groups = reader.rows_of_groups(level_idx);
    reader.read_rows(level_idx, &groups, None, |batch, _| {
        let geometry = batch.column(batch_geometry_index(batch, Some(reader.geometry_name()))?);
        let bboxes: Vec<Option<RowBox>> =
            file::unpack(geometry.as_ref(), 0..batch.num_rows(), plane)?
                .iter()
                .map(|g| RowBox::of(g, zoom))
                .collect();
        scan.feature_count += bboxes.len();
        let (batch_bounds, batch_counts) = size_bboxes(&bboxes, zoom, opts, true);
        if let Some(b) = batch_bounds {
            match &mut scan.bounds {
                Some(acc) => acc.expand(&b),
                None => scan.bounds = Some(b),
            }
        }
        for (k, v) in batch_counts {
            *scan.tile_counts.entry(k).or_insert(0) += v;
        }
        Ok(ReadFlow::Continue)
    })?;
    scan.bounds = scan.bounds.as_ref().map(|b| plane.lnglat_bounds(b));
    Ok(scan)
}

/// Split a zoom's tiles (ascending key order, which is PMTiles tile id /
/// Hilbert order) into contiguous partitions of at least `partition_target`
/// members each (the last partition may be smaller).
///
/// Because Hilbert order is spatially compact rather than column-striped, a
/// partition's bbox (recomputed below as the union of its member tiles'
/// bounds, same as before) is now typically a blocky region instead of a tall
/// thin strip — which tends to prune more row groups on the wave read, a
/// measurable side effect of this key change rather than something planned
/// for here.
pub(super) fn plan_partitions(
    tile_counts: &BTreeMap<u64, usize>,
    zoom: u8,
    partition_target: usize,
) -> Vec<Partition> {
    let target = partition_target.max(1);
    let mut out: Vec<Partition> = Vec::new();
    let mut cur: Option<Partition> = None;
    for (&key, &count) in tile_counts {
        let (x, y) = key_to_xy(key, zoom);
        let tb = tile_box(TileCoord::new(x, y, zoom));
        match cur.as_mut() {
            Some(p) => {
                p.key_hi = key;
                p.bbox.add(&tb);
                p.members += count;
            }
            None => {
                cur = Some(Partition {
                    key_lo: key,
                    key_hi: key,
                    bbox: PruneRegion::of(tb),
                    members: count,
                });
            }
        }
        if cur.as_ref().is_some_and(|p| p.members >= target) {
            out.push(cur.take().unwrap());
        }
    }
    out.extend(cur);
    // One-tile margin on the pruning bbox: generously covers any rounding in
    // row-group bbox statistics; over-inclusion only reads an extra row group.
    let margin = tile_width(zoom);
    for p in &mut out {
        p.bbox.grow(margin);
    }
    out
}

/// The export scan ([`scan_all_levels`]), with the #768 valve predictor
/// riding along under `--valve-scope smooth|zoom`, and what the floors come
/// from ([`FloorsAhead::predict`]).
pub(super) fn scan_before_floors(
    reader: &OverviewFile,
    plane: FilePlane,
    (options, level_zooms): (&ExportOptions, &[u8]),
    (budget, tally): (&MemoryBudget, Option<ScanTally>),
    (timers, vd): (&ExportTimers, Option<&mut variable_depth::VdScan>),
    diagnostics: &crate::diagnostics::Diagnostics,
) -> Result<(Vec<LevelScan>, FloorsAhead), ExportError> {
    let t_scan = Instant::now();
    let tallied = tally.and_then(|t| {
        let room = budget.room(options.profile);
        t.into_scan(reader, (options, level_zooms), plane, room)
    });
    if let Some((mut scans, p)) = tallied {
        #[cfg(test)]
        tally::assert_same_as_file((&scans, &p), reader, plane, options);
        log::info!(target: LOG_TARGET,
            "[export] scan complete: {} levels, taken in pass 2, {:.2}s",
            scans.len(),
            t_scan.elapsed().as_secs_f64()
        );
        let ahead = FloorsAhead::of(Some(p), &mut scans, *budget);
        return Ok((scans, ahead));
    }
    let mut predict = valve_predicts(options).then(|| {
        let mut p = valve_predict::Scan::new(reader.num_levels());
        let room = budget.room(options.profile);
        p.set_room(room);
        // `bounded` holds no more than it did: it reads them again.
        if options.profile != MemoryProfile::Bounded {
            p.keep_rows(KEPT_SAMPLE_BYTES.min(room / 8));
        }
        p
    });
    let band = BandRead {
        file: reader,
        budget: *budget,
        profile: options.profile,
    };
    let mut scans = scan_all_levels(
        reader,
        band,
        plane,
        options,
        timers,
        vd,
        predict.as_mut(),
        diagnostics,
    )?;
    let ahead = FloorsAhead::of(predict, &mut scans, *budget);
    Ok((scans, ahead))
}

/// [`scan_before_floors`] and its floors at once.
pub(super) fn scan_with_floors(
    reader: &OverviewFile,
    plane: FilePlane,
    cols: (&PublishedNames, Option<&ResolvedFeatureId>),
    (options, level_zooms): (&ExportOptions, &[u8]),
    budget: &mut MemoryBudget,
    diagnostics: &crate::diagnostics::Diagnostics,
) -> Result<(Vec<LevelScan>, valve_predict::ValveFloors), ExportError> {
    let (scans, ahead) = scan_before_floors(
        reader,
        plane,
        (options, level_zooms),
        (budget, None),
        (&ExportTimers::default(), None),
        diagnostics,
    )?;
    let floors = ahead.predict(
        false,
        (reader, plane, cols),
        (options, level_zooms),
        diagnostics,
    )?;
    budget.reserve_up_to(MemoryPhase::Scan, floors.resident_bytes());
    Ok((scans, floors))
}

/// The predictor's state between the scan and its floors, which no level needs
/// before its encode.
pub(super) struct FloorsAhead {
    /// `None` under `--valve-scope tile`.
    predict: Option<valve_predict::Scan>,
    /// The budget as the scan left it, with the state charged. The export
    /// plans by its own, as the state is gone before a level is encoded.
    budget: MemoryBudget,
}

impl FloorsAhead {
    /// What the state holds.
    pub(super) fn resident_bytes(&self) -> u64 {
        (self.predict.as_ref()).map_or(0, valve_predict::Scan::resident_bytes)
    }

    /// Of `predict`, whose tile counts go to `scans`.
    fn of(
        mut predict: Option<valve_predict::Scan>,
        scans: &mut [LevelScan],
        mut budget: MemoryBudget,
    ) -> Self {
        if let Some(p) = &mut predict {
            let bytes = p.resident_bytes();
            log::info!(
                "[export] valve predictor state: {:.1} MiB",
                bytes as f64 / f64::from(1 << 20)
            );
            budget.reserve_up_to(MemoryPhase::Scan, bytes);
            for (scan, counts) in scans.iter_mut().zip(p.take_tile_counts()) {
                scan.tile_counts = counts;
            }
        }
        Self { predict, budget }
    }

    /// The floors. `beside` another phase that holds members, the samples take
    /// a quarter of what is free at once.
    pub(super) fn predict(
        &self,
        beside: bool,
        (reader, plane, cols): (
            &OverviewFile,
            FilePlane,
            (&PublishedNames, Option<&ResolvedFeatureId>),
        ),
        (options, level_zooms): (&ExportOptions, &[u8]),
        diagnostics: &crate::diagnostics::Diagnostics,
    ) -> Result<valve_predict::ValveFloors, ExportError> {
        let Some(p) = self.predict.as_ref().filter(|p| !p.is_shed()) else {
            return Ok(valve_predict::ValveFloors::default());
        };
        let levels = (options, level_zooms);
        let mut samples = self.budget;
        if beside {
            leave_a_quarter(&mut samples);
        }
        let budgets = (&samples, &self.budget);
        let floors = predict_floors(reader, cols, plane, levels, p, budgets)?;
        Ok(floors.unwrap_or_else(|| {
            warn_floors_shed(false, options, diagnostics);
            valve_predict::ValveFloors::default()
        }))
    }
}

/// Grant three quarters of what `budget` has left. A grant, as the allowance is
/// only a share of what a reservation takes.
pub(super) fn leave_a_quarter(budget: &mut MemoryBudget) {
    let rest = usize::try_from(budget.remaining() / 4 * 3).unwrap_or(usize::MAX);
    let _held = budget.fit(
        MemoryProfile::Speed,
        MemoryPhase::ExportCollect,
        Price::model(1),
        rest,
        0,
    );
}

/// #768: say loudly (the diagnostic logs itself) that the `--valve-scope`
/// predictor's scan state, or the floors it predicted, did not fit the
/// export's memory budget, and that the export runs as `tile`.
fn warn_floors_shed(
    predictor: bool,
    opts: &ExportOptions,
    diagnostics: &crate::diagnostics::Diagnostics,
) {
    diagnostics.record(crate::diagnostics::Diagnostic::ValveFloorsShed {
        count: 1,
        scope: opts.valve_scope.to_string(),
        predictor,
    });
}

/// #768: drop the predictor's dense state when it outgrows what the scan
/// may hold under `band`'s budget, and say so: the export goes on with the
/// tile counts alone, as under `--valve-scope tile`.
pub(super) fn shed_over_budget(
    p: &mut valve_predict::Scan,
    (budget, profile): (&MemoryBudget, MemoryProfile),
    opts: &ExportOptions,
    diagnostics: &crate::diagnostics::Diagnostics,
) {
    if p.is_shed() {
        return;
    }
    let held = p.resident_bytes();
    let over = p.outgrew()
        || budget
            .require_allowance(profile, MemoryPhase::Scan, held)
            .is_err();
    // The next batch's flushes stop adding dense state past this.
    p.set_room(budget.room(profile));
    if over {
        p.shed();
        log::info!("[export] valve predictor state: {held} bytes, over the scan's budget");
        warn_floors_shed(true, opts, diagnostics);
    }
}

/// The most the members of a chunk of sampled tiles are priced at under
/// `bounded`. On NZ parcels, 1,264 tiles at once peaked at 2.4 GB, twice the
/// rest of the export; ten chunks take 1.5 s of 90 more.
const BOUNDED_SAMPLE_BYTES: u64 = 1 << 30;

/// How many tiles, whose samples cost `price` each, to sample at once.
pub(super) fn tiles_a_chunk(profile: MemoryProfile, budget: &MemoryBudget, price: Price) -> usize {
    let affordable = budget.affordable(profile, MemoryPhase::ExportCollect, price);
    match profile {
        MemoryProfile::Bounded => {
            let most = usize::try_from(BOUNDED_SAMPLE_BYTES / price.bytes.max(1));
            affordable.min(most.unwrap_or(usize::MAX).max(1))
        }
        MemoryProfile::Auto | MemoryProfile::Speed => affordable,
    }
}

/// #768 `--valve-scope smooth|zoom`: each tile's predicted need, priced by
/// real encodes of samples of its own members, and the floors they put on
/// the tiles ([`valve_predict::Scan::floors`]).
fn predict_floors(
    reader: &OverviewFile,
    cols: (&PublishedNames, Option<&ResolvedFeatureId>),
    plane: FilePlane,
    (options, level_zooms): (&ExportOptions, &[u8]),
    p: &valve_predict::Scan,
    // What the samples may take of, and the floors.
    (budget, floors_budget): (&MemoryBudget, &MemoryBudget),
) -> Result<Option<valve_predict::ValveFloors>, ExportError> {
    let t = Instant::now();
    // A sampled member's resident bytes, as pass 2 prices one.
    let member = export_member_bytes(reader, cols.0, reader.finest_level_mean_row_bytes())
        .unwrap_or_else(|| budget.estimate(MemoryPhase::ExportCollect, 1, None));
    // Every tile that can be over is priced by a small sample of its own
    // members; those it puts near a cap, by a larger one. Tiles are sampled
    // a chunk at a time, in `(level, key)` order, each chunk's members freed
    // once encoded: as many tiles as [`tiles_a_chunk`] allows.
    let sample =
        |tiles: &[valve_predict::SampleAt],
         members: usize,
         rows: &dyn Fn(&[valve_predict::SampleAt]) -> Result<SampleRows, ExportError>| {
            let price = Price::model(member.saturating_mul(members as u64));
            let chunk = tiles_a_chunk(options.profile, budget, price);
            // #919: a row sampled by tiles in several chunks is clipped once
            // a chunk, so a tight budget, or `bounded`'s cap on a chunk, can
            // still make this slow; say so.
            log::info!(
                "[export] valve predictor: pricing {} tiles by samples of {members} members, in {} chunks (--valve-scope tile skips this)",
                tiles.len(),
                tiles.len().div_ceil(chunk),
            );
            let mut bytes = HashMap::new();
            for tiles in tiles.chunks(chunk) {
                #[cfg(test)]
                SAMPLE_CHUNKS.with(|n| n.set(n.get() + 1));
                let b = valve_sample_bytes(
                    reader,
                    cols,
                    plane,
                    (options, level_zooms),
                    tiles,
                    rows(tiles)?,
                )?;
                bytes.extend(
                    tiles
                        .iter()
                        .zip(b)
                        .filter_map(|(t, b)| Some(((t.level, t.key), b?))),
                );
            }
            Ok::<_, ExportError>(bytes)
        };
    let priced = p.priced();
    let mut bytes = sample(&priced, valve_predict::PRICE_MEMBERS, &|tiles| {
        Ok(stored_sample_rows(reader, p, tiles))
    })?;
    let t_first = t.elapsed();
    let candidates = p.candidates(&bytes, options);
    bytes.extend(sample(&candidates, SAMPLE_MEMBERS, &|tiles| {
        let mut rows: Vec<_> = tiles.par_iter().map(|t| p.sample_rows(t)).collect();
        let unkept: Vec<usize> = (0..tiles.len()).filter(|&i| rows[i].is_none()).collect();
        if !unkept.is_empty() {
            let of: Vec<_> = unkept.iter().map(|&i| tiles[i]).collect();
            let read = member_rows(
                reader,
                cols.0,
                plane,
                (options, level_zooms),
                &of,
                SAMPLE_MEMBERS,
            )?;
            for (i, read) in unkept.into_iter().zip(read) {
                rows[i] = Some(read);
            }
        }
        let rows = rows.iter().map(|r| r.as_deref().unwrap_or(&[]));
        Ok(choose(reader, tiles.iter().zip(rows)))
    })?);
    let need = p.predict(level_zooms, &bytes, options);
    // The floors stay resident through the export, so they get what the
    // budget has left beside the predictor's own state.
    let max_floors =
        usize::try_from(floors_budget.room(options.profile) / valve_predict::FLOOR_ENTRY_BYTES)
            .unwrap_or(usize::MAX);
    let floors = valve_predict::valve_floors(&need, options, max_floors);
    log::info!(
        "[export] valve floors: {} tiles priced ({} by a larger sample, {} by neither: their rows clip empty), {} predicted over a cap, {} floors, {:.2}s (first sample {:.2}s; scan share {:.2}s)",
        bytes.len(),
        candidates.len(),
        need.unpriced,
        need.len(),
        floors.as_ref().map_or(0, valve_predict::ValveFloors::len),
        t.elapsed().as_secs_f64(),
        t_first.as_secs_f64(),
        p.spent.as_secs_f64(),
    );
    Ok(floors)
}

#[cfg(test)]
thread_local! {
    /// Chunks this thread's [`predict_floors`] sampled tiles in (test
    /// counter, #768).
    pub(super) static SAMPLE_CHUNKS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// Tiles this thread's [`MemberRows`] opened.
    pub(super) static SAMPLE_TILES_OPENED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// Tiles this thread's [`MemberRows`] tested rows against.
    pub(super) static SAMPLE_TILE_TESTS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// Vertices of the geometries this thread's [`valve_sample_bytes`]
    /// clipped (test counter, #919).
    pub(super) static SAMPLE_CLIP_COORDS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

use valve_predict::SAMPLE_MEMBERS;

/// What the scan may hold of the tiles' larger samples
/// ([`valve_predict::Scan::keep_rows`]): 3,300 tiles of NZ parcels take a few
/// kB each.
pub(super) const KEPT_SAMPLE_BYTES: u64 = 64 << 20;

/// A sample that clips to fewer pieces than this prices nothing: below
/// the first sample's rows, so a row whose bbox reaches the tile but whose
/// clip there is empty does not leave the tile unpriced.
const MIN_SAMPLE_MEMBERS: usize = valve_predict::PRICE_MEMBERS * 3 / 4;

/// By row group: the rows it may hold, and of each tile (its index) sampled
/// there, the level and input rows.
type SampleRows = BTreeMap<usize, (file::GroupRows, Vec<((usize, usize), Vec<u64>)>)>;

/// The ascending rows of each of `tiles`, under each row group that may hold
/// them: one, unless a level's groups interleave.
pub(super) fn choose<'a>(
    reader: &OverviewFile,
    tiles: impl Iterator<Item = (&'a valve_predict::SampleAt, &'a [u64])>,
) -> SampleRows {
    let groups = groups_by_level(reader);
    let mut chosen = SampleRows::new();
    for (i, (t, rows)) in tiles.enumerate() {
        let (Some(&first), Some(&last)) = (rows.first(), rows.last()) else {
            continue;
        };
        for g in groups_in_span(&groups[t.level], (first, last)) {
            let from = rows.partition_point(|&row| row < g.first);
            let to = rows.partition_point(|&row| row <= g.last);
            if from < to {
                let (_, tiles) = chosen.entry(g.row_group).or_insert((g, Vec::new()));
                tiles.push(((t.level, i), rows[from..to].to_vec()));
            }
        }
    }
    chosen
}

/// Of a level's groups, those that may hold a row from `first` to `last`.
pub(super) fn groups_in_span(
    groups: &[file::GroupRows],
    (first, last): (u64, u64),
) -> Vec<file::GroupRows> {
    let from = groups.partition_point(|g| g.reach < first);
    let to = groups.partition_point(|g| g.first <= last).max(from);
    // Groups interleave in a product, where `reach` alone passes most.
    let near = groups[from..to].iter();
    near.filter(|g| first <= g.last).copied().collect()
}

fn groups_by_level(reader: &OverviewFile) -> Vec<Vec<file::GroupRows>> {
    (0..reader.num_levels())
        .map(|level| reader.rows_of_groups(level))
        .collect()
}

/// #768: the rows the scan kept to price each of `tiles` by
/// ([`valve_predict::Scan::price_rows`]), per row group.
fn stored_sample_rows(
    reader: &OverviewFile,
    p: &valve_predict::Scan,
    tiles: &[valve_predict::SampleAt],
) -> SampleRows {
    choose(reader, tiles.iter().map(|t| (t, p.price_rows(t))))
}

/// The tiles of `serve`, by their place in `tiles`, in the sets that each read
/// `run` once. A set's spans of rows meet, so what lies between two sets is not
/// read; a run of one group is read whole for any tile, so there is one set.
/// Each set is ordered by its tiles' first rows.
pub(super) fn split_apart(
    tiles: &[valve_predict::SampleAt],
    run: &[file::GroupRows],
    mut serve: Vec<(usize, usize)>,
) -> Vec<Vec<(usize, usize)>> {
    serve.sort_unstable_by_key(|&(i, _)| tiles[i].row);
    if run.len() == 1 {
        return vec![serve];
    }
    let mut sets: Vec<Vec<_>> = Vec::new();
    let mut reach = 0;
    for tile in serve {
        let span = &tiles[tile.0];
        match sets.last_mut() {
            Some(set) if span.row <= reach => set.push(tile),
            _ => sets.push(vec![tile]),
        }
        reach = reach.max(span.last);
    }
    sets
}

/// One pass over a run of rows that gives each tile of `serve` (its place in
/// `tiles`, and the most rows it takes, at least one; ordered by its span's
/// first row) the
/// rows that are its members, in order, until it has its fill.
///
/// PERF: each row looks up the tiles it reaches among the open ones, or is
/// tested against those if they are fewer. Testing it against every open tile
/// was 34 of 40 s for 3M points in no order at z13, where every tile's span is
/// the whole file. The lookup holds a few words for each tile the caller
/// already priced at a sample of its members ([`tiles_a_chunk`]).
pub(super) struct MemberRows<'a> {
    tiles: &'a [valve_predict::SampleAt],
    serve: &'a [(usize, usize)],
    level: (&'a ExportOptions, u8),
    /// Each tile's rows so far.
    pub(super) found: Vec<Vec<u64>>,
    /// The first tile of `serve` whose span has not begun.
    next: usize,
    /// By key, the tiles that take a row now; and where their spans end.
    open: HashMap<u64, usize>,
    ends: std::collections::BinaryHeap<std::cmp::Reverse<(u64, u64)>>,
}

impl<'a> MemberRows<'a> {
    pub(super) fn new(
        tiles: &'a [valve_predict::SampleAt],
        serve: &'a [(usize, usize)],
        level: (&'a ExportOptions, u8),
    ) -> Self {
        Self {
            tiles,
            serve,
            level,
            found: vec![Vec::new(); serve.len()],
            next: 0,
            open: HashMap::new(),
            ends: std::collections::BinaryHeap::new(),
        }
    }

    /// Whether a tile may still take rows past those passed.
    pub(super) fn wants_more(&self) -> bool {
        !self.open.is_empty() || self.next < self.serve.len()
    }

    /// Pass a batch of `ids` that `box_of` boxes. The rows of a run ascend
    /// across its batches too: the reader merges row groups that interleave.
    pub(super) fn take(
        &mut self,
        ids: &[u64],
        mut box_of: impl FnMut(usize) -> Result<Option<RowBox>, ExportError>,
    ) -> Result<(), ExportError> {
        let (opts, zoom) = self.level;
        for (k, &id) in ids.iter().enumerate() {
            self.advance_to(id);
            // A box takes a walk of the geometry's bytes, so only the rows
            // some tile may take have theirs.
            if self.open.is_empty() {
                if self.next == self.serve.len() {
                    break;
                }
                continue;
            }
            let Some(bbox) = box_of(k)? else { continue };
            let (serve, found) = (self.serve, &mut self.found);
            // Whether tile `s` wants another row after `id`.
            let mut push = |s: usize| {
                found[s].push(id);
                found[s].len() < serve[s].1
            };
            let tests = (self.open.len() * bbox.parts().len().max(1)) as u64;
            if member_tiles_bound(&bbox, zoom, opts) > tests {
                self.open.retain(|&key, &mut s| {
                    count_sample_test();
                    !is_member_key(&bbox, zoom, opts, key) || push(s)
                });
            } else {
                for_each_member_key(&bbox, zoom, opts, |key| {
                    count_sample_test();
                    if self.open.get(&key).is_some_and(|&s| !push(s)) {
                        self.open.remove(&key);
                    }
                });
            }
        }
        if let Some(&last) = ids.last() {
            self.advance_to(last.saturating_add(1));
        }
        Ok(())
    }

    /// Open the tiles whose span begins by row `id`, and close those whose
    /// span ended before it.
    fn advance_to(&mut self, id: u64) {
        while let Some(&(i, _)) = self.serve.get(self.next) {
            let t = &self.tiles[i];
            if id < t.row {
                break;
            }
            #[cfg(test)]
            SAMPLE_TILES_OPENED.with(|n| n.set(n.get() + 1));
            self.open.insert(t.key, self.next);
            self.ends.push(std::cmp::Reverse((t.last, t.key)));
            self.next += 1;
        }
        while let Some(&std::cmp::Reverse((end, key))) = self.ends.peek() {
            if id <= end {
                break;
            }
            self.ends.pop();
            self.open.remove(&key);
        }
    }
}
/// Count a tile that a row was tested against, for the tests.
#[inline]
fn count_sample_test() {
    #[cfg(test)]
    SAMPLE_TILE_TESTS.with(|n| n.set(n.get() + 1));
}

/// #768: the rows [`valve_sample_bytes`] samples of the tiles whose rows the
/// scan did not keep ([`valve_predict::Scan::sample_rows`]): each tile's first `sample_members` member rows in its span, read from the
/// geometry alone.
///
/// PERF: in rounds. Each reads, in parallel, the row groups that some tile
/// needs next, once for all the tiles whose spans hold them: on NZ parcels a
/// row was read and boxed for seven tiles in turn. A tile takes its rows in
/// order and stops at its sample, so no group past a coarse tile's first is
/// read for it (France points: a whole band was 6 of 15 s of CPU).
pub(super) fn member_rows(
    reader: &OverviewFile,
    published: &PublishedNames,
    plane: FilePlane,
    (opts, zooms): (&ExportOptions, &[u8]),
    tiles: &[valve_predict::SampleAt],
    sample_members: usize,
) -> Result<Vec<Vec<u64>>, ExportError> {
    let projection = [reader.geometry_index()];
    let groups = groups_by_level(reader);
    // Each level's groups in runs that follow each other in row order. The
    // groups of a kept overview interleave, so there a level is one run.
    let runs: Vec<Vec<&[file::GroupRows]>> = groups
        .iter()
        .map(|g| g.chunk_by(|a, b| b.first <= a.reach).collect())
        .collect();
    // The rows of `run` that each tile of `serve` (its place in `tiles`, and
    // the most rows it still takes) may sample, in order.
    let read_run = |level: usize, run: usize, serve: &[(usize, usize)]| {
        let mut rows = MemberRows::new(tiles, serve, (opts, zooms[level]));
        let (first, last) = serve.iter().fold((u64::MAX, 0), |(first, last), &(i, _)| {
            (first.min(tiles[i].row), last.max(tiles[i].last))
        });
        let groups = groups_in_span(runs[level][run], (first, last));
        reader.read_rows(level, &groups, Some(&projection), |batch, ids| {
            let geometry = batch_geometry_index(batch, published.geometry.as_deref())?;
            let column = batch.column(geometry);
            rows.take(ids, |k| {
                file::packed_box_at(column.as_ref(), k, (plane, zooms[level]))
            })?;
            Ok(if rows.wants_more() {
                ReadFlow::Continue
            } else {
                ReadFlow::Stop
            })
        })?;
        Ok::<_, ExportError>(rows.found)
    };

    let mut per_tile: Vec<Vec<u64>> = vec![Vec::new(); tiles.len()];
    // Per tile still open, the runs it has left, and what later ones gave.
    let mut left: Vec<(usize, std::ops::Range<usize>)> = Vec::new();
    let mut ahead: HashMap<(usize, usize), Vec<u64>> = HashMap::new();
    for (i, t) in tiles.iter().enumerate() {
        let runs = &runs[t.level];
        let last = |run: &&[file::GroupRows]| run.last().map_or(0, |g| g.reach);
        let from = runs.partition_point(|run| last(run) < t.row);
        let to = runs.partition_point(|run| run[0].first <= t.last);
        left.push((i, from..to.max(from)));
    }
    loop {
        left.retain_mut(|(i, runs)| {
            while let Some(more) = ahead.remove(&(*i, runs.start)) {
                let room = sample_members - per_tile[*i].len();
                per_tile[*i].extend(more.into_iter().take(room));
                runs.start += 1;
            }
            let open = runs.start < runs.end && per_tile[*i].len() < sample_members;
            if !open {
                for run in runs {
                    ahead.remove(&(*i, run));
                }
            }
            open
        });
        if left.is_empty() {
            break;
        }
        let mut reads: BTreeMap<(usize, usize), Vec<(usize, usize)>> = left
            .iter()
            .map(|(i, runs)| ((tiles[*i].level, runs.start), Vec::new()))
            .collect();
        for (i, runs) in &left {
            let level = tiles[*i].level;
            for (&(_, run), serve) in reads.range_mut((level, runs.start)..(level, runs.end)) {
                if !ahead.contains_key(&(*i, run)) {
                    serve.push((*i, sample_members - per_tile[*i].len()));
                }
            }
        }
        let apart: Vec<_> = reads
            .into_iter()
            .flat_map(|(at, serve)| {
                let sets = split_apart(tiles, runs[at.0][at.1], serve);
                sets.into_iter().map(move |set| (at, set))
            })
            .collect();
        let read = apart
            .into_par_iter()
            .map(|((level, run), serve)| Ok((run, read_run(level, run, &serve)?, serve)))
            .collect::<Result<Vec<_>, ExportError>>()?;
        for (run, found, serve) in read {
            ahead.extend((serve.iter().zip(found)).map(|(&(i, _), rows)| ((i, run), rows)));
        }
    }
    Ok(per_tile)
}

/// #768: the raw and gzipped MVT bytes one member of each of `tiles`
/// costs, from a real first encode of a sample of its members (`chosen`,
/// per row group): the export's own clip, attributes and encoder. `None`
/// for a tile whose sample is too small to price.
///
/// Which rows are sampled depends only on the tile's own members, never on
/// row positions, so a shard samples what the full build does. Row groups
/// read in parallel, each once, decoding only the chosen rows.
fn valve_sample_bytes(
    reader: &OverviewFile,
    (published, feature_id): (&PublishedNames, Option<&ResolvedFeatureId>),
    plane: FilePlane,
    (opts, zooms): (&ExportOptions, &[u8]),
    tiles: &[valve_predict::SampleAt],
    chosen: SampleRows,
) -> Result<Vec<Option<MemberCost>>, ExportError> {
    let diagnostics = crate::diagnostics::Diagnostics::default();
    // Read 2: whole rows, only the chosen ones decoded.
    let timers = ExportTimers::default();
    #[cfg(test)]
    #[expect(
        clippy::disallowed_types,
        reason = "#919: test counter summed over the row groups' workers"
    )]
    let clipped = std::sync::atomic::AtomicUsize::new(0);
    let per_rg = chosen
        .into_par_iter()
        .map(
            |(_, (group, wanted))| -> Result<Vec<(usize, Vec<Member>)>, ExportError> {
                let mut members: Vec<Vec<Member>> = wanted.iter().map(|_| Vec::new()).collect();
                let mut by_level: BTreeMap<usize, Vec<u64>> = BTreeMap::new();
                for ((level, _), rows) in &wanted {
                    by_level.entry(*level).or_default().extend(rows);
                }
                for rows in by_level.values_mut() {
                    rows.sort_unstable();
                    rows.dedup();
                }
                reader.read_wanted(&group, &by_level, |level, taken, rows| {
                    let wanted = || {
                        wanted
                            .iter()
                            .enumerate()
                            .filter(|(_, ((l, _), _))| *l == level)
                    };
                    let schema = taken.schema();
                    let gi = batch_geometry_index(taken, published.geometry.as_deref())?;
                    let geoms = decode_batch_geometries(taken, gi, plane, &timers)?;
                    let mut attrs = AttrColumns::new(&schema, gi, published, feature_id, level)
                        .extract(taken)?;
                    // Built once per row: two tiles can sample the same row.
                    let props: Vec<SharedProps> = (0..rows.len()).map(|k| attrs.props(k)).collect();
                    let at = |r: &u64| rows.binary_search(r).ok();
                    // #919: each row is clipped once a level, into the
                    // tiles sampling it there alone; a tile takes its own
                    // piece. A piece does not depend on the other tiles
                    // clipped with it, so the samples are those of a clip
                    // per tile, which clipped a large row whole per tile.
                    let mut keys: HashMap<(usize, usize), Vec<u64>> = HashMap::new();
                    for (_, ((_, i), wanted_rows)) in wanted() {
                        let t = tiles[*i];
                        for k in wanted_rows.iter().filter_map(at) {
                            keys.entry((k, t.level)).or_default().push(t.key);
                        }
                    }
                    let mut pieces: HashMap<(usize, usize, u64), Geometry<f64>> = keys
                        .into_par_iter()
                        .flat_map_iter(|((k, level), mut keys)| {
                            keys.sort_unstable();
                            keys.dedup();
                            #[cfg(test)]
                            clipped.fetch_add(
                                geoms[k].coords_count(),
                                std::sync::atomic::Ordering::Relaxed,
                            );
                            feature_tile_members_of(
                                &geoms[k],
                                zooms[level],
                                opts,
                                &keys,
                                &diagnostics,
                            )
                            .into_iter()
                            .map(move |(key, g)| ((k, level, key), g))
                        })
                        .collect();
                    for (w, ((_, i), wanted_rows)) in wanted() {
                        let t = tiles[*i];
                        for k in wanted_rows.iter().filter_map(at) {
                            let piece = pieces.remove(&(k, t.level, t.key));
                            let props = &props[k];
                            let id = attrs.id(k)?;
                            members[w].extend(piece.map(|g| Member {
                                key: t.key,
                                seq: rows[k],
                                rank: attrs.rank(k),
                                bbox: GapBox::of(&g),
                                geom: g,
                                props: props.clone(),
                                id,
                                layer: 0,
                            }));
                        }
                    }
                    Ok(())
                })?;
                Ok(wanted.iter().map(|((_, i), _)| *i).zip(members).collect())
            },
        )
        .collect::<Result<Vec<_>, ExportError>>()?;
    #[cfg(test)]
    SAMPLE_CLIP_COORDS.with(|n| n.set(n.get() + clipped.into_inner()));
    let mut samples: Vec<Vec<Member>> = tiles.iter().map(|_| Vec::new()).collect();
    for (i, m) in per_rg.into_iter().flatten() {
        samples[i].extend(m);
    }
    let cache = Arc::new(TileGzipCache::new(0));
    samples
        .into_par_iter()
        .zip(tiles)
        .map(|(mut sample, t)| {
            if sample.len() < MIN_SAMPLE_MEMBERS {
                return Ok(None);
            }
            let (x, y) = key_to_xy(t.key, zooms[t.level]);
            let tb = tile_box(TileCoord::new(x, y, zooms[t.level]));
            sample.sort_unstable_by_key(|m| m.seq);
            sort_tile_for_encode(&mut sample, &opts.feature_order);
            let mut mvt = build_tile_layers(&cache, &[], &sample, &tb, opts, &diagnostics);
            let n = sample.len() as f64;
            let raw = mvt.data.len() as f64;
            let gz = mvt.data.gzipped(&cache)?.len() as f64;
            let mut cost = MemberCost {
                bytes: (raw / n, gz / n),
                outline_share: mvt.outline_share,
                areas: valve_predict::areas(&sample, zooms[t.level]),
                joined: None,
            };
            if valve_predict::dissolves(t.count, &cost, opts) {
                let left = valve::outlines_left(&sample, &tb, opts.extent, &diagnostics);
                cost.joined = Some(left);
            }
            Ok(Some(cost))
        })
        .collect()
}

pub(super) use valve_predict::MemberCost;
