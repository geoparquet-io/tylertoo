use super::*;

/// Encodes [`with_fill`] may take to fit a #750 fill into a tile's slack
/// before it writes the tile without one.
pub(super) const MAX_FILL_PASSES: u32 = 4;

use crate::tile_trace::{pass as trace_pass, Stage};

/// #876: close a traced valve pass on the tile it encoded.
fn end_pass(pass: crate::tile_trace::PassSpan, groups: usize, merged: usize, mvt: &TileMvt) {
    pass.end(
        groups,
        merged,
        mvt.data.len(),
        mvt.data.gzip.as_ref().map(Vec::len),
    );
}

/// #876: one traced valve encode, timed as the pass's build stage.
fn build_stage(build: impl FnOnce() -> TileMvt) -> TileMvt {
    crate::tile_trace::stage(Stage::Build, build)
}

/// #876: a valve pass's encode and fit check, closing the traced `pass` on
/// its `groups` features and `merged` members.
fn fit_pass(
    pass: crate::tile_trace::PassSpan,
    opts: &ExportOptions,
    (groups, merged): (usize, usize),
    build: impl FnOnce() -> TileMvt,
) -> (TileMvt, f64) {
    let mut mvt = build_stage(build);
    let fit = tile_fit(&mut mvt, opts).unwrap_or(f64::INFINITY);
    end_pass(pass, groups, merged, &mvt);
    (mvt, fit)
}

/// The tile the size valve fitted (`fitted`) with as much of its #750 fill
/// as fits in the room left, re-encoding the same features with a subset of
/// the fill through `encode` (the merge valve's cached encode, so a heavily
/// merged tile is not encoded the slow way again): all of it if the tile still
/// fits, else the largest fill features whose bytes fit the slack, else
/// none. A tile the valve could not fit gets no fill. Each extra encode
/// counts as a valve pass. A reduced grid or a dropped merge also sheds
/// fill: its old commands must not redraw a dropped merge's source.
pub(super) fn with_fill(
    mut fitted: TileMvt,
    opts: &ExportOptions,
    fill: &[FillFeature],
    tally: &mut FillTally,
    mut encode: impl FnMut(&[&FillFeature]) -> TileMvt,
) -> TileMvt {
    // Observe successful gzip-buffer replacement, rather than assuming a
    // fit check compressed. This guard can pass when the fit owner reuses
    // cached bytes, without changing the observer to predict that fix.
    #[cfg(test)]
    fn note_gzip(before: Option<*const u8>, mvt: &TileMvt) {
        let after = mvt.gzip.as_ref().map(|g| g.as_ptr());
        if after.is_some() && after != before {
            coverage_fill::cost_probe::update(|c| {
                c.fill_gzip_calls += 1;
                c.cached_gzip_rechecks += usize::from(before.is_some());
            });
        }
    }
    if fill.is_empty() {
        return fitted;
    }
    #[cfg(test)]
    let base_gzip_before = fitted.gzip.as_ref().map(|g| g.as_ptr());

    // Drawn and shed, from the fill features themselves.
    let total: usize = fill.iter().map(|f| f.polygons).sum();
    let no_fill = |tally: &mut FillTally, fitted: TileMvt| {
        tally.shed += total;
        tally.polygons = 0;
        tally.vertices = 0;
        fitted
    };
    if fitted.valve.reduced_extent.is_some()
        || fitted.valve.dropped_merged > 0
        || tile_fit(&mut fitted, opts).unwrap_or(f64::INFINITY) < 1.0
    {
        #[cfg(test)]
        note_gzip(base_gzip_before, &fitted);
        return no_fill(tally, fitted);
    }
    #[cfg(test)]
    note_gzip(base_gzip_before, &fitted);
    // Largest first; drawn in their own order.
    let mut by_area: Vec<usize> = (0..fill.len()).collect();
    by_area.sort_by(|&a, &b| fill[b].area.total_cmp(&fill[a].area).then(a.cmp(&b)));
    let mut keep = fill.len();
    let mut tried = 0;
    for pass in 1..=MAX_FILL_PASSES {
        tried = pass;
        let mut kept: Vec<usize> = by_area[..keep].to_vec();
        kept.sort_unstable();
        let subset: Vec<&FillFeature> = kept.iter().map(|&i| &fill[i]).collect();
        let traced = trace_pass("fill", fitted.valve.passes + pass, keep as u64);
        let mut mvt = build_stage(|| encode(&subset));

        #[cfg(test)]
        coverage_fill::cost_probe::update(|c| {
            c.fill_passes += 1;
        });
        #[cfg(test)]
        let gzip_before = mvt.gzip.as_ref().map(|g| g.as_ptr());
        let fit = tile_fit(&mut mvt, opts).unwrap_or(f64::INFINITY);
        end_pass(traced, subset.len(), 0, &mvt);
        #[cfg(test)]
        note_gzip(gzip_before, &mvt);
        if fit >= 1.0 {
            let (polygons, vertices) = subset
                .iter()
                .fold((0, 0), |(p, v), f| (p + f.polygons, v + f.vertices));
            tally.shed += total - polygons;
            tally.polygons = polygons;
            tally.vertices = vertices;
            return TileMvt {
                oversized: fitted.oversized,
                valve: ValveTally {
                    passes: fitted.valve.passes + pass,
                    ..fitted.valve
                },
                ..mvt
            };
        }
        // Shed the fill's share of the overrun, with a margin: the kept
        // fill's bytes, less what the whole tile is over by.
        let fill_bytes = mvt.data.len().saturating_sub(fitted.data.len()).max(1) as f64;
        let over = mvt.data.len() as f64 * (1.0 - fit);
        let share = ((fill_bytes - over) / fill_bytes * 0.9).max(0.0);
        let budget = subset.iter().map(|f| f.cmds.len()).sum::<usize>() as f64 * share;
        let mut used = 0usize;
        let next = by_area[..keep]
            .iter()
            .take_while(|&&i| {
                used += fill[i].cmds.len();
                used as f64 <= budget
            })
            .count();
        keep = next.min(keep - 1);
        if keep == 0 {
            break;
        }
    }
    // None of the fill fit: the tile goes without, but its encodes count.
    fitted.valve.passes += tried;
    no_fill(tally, fitted)
}

/// #768: whether the export scan predicts valve floors: under
/// `--valve-scope smooth` or `zoom`, with a cap in force.
pub(crate) fn valve_predicts(opts: &ExportOptions) -> bool {
    opts.valve_scope != ValveScope::Tile && opts.has_tile_size_cap()
}

/// Whether the size valve can merge anything: [`SizeValve::Merge`] with a
/// size limit in force. Otherwise no gap is ever compared, and the read
/// skips measuring them (#745).
pub(super) fn valve_merges(opts: &ExportOptions) -> bool {
    opts.size_valve == SizeValve::Merge && opts.has_tile_size_cap()
}

/// Whether every member has at most one coordinate: a tile of points (or of
/// polygons collapsed to centroid points, the #259 dot-fill recipe), where
/// the two date-line copies of one point count as one ([`draws_one_point`]).
pub(super) fn is_point_like<M: TileFeature>(members: &[M]) -> bool {
    members.iter().all(|m| match m.own_geometry() {
        Geometry::MultiPoint(mp) => draws_one_point(mp.0.iter().map(|p| (p.x(), p.y())), WORLD),
        _ => m.coords_count() <= 1,
    })
}

/// Whether a member's points, as `(x, y)` (world or MVT units), draw one
/// point: none or one, or the pair [`join_wrapped_pieces`] makes when a
/// point within the buffer of the date line reaches a z0 tile twice (#342).
/// The two copies share a y and lie one `world` width apart, the
/// shift [`wrap_shifts`] gave the copy.
pub(crate) fn draws_one_point<T>(mut points: impl Iterator<Item = (T, T)>, world: T) -> bool
where
    T: Copy + PartialEq + std::ops::Add<Output = T> + std::ops::Sub<Output = T>,
{
    match (points.next(), points.next(), points.next()) {
        (_, None, _) => true,
        (Some((ax, ay)), Some((bx, by)), None) => {
            ay == by
                && (bx == ax - world || bx == ax + world || ax == bx - world || ax == bx + world)
        }
        _ => false,
    }
}

/// The share of a tile that fits its size limits: the smallest
/// `limit / size` over the limits in force, so `>= 1.0` fits (infinite with
/// no limit). Compresses the tile only when a compressed limit is set, and
/// keeps the bytes for the writer. Reuses gzip only while the raw data is
/// unchanged; `TileData` invalidates it on every mutable raw-buffer access.
/// Both currently active limits are recomputed even on a cache hit.
pub(super) fn tile_fit(mvt: &mut TileMvt, opts: &ExportOptions) -> Result<f64, ExportError> {
    check_mlt(mvt)?;
    let mut fit = f64::INFINITY;
    if let Some(limit) = opts.tile_size_limit.filter(|&l| l > 0) {
        fit = fit.min(limit as f64 / mvt.data.len() as f64);
    }
    if let Some(limit) = opts.compressed_tile_size_limit.filter(|&l| l > 0) {
        let gz = mvt.data.gzipped(&mvt.gzip_cache)?;
        fit = fit.min(limit as f64 / gz.len() as f64);
    }
    Ok(fit)
}

/// The export's failure for a tile whose MVT did not convert to MLT.
pub(super) fn check_mlt(mvt: &TileMvt) -> Result<(), ExportError> {
    match &mvt.mlt_error {
        Some(message) => Err(ExportError::MltConversion {
            message: message.clone(),
        }),
        None => Ok(()),
    }
}

/// Encodes the drop valve may take before it gives up and writes the tile
/// over its limit. Each pass keeps the share of the last that fit, so a
/// tile needing more than a few is pathological.
pub(crate) const MAX_DROP_PASSES: u32 = 8;

/// How many of `keep` features the drop loops keep on cut `cut` (0-based)
/// of a tile at `fit`: the share that fits, with tippecanoe's 0.8 margin
/// from the second cut on. Without it a tile just over its cap shed a
/// sliver per pass and ran out of passes still over (#873).
pub(super) fn drop_keep(keep: usize, fit: f64, cut: u32) -> usize {
    // DIVERGENCE FROM TIPPECANOE: tile.cpp applies its 0.8 margin on the
    // first cut too. We keep the first cut as before, so a tile that fit
    // after one cut is byte-identical.
    (keep as f64 * fit * if cut == 0 { 1.0 } else { 0.8 }).floor() as usize
}

/// One grid unit per pixel on a 512-pixel tile before losing whole features.
pub(super) const MIN_VALVE_EXTENT: u32 = 512;

/// The drop valve. A point tile with a #768 drop floor, under either
/// `--size-valve`, first keeps the share of its members the floor sets
/// ([`kept_at_floor`]), before its first encode and whether or not it
/// would fit without it: the floor is how the tiles around a dense one
/// fade toward it. Then [`drop_members_to_fit`] holds the cap. The tile
/// counts as oversized when it was predicted over its cap on its own or the
/// cap made it shed more; a fit tile its neighbours' floor thinned does not.
pub(super) fn drop_to_fit(
    gzip_cache: &Arc<TileGzipCache>,
    members: &[Member],
    tb: &TileBounds,
    opts: &TileEncoding<'_>,
    fill: &[FillFeature],
    fill_tally: &mut FillTally,
    diagnostics: &crate::diagnostics::Diagnostics,
) -> TileMvt {
    if opts.floor.drop == 0 || !is_point_like(members) {
        return drop_members_to_fit(gzip_cache, members, tb, opts, fill, fill_tally, diagnostics);
    }
    let kept = kept_at_floor(members, opts.floor.drop);
    let mut mvt = drop_members_to_fit(gzip_cache, &kept, tb, opts, fill, fill_tally, diagnostics);
    let shed = members.len() - kept.len();
    mvt.valve.dropped += shed;
    mvt.oversized |= shed > 0 && opts.floor.own;
    mvt
}

/// #768: the members a point tile keeps at drop floor `floor`: the share
/// `KEEP_ALL / floor` of them (all at or under [`valve_predict::KEEP_ALL`];
/// at least one) with the best [`point_rank`]. The rank is the point's own,
/// so a larger share keeps a superset of a smaller one, and a tile and its
/// child, or two neighbours, at one share keep nearly the same points: on
/// Hilbert-sorted input each holds long runs of rows, whose bit-reversed
/// ranks spread evenly. A count, not a threshold on the rank itself: rows a
/// filter or the convert's thinning left with gaps (every odd row, say)
/// rank all above any fixed threshold, and a threshold would keep one
/// point. The size ladder after it still holds the cap when the floor kept
/// too many.
///
/// DIVERGENCE FROM TIPPECANOE: `--drop-densest-as-needed` drops below one
/// gap threshold per zoom and raises it until every tile fits, which thins
/// clusters first. Here the floor is a share per tile, predicted before any
/// encode and faded over the tiles around it ([`valve_predict::floors`]);
/// a tile still over after it is thinned by rank. `--valve-scope zoom`
/// keeps every point tile at its zoom's smallest predicted share, as
/// `--drop-fraction-as-needed` keeps one fraction a zoom.
pub(super) fn kept_at_floor(members: &[Member], floor: u64) -> Vec<&Member> {
    if floor <= valve_predict::KEEP_ALL {
        return members.iter().collect();
    }
    let keep = members.len() as u128 * u128::from(valve_predict::KEEP_ALL) / u128::from(floor);
    select_kept_by_rank(members, keep as usize, |m| m.rank)
}

/// The drop valve: while the tile is over its limit, keep a proportional
/// count of members and re-encode. `select_kept_members` decides which
/// survive.
///
/// Before #745 this was a single pass that never re-measured, and a tile
/// whose survivors still encoded too big was written over its limit (45 of
/// 1,286 tiles on the FTW Moldova benchmark). The first pass is unchanged,
/// so a tile that fit after one pass is byte-identical to before.
pub(super) fn drop_members_to_fit<M: TileFeature + std::borrow::Borrow<Member>>(
    gzip_cache: &Arc<TileGzipCache>,
    members: &[M],
    tb: &TileBounds,
    opts: &TileEncoding<'_>,
    fill: &[FillFeature],
    fill_tally: &mut FillTally,
    diagnostics: &crate::diagnostics::Diagnostics,
) -> TileMvt {
    let layers = opts.layers;
    let traced = trace_pass("drop", 1, members.len() as u64);
    let (full, mut fit) = fit_pass(traced, opts, (members.len(), 0), || {
        build_tile_layers(gzip_cache, layers, members, tb, opts, &[], diagnostics)
    });
    if fit >= 1.0 || members.len() <= 1 {
        // One encode, as the merge valve counts a tile that fits at once.
        let fitted = TileMvt {
            valve: ValveTally {
                passes: 1,
                over_limit: usize::from(fit < 1.0),
                ..ValveTally::default()
            },
            ..full
        };
        return with_fill(fitted, opts, fill, fill_tally, |f| {
            build_tile_layers(gzip_cache, layers, members, tb, opts, f, diagnostics)
        });
    }
    // Later passes need only the original size for the warning.
    let full_bytes = full.data.len();
    drop(full);
    let mut keep = members.len();
    let mut passes = 1u32;
    loop {
        passes += 1;
        keep = drop_keep(keep, fit, passes - 2).clamp(1, keep.saturating_sub(1).max(1));
        let traced = trace_pass("drop", passes, keep as u64);
        let kept = shed_to_fit(members, keep, opts);
        let (shed, shed_fit) = fit_pass(traced, opts, (kept.len(), 0), || {
            build_tile_layers(gzip_cache, layers, &kept, tb, opts, &[], diagnostics)
        });
        fit = shed_fit;
        if fit >= 1.0 || keep <= 1 || passes >= MAX_DROP_PASSES {
            log::debug!(target: LOG_TARGET,
                "oversized tile ({} bytes): dropped {} of {} features ({passes} encodes){}",
                full_bytes,
                members.len() - keep,
                members.len(),
                if fit < 1.0 {
                    "; still over the limit"
                } else {
                    ""
                },
            );
            let fitted = TileMvt {
                oversized: true,
                valve: ValveTally {
                    dropped: members.len() - keep,
                    passes,
                    over_limit: usize::from(fit < 1.0),
                    ..ValveTally::default()
                },
                ..shed
            };
            return with_fill(fitted, opts, fill, fill_tally, |f| {
                build_tile_layers(gzip_cache, layers, &kept, tb, opts, f, diagnostics)
            });
        }
    }
}

/// `opts` for a tile that [`Drawn`] drew on the grid of `extent`. A reduced
/// grid is written on one twice as fine
/// ([`EncodedFeatureGeometry::between_lines`]), but for the coarsest: that is
/// the last resort, for size alone.
fn at_extent(opts: &ExportOptions, extent: u32) -> std::borrow::Cow<'_, ExportOptions> {
    if extent == opts.extent {
        return std::borrow::Cow::Borrowed(opts);
    }
    let mut reduced = opts.clone();
    reduced.extent = if extent / 2 < MIN_VALVE_EXTENT {
        extent
    } else {
        2 * extent
    };
    std::borrow::Cow::Owned(reduced)
}

/// Of its limit, the size a merge pass aims a tile at.
const AIM: f64 = 0.96;

/// The size, in limits, above which a collected tile goes to half the grid
/// with its first merge. Measured on 309 tiles of four datasets: above it the
/// bytes saved keep more outlines than the grid loses, below 1.3 they do not.
const HALVE_ABOVE: f64 = 1.45;

/// How much smaller half the grid makes a tile that also merges.
const HALVE_SAVES: f64 = 1.55;

/// Between two merges the size of a tile follows this power of the vertices
/// it was to keep, until two passes give a better one: merging also saves
/// what a ring costs, and borders whose two sides differ a little.
const VERTEX_POWER: f64 = 1.6;

/// How much worse outlines compress than attributes: medians of 0.5 to 1.8 on
/// the tiles of six datasets.
const OUTLINE_GZIP: f64 = 1.36;

/// The share of its features a tile may keep, if outlines stay as they are
/// and each feature has its share of the attributes. Also the share of its
/// outlines, if attributes stay.
pub(super) fn parts_fit(mvt: &mut TileMvt, opts: &ExportOptions) -> (f64, f64) {
    let share = |limit: Option<usize>, size: usize, outlines: f64| match limit {
        Some(limit) if limit > 0 && size > limit => {
            let fits = AIM * limit as f64 / size as f64;
            let of = |rest: f64, part: f64| (fits - rest) / part.max(f64::EPSILON);
            (of(outlines, 1.0 - outlines), of(1.0 - outlines, outlines))
        }
        _ => (1.0, 1.0),
    };
    let raw = share(opts.tile_size_limit, mvt.data.len(), mvt.outline_share);
    let gzip = mvt.data.gzipped(&mvt.gzip_cache).map_or(0, |gz| gz.len());
    let outlines = mvt.outline_share * OUTLINE_GZIP;
    let outlines = outlines / (outlines + 1.0 - mvt.outline_share);
    let gzip = share(opts.compressed_tile_size_limit, gzip, outlines);
    (raw.0.min(gzip.0), raw.1.min(gzip.1))
}

/// Half the grid costs a tile less than merging does where merging takes this
/// share of the borders it can erase, for each limit's worth of size. The grid
/// after that is a pixel wide, so it is left for when most borders would go.
const BORDERS_FOR_HALF: f64 = 0.22;
const BORDERS_FOR_QUARTER: f64 = 0.43;

/// What a tile's fourth encode aims for, in place of [`AIM`]: it should be the
/// last.
const AIM_LAST: f64 = 0.95;

/// What the first merge on a coarser grid aims for: it saves some 4% less than
/// [`VERTEX_POWER`] says, and a tile that misses may go to a coarser one yet.
const AIM_COARSER: f64 = 0.92;

/// The share of its features a tile may keep, from what collecting some of
/// them saved: the features and size of the pass before, and of this one.
fn collected_fit((more, over): (f64, f64), (left, size): (f64, f64)) -> f64 {
    if more <= left {
        return 0.0;
    }
    1.0 - (size - AIM) * (more - left) / (over - size).max(f64::EPSILON) / left
}

/// What the encode after `passes` others aims for, if the last one merged at
/// `mingap`.
fn aim_of(mingap: u64, passes: u32, coarser: bool) -> f64 {
    match (mingap, passes) {
        (1.., 3..) => AIM_LAST,
        _ if coarser => AIM_COARSER,
        _ => AIM,
    }
}

/// The grid of the next merge, and the size of the tile on it. Far over its
/// limit, it goes to half the full grid: that is still finer than a pixel, and
/// saves a third more.
fn grid_of_merge(grid: u32, size: f64, full_grid: bool) -> (u32, f64) {
    if full_grid && size > HALVE_ABOVE && grid / 2 >= MIN_VALVE_EXTENT {
        (grid / 2, size / HALVE_SAVES)
    } else {
        (grid, size)
    }
}

/// How many more passes a stalling tile may need, at the rate its last pass
/// shrank it, before [`merge_lines`] joins everything (#758).
const MAX_PROJECTED_PASSES: f64 = 4.0;

/// Whether a pass from the fit `prev_fit` to `fit` was too small for the tile
/// to fit within [`MAX_PROJECTED_PASSES`] more.
fn stalled(prev_fit: f64, fit: f64) -> bool {
    let rate = fit / prev_fit;
    rate <= 1.0 || libm::log(1.0 / fit) / libm::log(rate) > MAX_PROJECTED_PASSES
}

/// Join the lines of a tile without polygons until it fits or all are joined.
/// That erases nothing but tags, so the threshold rises by the share of the
/// features that fits, as tippecanoe's `mingap_fraction` does: with a 20%
/// margin, and never keeping more than 80%.
///
/// DIVERGENCE FROM TIPPECANOE: a tile that stalls twice in a row joins
/// everything at once (#758).
fn merge_lines<'a>(
    mut pass: ValvePass<'a>,
    partners: &coalesce_valve::Partners,
    mut run: impl FnMut(u64) -> ValvePass<'a>,
) -> ValvePass<'a> {
    let gaps = partners.sorted_gaps();
    let joined = |mingap| gaps.partition_point(|&gap| gap < mingap);
    let mut keep = 1.0 - joined(pass.level.mingap) as f64 / gaps.len().max(1) as f64;
    let mut stalls = 0;
    while pass.size > 1.0 {
        let (fit, mingap) = (1.0 / pass.size, pass.level.mingap);
        keep = match stalls {
            0 | 1 => (keep * fit * 0.8).min(0.8),
            _ => 0.0,
        };
        let quantile = (gaps.len().saturating_sub(1) as f64 * (1.0 - keep)) as usize;
        let Some(&gap) = gaps.get(quantile.max(joined(mingap))) else {
            break;
        };
        // The tile is freed before the next is built.
        drop(pass);
        pass = run(gap + 1);
        stalls = match stalled(fit, 1.0 / pass.size) {
            true => stalls + 1,
            false => 0,
        };
    }
    pass
}

/// #768: the level `--valve-scope smooth` starts a tile at.
fn floor_level(
    ordered: &[&Member],
    opts: &TileEncoding<'_>,
    polygons: impl Fn() -> bool,
    collect: impl Fn(usize) -> coalesce_valve::Level,
) -> coalesce_valve::Level {
    match opts.floor.merge {
        0 => coalesce_valve::Level::default(),
        mingap if !polygons() => coalesce_valve::Level { keep: None, mingap },
        floor => {
            let saves = coalesce_valve::Partners::floor(ordered, floor);
            let all = opts.floor.own && saves > ordered.len() / 4 * 3;
            collect(if all { 0 } else { ordered.len() - saves })
        }
    }
}

fn borders_for_coarser(full_grid: bool) -> f64 {
    if full_grid {
        BORDERS_FOR_HALF
    } else {
        BORDERS_FOR_QUARTER
    }
}

/// One encode of a tile by the merge valve.
struct ValvePass<'a> {
    extent: u32,
    level: coalesce_valve::Level,
    merged: Vec<coalesce_valve::Merged<'a>>,
    /// The fewest features collecting could leave.
    least: usize,
    /// What it drew, if it merged.
    drawn: Option<Drawn>,
    mvt: TileMvt,
    /// Its size in limits: up to 1 fits.
    size: f64,
}

impl ValvePass<'_> {
    /// What it drew, all the next pass needs of it.
    fn into_drawn(self) -> Option<Drawn> {
        self.drawn
    }
}

/// The features one valve pass drew, by their kept member (#922). The next
/// pass unions them instead of their sources: it works on what still shows,
/// so each pass costs less than the one before, however many features the
/// tile began with.
pub(super) struct Drawn {
    /// Kept members, ascending.
    kept: Vec<usize>,
    geometry: crate::mvt::Packed,
    extent: u32,
}

impl Drawn {
    /// Collect `merged`, which it drew, by the boxes it drew them in.
    pub(super) fn collect<'b>(
        &self,
        merged: Vec<coalesce_valve::Merged<'b>>,
        keep: (usize, usize),
    ) -> (Vec<coalesce_valve::Merged<'b>>, usize) {
        let boxes: Vec<_> = self.geometry.iter().map(|g| g.drawn_box()).collect();
        let mut touching = crate::mvt::Touching::new(&self.geometry);
        let touch = |a, b| touching.touch(a, b);
        coalesce_valve::collect_apart(merged, &boxes, touch, self.extent, keep)
    }

    /// [`crate::mvt::vertices_by_place`], by kept member.
    fn vertices(&self) -> Vec<((i32, i32), u32)> {
        let names = self.kept.iter().map(|&i| i as u32);
        crate::mvt::vertices_by_place(names.zip(self.geometry.iter()))
    }

    fn get(&self, kept: usize) -> Option<EncodedFeatureGeometry> {
        let i = self.kept.binary_search(&kept).ok()?;
        Some(self.geometry.get(i))
    }

    /// `m`, for a tile written at `extent`.
    pub(super) fn of(&self, m: &coalesce_valve::Merged<'_>, extent: u32) -> EncodedFeatureGeometry {
        // Alone it may be a collection of several kinds; those never merge.
        let all = match m.members[..] {
            [i] => self.get(i).unwrap_or(EncodedFeatureGeometry::Unencodable),
            _ => {
                EncodedFeatureGeometry::collect_drawn(m.members.iter().filter_map(|&i| self.get(i)))
            }
        };
        if extent == self.extent {
            all
        } else {
            all.between_lines()
        }
    }

    /// Draw `merged`, each from the features of `last` it is made of. The
    /// threshold only rises, so those are whole.
    pub(super) fn draw<'b>(
        last: Option<&Self>,
        merged: &[impl std::borrow::Borrow<coalesce_valve::Merged<'b>> + Sync],
        (tb, extent): (&TileBounds, u32),
        diagnostics: &crate::diagnostics::Diagnostics,
    ) -> Self {
        let from = last.map_or(extent, |l| l.extent);
        let outlines = last
            .filter(|_| from != extent)
            .map(|last| crate::mvt::Outlines::of(&last.geometry, from));
        let one = |m: &coalesce_valve::Merged<'_>| {
            let Some(last) = last else {
                return m.encode(tb, extent, diagnostics);
            };
            let members = m.near_first();
            let mut parts = members.into_iter().filter_map(|i| last.get(i));
            let first = parts.next().expect("every kept feature is drawn");
            let mut parts = parts.peekable();
            if parts.peek().is_none() && from == extent {
                return first;
            }
            if !m.is_polygon() {
                return m.encode(tb, extent, diagnostics);
            }
            EncodedFeatureGeometry::merge_drawn(
                std::iter::once(first).chain(parts),
                (from, extent),
                outlines.as_ref(),
                diagnostics,
            )
        };
        let mut geometry = crate::mvt::Packed::default();
        for some in merged.chunks(4096) {
            let drawn = crate::tile_trace::wait("draw", |site| {
                crate::owner_map::owner_map(some, |m| {
                    site.body(|| crate::tile_trace::stage(Stage::EncodeGeom, || one(m.borrow())))
                })
            });
            drawn.iter().for_each(|g| geometry.push(g));
        }
        Self {
            kept: merged.iter().map(|m| m.borrow().members[0]).collect(),
            geometry: geometry.finish(),
            extent,
        }
    }
}

/// The merge valve (#745): collect the members of a tile over its limit, then
/// dissolve near ones and draw on a coarser grid until it fits. See
/// [`coalesce_valve`].
///
/// No pass but the first starts from the source (#922). Groups only grow
/// with the threshold, so a pass unions what the last one drew
/// ([`EncodedFeatureGeometry::merge_drawn`]): its work is bounded by what the
/// tile shows, not by the features under it. The next threshold comes from the
/// vertices that pass drew ([`coalesce_valve::Partners::for_vertices`]).
///
/// A tile under its limit is encoded exactly as [`drop_to_fit`] would. When
/// the threshold cannot rise any further and the tile is still over, the
/// unmerged features are dropped, smallest first. Then halve the extent to
/// 512 before dropping merged features, smallest first. Only a lone feature
/// that still exceeds the cap can be written over it, with a warning.
#[expect(
    clippy::too_many_lines,
    reason = "the search and its fallback share the tile's state"
)]
pub(super) fn merge_to_fit(
    gzip_cache: &Arc<TileGzipCache>,
    members: &mut [Member],
    tb: &TileBounds,
    opts: &TileEncoding<'_>,
    fill: &[FillFeature],
    fill_tally: &mut FillTally,
    diagnostics: &crate::diagnostics::Diagnostics,
) -> TileMvt {
    let layers = opts.layers;
    // The floor's gaps run in the input's order; `--feature-order` sorted the
    // tile by a column instead.
    let sort = !matches!(opts.feature_order, FeatureOrder::Input);
    let source = coalesce_valve::Source::take(members, sort);
    let mut ordered: Vec<&Member> = members.iter().collect();
    if sort {
        ordered.sort_unstable_by_key(|m| m.seq);
    }
    // Every pass keeps targets from `ordered`. Restricting this global
    // stable order to those targets gives the same two stable sorts, without
    // repeating the comparisons after each merge or drop.
    let mut draw_indices: Vec<usize> = (0..ordered.len()).collect();
    #[cfg(test)]
    crate::valve_counter::draw_sort(draw_indices.len());
    draw_indices.sort_by_key(|&i| ordered[i].seq);
    if let FeatureOrder::Column { name, descending } = &opts.feature_order {
        #[cfg(test)]
        crate::valve_counter::draw_sort(draw_indices.len());
        draw_indices
            .sort_by(|&a, &b| compare_by_feature_order(ordered[a], ordered[b], name, *descending));
    }
    let mut draw_rank = vec![0; ordered.len()];
    for (rank, i) in draw_indices.into_iter().enumerate() {
        draw_rank[i] = rank;
    }
    // Store positions rather than references: each pass owns new merged
    // features, but the tile-sized scratch buffer survives every pass.
    let mut ranked = vec![None; ordered.len()];
    let mut draw_order = |feats: &mut Vec<&coalesce_valve::Merged<'_>>| {
        for (i, m) in feats.iter().enumerate() {
            ranked[draw_rank[m.members[0]]] = Some(i);
        }
        let mut dest = 0;
        for rank in 0..ranked.len() {
            let Some(src) = ranked[rank].take() else {
                continue;
            };
            if src != dest {
                // The feature displaced from `dest` now lives at `src`.
                ranked[draw_rank[feats[dest].members[0]]] = Some(src);
                feats.swap(dest, src);
            }
            dest += 1;
        }
    };
    let build = |feats: &[&coalesce_valve::Merged<'_>],
                 opts: &ExportOptions,
                 drawn: Option<&Drawn>,
                 fill: &[&FillFeature]| match drawn {
        None => build_tile_layers(gzip_cache, layers, feats, tb, opts, fill, diagnostics),
        Some(drawn) => build_tile_layers_with(gzip_cache, layers, feats, opts, fill, |m| {
            drawn.of(m, opts.extent)
        }),
    };
    // Most tiles fit at once, with nothing to merge and no partner to find.
    let polygons =
        std::cell::LazyCell::new(|| ordered.iter().any(|m| coalesce_valve::is_polygon(m)));
    let partners = std::cell::LazyCell::new(|| match *polygons {
        true => coalesce_valve::Partners::of(&ordered),
        false => coalesce_valve::Partners::in_order(&ordered),
    });
    let count = std::cell::Cell::new(0u32);
    let limits = [opts.tile_size_limit, opts.compressed_tile_size_limit];
    let limit = limits.into_iter().flatten().filter(|&l| l > 0).min();
    let few = |extent: u32| match extent < opts.extent.div_ceil(2) {
        // Dropping features is next: all that can go into one does.
        true => 0,
        false => coalesce_valve::few(limit.unwrap_or(0), ordered.len()),
    };
    // One pass, drawn from the features of the one before it.
    let mut run = |kind, extent, mut level: coalesce_valve::Level, last: Option<Drawn>| {
        let reduced = at_extent(opts, extent);
        let opts = reduced.as_ref();
        count.set(count.get() + 1);
        let traced = trace_pass(kind, count.get(), level.mingap);
        let mut merged = crate::tile_trace::stage(Stage::Coalesce, || {
            let partners = (level.mingap > 0).then(|| &*partners);
            coalesce_valve::coalesce_members(&ordered, partners, level.mingap)
        });
        merged.iter_mut().for_each(|m| m.source = source.as_ref());
        let (mut drawn, mut least) = (None, 0);
        if let Some(keep) = level.keep {
            let grid = (tb, extent);
            let units = Drawn::draw(last.as_ref(), &merged, grid, diagnostics);
            drop(last);
            source.iter().for_each(coalesce_valve::Source::release);
            (merged, least) = units.collect(merged, (keep, few(extent)));
            if merged.len() > keep {
                // That was all it can.
                level.keep = Some(0);
            }
            drawn = Some(units);
        }
        let mut feats: Vec<&coalesce_valve::Merged<'_>> = merged.iter().collect();
        draw_order(&mut feats);
        let merges = ordered.len() - merged.len();
        let (mvt, fit) = fit_pass(traced, opts, (feats.len(), merges), || {
            build(&feats, opts, drawn.as_ref(), &[])
        });
        ValvePass {
            extent,
            level,
            merged,
            least,
            drawn,
            mvt,
            size: 1.0 / fit,
        }
    };
    // Collecting erases nothing, so all of that comes before any dissolving.
    let collect = |keep: usize| coalesce_valve::Level {
        keep: Some(keep),
        mingap: 0,
    };
    let floor = floor_level(&ordered, opts, || *polygons, collect);
    let mut pass = run("merge", opts.extent, floor, None);
    if pass.size > 1.0 && !*polygons {
        pass = merge_lines(pass, &partners, |mingap| {
            let level = coalesce_valve::Level { keep: None, mingap };
            run("merge", opts.extent, level, None)
        });
    }
    let mut power = VERTEX_POWER;
    // Features and size of the pass before this one, if all it did was to
    // collect: the two tell what a feature costs.
    let mut before: Option<(f64, f64)> = None;
    // Real tiles take 4. A threshold that creeps up ends here, and features
    // are dropped instead.
    let most_passes = 8 + (opts.extent / MIN_VALVE_EXTENT).max(1).ilog2();
    while pass.size > 1.0 && *polygons && count.get() < most_passes && !partners.is_empty() {
        let (size, last, grid) = (pass.size, pass.level, pass.extent);
        let left = pass.merged.len() as f64;
        let fit = match before {
            Some(before) => collected_fit(before, (left, size)),
            None => parts_fit(&mut pass.mvt, opts).0,
        };
        // Collected further apart where that alone may do, before any border
        // goes.
        let keep = (left * fit).max(0.0) as usize;
        let further = last.mingap == 0 && count.get() < 4 && pass.least <= keep;
        let much_left = 4 * pass.merged.len() > 5 * few(grid).max(pass.least);
        if last.keep.is_none() || further || last.keep != Some(0) && much_left {
            before = Some((left, size));
            let level = collect(keep);
            let drawn = pass.into_drawn();
            pass = run("merge", grid, level, drawn);
            continue;
        }
        let last = coalesce_valve::Level {
            keep: Some(0),
            ..last
        };
        let drawn = match &pass.drawn {
            Some(drawn) if last.mingap != coalesce_valve::GAP_NONE => drawn,
            _ => break,
        };
        let (mut extent, over) = grid_of_merge(grid, size, grid == opts.extent);
        let aim = aim_of(last.mingap, count.get(), extent < opts.extent);
        let fraction = libm::pow((aim / over).min(1.0), 1.0 / power);
        let (threshold, of_borders) = partners.for_vertices(&drawn.vertices(), fraction);
        let mut level = coalesce_valve::Level {
            mingap: threshold.max(last.mingap),
            ..last
        };
        // Where few neighbours share a border, merging would erase too many of
        // those that do: a coarser grid shows less.
        let coarser = grid > 2 * MIN_VALVE_EXTENT
            && of_borders > over * borders_for_coarser(grid == opts.extent);
        let no_borders = of_borders.is_infinite();
        // No coarser grid helps a tile whose attributes alone are too much.
        let attributes = no_borders && parts_fit(&mut pass.mvt, opts).1 <= 0.0;
        if attributes {
            extent = grid;
        }
        if coarser || no_borders || (level == last && extent == grid) {
            if grid / 2 >= MIN_VALVE_EXTENT && !attributes {
                (extent, level) = (grid / 2, last);
            } else if no_borders && fit <= 0.0 && !pass.merged.iter().any(|m| m.is_line()) {
                // One feature's tags would not make it fit either, and of one
                // feature nothing could be dropped. Lines all join instead,
                // since that keeps them.
                break;
            } else {
                level.mingap = coalesce_valve::GAP_NONE;
            }
        }
        before = None;
        let kind = if extent < grid { "halve" } else { "merge" };
        // The tile is freed first: the next is built from what this one drew.
        let drawn = pass.into_drawn();
        pass = run(kind, extent, level, drawn);
        if extent == grid && fraction < 1.0 {
            power = (libm::log(pass.size / size) / libm::log(fraction)).clamp(0.5, 3.0);
        }
    }
    let over = match pass {
        over if over.size > 1.0 => over,
        ValvePass {
            extent,
            level,
            merged,
            drawn,
            mvt,
            ..
        } => {
            let absorbed = ordered.len() - merged.len();
            let passes = count.get();
            let fitted = TileMvt {
                // #768: a floored first pass that merged acted as the valve
                // when the tile was predicted over on its own; a fit tile
                // its neighbours' floor merged is not oversized.
                oversized: passes > 1 || (absorbed > 0 && opts.floor.own),
                valve: ValveTally {
                    merged: absorbed,
                    passes,
                    mingap: level.mingap,
                    reduced_extent: (extent < opts.extent).then_some(extent),
                    ..ValveTally::default()
                },
                ..mvt
            };
            let mut feats: Vec<&coalesce_valve::Merged<'_>> = merged.iter().collect();
            draw_order(&mut feats);
            let mut fitted = with_fill(fitted, opts, fill, fill_tally, |f| {
                build(&feats, opts, drawn.as_ref(), f)
            });
            if absorbed > 0 && opts.feature_id.is_some() {
                account_merged_sources(&merged, &feats, &ordered, &mut fitted);
            }
            return fitted;
        }
    };
    // Merged as far as the gaps allow and still over.
    // DIVERGENCE FROM TIPPECANOE: tippecanoe exits ("Can't increase
    // feature gap threshold further"); we finish the tile.
    let ValvePass {
        extent,
        level,
        merged,
        mut drawn,
        mvt,
        size,
        ..
    } = over;
    let reduced = at_extent(opts, extent);
    let mut passes = count.get();
    let absorbed = ordered.len() - merged.len();
    let mut feats: Vec<&coalesce_valve::Merged<'_>> = merged.iter().collect();
    draw_order(&mut feats);
    let (whole, single): (Vec<_>, Vec<_>) = feats.iter().copied().partition(|m| m.absorbed > 0);
    let mut kept = feats;
    let mut dropped = 0;
    let mut out = mvt;
    let mut fit = 1.0 / size;
    if !single.is_empty() {
        // Drop unmerged features until it fits: fewest vertices first,
        // points thinned evenly (`select_kept_members`).
        // With merged features in the tile, every single may go before
        // merged coverage is touched; alone, the largest single stays.
        let min_keep = usize::from(whole.is_empty());
        let mut keep = single.len();
        for cut in 0..MAX_DROP_PASSES {
            // Nothing left to drop: go straight to the backstop.
            if keep <= min_keep {
                break;
            }
            keep = drop_keep(keep, fit, cut).min(keep - 1).max(min_keep);
            kept = whole.clone();
            if keep > 0 {
                kept.extend(select_kept_members(&single, keep).into_iter().copied());
            }
            draw_order(&mut kept);
            passes += 1;
            let traced = trace_pass("drop", passes, keep as u64);
            // The previous bytes cannot be returned after dropping more
            // features. Release them before building their replacement.
            drop(out);
            (out, fit) = fit_pass(traced, opts, (kept.len(), 0), || {
                build(&kept, &reduced, drawn.as_ref(), &[])
            });
            if fit >= 1.0 || keep == 0 {
                break;
            }
        }
        // The cuts ran out with singles left beside merged features: the
        // rest go too, before the extent drops or a merge is touched.
        if fit < 1.0 && !whole.is_empty() && kept.len() > whole.len() {
            kept = whole.clone();
            draw_order(&mut kept);
            passes += 1;
            let traced = trace_pass("drop", passes, kept.len() as u64);
            drop(out);
            (out, fit) = fit_pass(traced, opts, (kept.len(), 0), || {
                build(&kept, &reduced, drawn.as_ref(), &[])
            });
        }
        dropped = single.len() - (kept.len() - whole.len());
    }
    let mut tally = ValveTally {
        dropped,
        passes,
        over_limit: usize::from(fit < 1.0),
        merged: absorbed,
        mingap: level.mingap,
        reduced_extent: (extent < opts.extent).then_some(extent),
        ..ValveTally::default()
    };
    if fit < 1.0 {
        out = reduce_merged_to_fit(
            gzip_cache,
            &mut kept,
            (tb, extent, &mut drawn),
            (opts, opts.layers),
            diagnostics,
            out,
            &mut tally,
        );
    }
    log::debug!(target: LOG_TARGET,
        "oversized tile: merged {absorbed} of {} features and dropped {} sources \
         ({} merged features carrying {} sources){}",
        ordered.len(),
        tally.dropped,
        tally.dropped_merged,
        tally.dropped_merged_sources,
        if tally.over_limit > 0 {
            "; single remaining feature still over the limit, written as is"
        } else {
            ""
        },
    );
    let fitted = TileMvt {
        oversized: true,
        valve: tally,
        ..out
    };
    let mut fitted = with_fill(fitted, opts, fill, fill_tally, |f| {
        build(&kept, &reduced, drawn.as_ref(), f)
    });
    if opts.feature_id.is_some() {
        account_merged_sources(&merged, &kept, &ordered, &mut fitted);
    }
    fitted
}

/// Re-encode the exhausted merge valve's survivors on coarser grids, then
/// drop whole features at the floor. Only a lone feature may stay over.
pub(super) fn reduce_merged_to_fit(
    gzip_cache: &Arc<TileGzipCache>,
    kept: &mut Vec<&coalesce_valve::Merged<'_>>,
    (tb, extent, drawn): (&TileBounds, u32, &mut Option<Drawn>),
    (opts, layers): (&ExportOptions, &[JoinedLayer]),
    diagnostics: &crate::diagnostics::Diagnostics,
    mut out: TileMvt,
    tally: &mut ValveTally,
) -> TileMvt {
    // DIVERGENCE FROM TIPPECANOE: tile.cpp:2946 exits when coalescing
    // exhausts gaps. Its detail loop (3031) runs only without an as-needed
    // strategy and reaches 128. We reduce detail after merging, to 512,
    // then drop whole features. A lone feature still over the cap at that
    // floor is kept with a warning, without splitting it into its sources.
    let mut reduced = opts.clone();
    reduced.extent = extent;
    let encode = |kept: &[&coalesce_valve::Merged<'_>], grid: &_, drawn: Option<&Drawn>| match drawn
    {
        None => build_tile_layers(gzip_cache, layers, kept, tb, grid, &[], diagnostics),
        Some(drawn) => {
            let opts = &*at_extent(opts, drawn.extent);
            build_tile_layers_with(gzip_cache, layers, kept, opts, &[], |m| {
                drawn.of(m, opts.extent)
            })
        }
    };
    // The order they draw in.
    let order = kept.clone();
    let mut fit = tile_fit(&mut out, opts).unwrap_or(f64::INFINITY);
    // A coarser grid only moves points; a point tile is dropped as the drop
    // valve drops it.
    let points_only = kept.iter().all(|m| {
        matches!(
            m.own_geometry(),
            Geometry::Point(_) | Geometry::MultiPoint(_)
        )
    });
    while fit < 1.0 && reduced.extent > MIN_VALVE_EXTENT && !points_only {
        reduced.extent = (reduced.extent >> 1).max(MIN_VALVE_EXTENT);
        tally.passes += 1;
        let traced = trace_pass("halve", tally.passes, u64::from(reduced.extent));
        drop(out);
        (out, fit) = fit_pass(traced, &reduced, (kept.len(), 0), || {
            if let Some(last) = drawn.take() {
                kept.sort_unstable_by_key(|m| m.members[0]);
                let grid = (tb, reduced.extent);
                *drawn = Some(Drawn::draw(Some(&last), kept, grid, diagnostics));
                kept.clone_from(&order);
            }
            encode(kept, &reduced, drawn.as_ref())
        });
    }
    while fit < 1.0 && kept.len() > 1 {
        let keep = drop_keep(kept.len(), fit, 1).clamp(1, kept.len() - 1);
        let selected: HashSet<_> = select_kept_members(kept, keep)
            .iter()
            .map(|m| m.members[0])
            .collect();
        // Restrict the existing draw_order to its survivors, including
        // feature-order columns, on every encode used to measure the cap.
        kept.retain(|m| {
            if selected.contains(&m.members[0]) {
                return true;
            }
            tally.dropped += m.members.len();
            // Its absorbed sources are lost, not merged: count each once.
            tally.merged -= m.absorbed;
            if m.absorbed > 0 {
                tally.dropped_merged += 1;
                tally.dropped_merged_sources += m.members.len();
            }
            false
        });
        tally.passes += 1;
        let traced = trace_pass("drop_merged", tally.passes, kept.len() as u64);
        drop(out);
        (out, fit) = fit_pass(traced, &reduced, (kept.len(), 0), || {
            encode(kept, &reduced, drawn.as_ref())
        });
    }
    tally.over_limit = usize::from(fit < 1.0);
    tally.over_limit_merged = fit < 1.0 && kept.len() == 1 && kept[0].absorbed > 0;
    tally.reduced_extent = (reduced.extent < opts.extent).then_some(reduced.extent);
    if let Some(extent) = tally.reduced_extent {
        log::debug!(target: LOG_TARGET, "tile bounds {tb:?} drawn on a grid of {extent}");
    }
    out
}

/// The merge valve's per-source loss owner, after the final encode (including
/// fill). The encoder tracks targets; propagate their encode losses to absorbed
/// sources, otherwise classify kept merges as merged and dropped features'
/// sources as valve-dropped, whether or not the backstop ran.
pub(super) fn account_merged_sources(
    merged: &[coalesce_valve::Merged<'_>],
    kept: &[&coalesce_valve::Merged<'_>],
    ordered: &[&Member],
    out: &mut TileMvt,
) {
    use crate::diagnostics::SourceLossCause;
    let retained: HashSet<_> = kept.iter().map(|m| m.members[0]).collect();
    let losses: HashMap<_, _> = out.source_losses.iter().copied().collect();
    for m in merged {
        let retained = retained.contains(&m.members[0]);
        let cause = if retained {
            losses
                .get(&m.target.seq)
                .copied()
                .unwrap_or(SourceLossCause::Merged)
        } else {
            SourceLossCause::ValveDropped
        };
        for &i in &m.members[usize::from(retained)..] {
            out.source_losses.push((ordered[i].seq, cause));
        }
    }
}

/// The survivors of the oversized-tile valve, **in the order they are drawn**.
///
/// Two separate decisions, deliberately kept apart: [`select_kept_members`]
/// decides *which* features survive, ranking sized geometry by vertex count;
/// this then restores the caller's draw order over them. Emitting the
/// selection ranking as the draw order would silently override a pinned
/// `--feature-order` — and only on oversized tiles, i.e. exactly the dense
/// ones a caller pins an order for. The default [`FeatureOrder::Input`] keeps
/// the vertex-count order, which is the pre-#280 behaviour and byte-identical
/// to it.
pub(super) fn shed_to_fit<'a, M: TileFeature + std::borrow::Borrow<Member>>(
    members: &'a [M],
    keep: usize,
    opts: &ExportOptions,
) -> Vec<&'a M> {
    let mut kept = select_kept_members(members, keep);
    if let FeatureOrder::Column { name, descending } = &opts.feature_order {
        kept.sort_by(|a, b| {
            compare_by_feature_order((*a).borrow(), (*b).borrow(), name, *descending)
        });
    }
    kept
}

/// Choose which `keep` of `members` survive the oversized-tile drop pass.
///
/// * **Sized geometries** (lines / polygons): keep the `keep` largest by
///   coordinate count ([`select_kept_by_size`]). The biggest features carry
///   the tile's visual signal; this is the pre-#280 behaviour and is
///   byte-identical to it.
/// * **Point-dominated tiles** (every member ≤ 1 coordinate — the #259 dot-fill
///   recipe collapses dense polygons to centroid points): vertex count carries
///   no signal, so keep the `keep` best-ranked points ([`select_kept_by_rank`],
///   [`point_rank`]). The rank belongs to the point, not the tile, so a point
///   a tile keeps is kept by its child tiles too when they keep as large a
///   share, and neighbouring tiles agree across their edge (#768). A stride
///   counted from each tile's own first member replaced ~95% of the visible
///   points from z3 to z4 on France points; tippecanoe replaces none.
///
/// `keep` is clamped to `1..=members.len()`.
pub(super) fn select_kept_members<M: TileFeature>(members: &[M], keep: usize) -> Vec<&M> {
    if is_point_like(members) {
        select_kept_by_rank(members, keep, TileFeature::rank)
    } else {
        select_kept_by_size(members, keep, TileFeature::coords_count)
    }
}

/// A point's fixed thinning rank (#768): its input row, bit-reversed. Keeping
/// the points ranked below a share of `2^64` keeps a van der Corput
/// subsequence of the input: every 2nd row, then every 4th, and so on, with
/// one phase for the whole dataset. Hilbert-sorted input (the input
/// contract, `gpio sort hilbert`) puts each tile's points in long runs of
/// rows, so the survivors spread evenly over the tile, a larger share keeps
/// a superset of a smaller one, and two tiles at one share keep the same
/// points along their shared edge. The input row, unlike the overview row,
/// is the same in every shard.
pub(crate) fn point_rank(input_row: u64) -> u64 {
    input_row.reverse_bits()
}

/// The `keep` members of lowest `rank`, in member order (ties by position).
/// `keep` is clamped to `1..=members.len()`.
pub(crate) fn select_kept_by_rank<M>(
    members: &[M],
    keep: usize,
    rank: impl Fn(&M) -> u64,
) -> Vec<&M> {
    let keep = keep.clamp(1, members.len().max(1));
    let mut order: Vec<(u64, usize)> = members
        .iter()
        .enumerate()
        .map(|(i, m)| (rank(m), i))
        .collect();
    if keep < order.len() {
        order.select_nth_unstable(keep - 1);
        order.truncate(keep);
    }
    let mut kept: Vec<usize> = order.into_iter().map(|(_, i)| i).collect();
    kept.sort_unstable();
    kept.into_iter().map(|i| &members[i]).collect()
}

/// The `keep` largest members by `size`, largest first (a stable sort, so
/// equal sizes keep member order). `keep` is clamped to `1..=members.len()`.
/// Shared by overview members and decoded joined-tile features, which have
/// geometry commands rather than source coordinates.
pub(crate) fn select_kept_by_size<M>(
    members: &[M],
    keep: usize,
    size: impl Fn(&M) -> usize,
) -> Vec<&M> {
    let keep = keep.clamp(1, members.len());
    let mut ranked: Vec<&M> = members.iter().collect();
    ranked.sort_by_key(|m| std::cmp::Reverse(size(m)));
    ranked.truncate(keep);
    ranked
}

#[cfg(test)]
mod diagnostic_row_alignment {
    use super::*;

    /// A kept merge's absorbed rows have the same cause whether dropping
    /// singles fits the tile or the extent backstop must finish it.
    #[test]
    fn merge_valve_source_causes_do_not_depend_on_extent_backstop() {
        use crate::diagnostics::{Diagnostics, SourceLossCause};

        let members: Vec<_> = [
            Geometry::LineString(geo::LineString::from(vec![(-10., 0.), (10., 0.)])),
            Geometry::LineString(geo::LineString::from(vec![(-10., 0.), (10., 0.)])),
            Geometry::Point(geo::Point::new(0., 0.)),
            Geometry::Point(geo::Point::new(0., 0.)),
        ]
        .into_iter()
        .zip(GapBox::stepping(std::iter::repeat(1)))
        .enumerate()
        .map(|(row, (geom, bbox))| Member {
            key: 0,
            seq: row as u64,
            rank: point_rank(row as u64),
            geom,
            props: SharedProps::new(vec![]),
            id: Some(100 + row as u64),
            bbox,
            layer: 0,
        })
        .collect();
        let mut opts = ExportOptions {
            feature_id: Some("id".into()),
            size_valve: SizeValve::Merge,
            compressed_tile_size_limit: None,
            ..Default::default()
        };
        let cache = test_gzip_cache();
        let tb = tile_box(TileCoord::new(0, 0, 0));
        let ordered: Vec<_> = members.iter().collect();
        let partners = coalesce_valve::Partners::of(&ordered);
        let merged = coalesce_valve::coalesce_members(&ordered, Some(&partners), 17);
        // Exactly enough room for the merged lines and one unmerged point.
        let singles_limit = build_mvt(
            &cache,
            &merged[..2],
            &tb,
            &opts,
            &[],
            &Diagnostics::default(),
        )
        .data
        .len();
        let merged_limit = build_mvt(&cache, &merged, &tb, &opts, &[], &Diagnostics::default())
            .data
            .len();
        for (limit, dropped, backstop) in [
            (merged_limit, 0, false),
            (1, 2, true),
            (singles_limit, 1, false),
        ] {
            opts.tile_size_limit = Some(limit);
            let diagnostics = Diagnostics::default();
            let mvt = encode_tile(
                &cache,
                &members,
                &tb,
                &opts,
                &[],
                &mut FillTally::default(),
                &diagnostics,
            );
            assert_eq!(mvt.valve.reduced_extent.is_some(), backstop);
            assert_eq!(mvt.valve.merged, 1);
            assert_eq!(mvt.valve.dropped, dropped);
            assert!(mvt.source_ids.contains(&0), "merged feature is kept");
            account_sources(&members, &mvt, 0, &opts, &diagnostics).unwrap();
            let losses = diagnostics.source_losses().unwrap();
            let actual: Vec<_> = losses
                .iter()
                .map(|loss| {
                    let loss = loss.unwrap();
                    assert_eq!(loss.feature_id, Some(100 + loss.id));
                    (loss.id, loss.cause)
                })
                .collect();
            let mut expected = vec![(1, SourceLossCause::Merged)];
            if dropped == 2 {
                expected.push((2, SourceLossCause::ValveDropped));
            }
            if dropped > 0 {
                expected.push((3, SourceLossCause::ValveDropped));
            }
            assert_eq!(actual, expected, "backstop={backstop}");
            assert_eq!(
                mvt.source_losses, expected,
                "valve records each source's cause"
            );
        }
    }

    #[test]
    fn mutation_regression_source_loss_valve_causes() {
        use crate::diagnostics::{Diagnostics, SourceLossCause};

        let line = || Geometry::LineString(geo::LineString::from(vec![(-10., 0.), (10., 0.)]));
        let point = || Geometry::Point(geo::Point::new(0., 0.));
        let empty = || Geometry::GeometryCollection(geo::GeometryCollection::default());
        // With no valve loss, every lost row has an explicit encode cause.
        // That overrides the tile fallback, making `merged >= 0` equivalent
        // to `merged > 0` for the recorded losses in the zero/zero case.
        for (geoms, valve, limit, dropped, merged, expected) in [
            (
                vec![point(), empty()],
                SizeValve::Drop,
                None,
                0,
                0,
                vec![(1, SourceLossCause::EncodeDropped)],
            ),
            (
                vec![line(), line()],
                SizeValve::Merge,
                Some(1),
                0,
                1,
                vec![(1, SourceLossCause::Merged)],
            ),
            (
                vec![point(), point()],
                SizeValve::Drop,
                Some(1),
                1,
                0,
                vec![(1, SourceLossCause::ValveDropped)],
            ),
            (
                vec![line(), line(), point(), point()],
                SizeValve::Merge,
                Some(1),
                2,
                1,
                vec![
                    (1, SourceLossCause::Merged),
                    (2, SourceLossCause::ValveDropped),
                    (3, SourceLossCause::ValveDropped),
                ],
            ),
        ] {
            let members: Vec<_> = geoms
                .into_iter()
                .zip(GapBox::stepping(std::iter::repeat(1)))
                .enumerate()
                .map(|(row, (geom, bbox))| Member {
                    key: 0,
                    seq: row as u64,
                    rank: point_rank(row as u64),
                    geom,
                    props: SharedProps::new(vec![]),
                    id: Some(100 + row as u64),
                    bbox,
                    layer: 0,
                })
                .collect();
            let opts = ExportOptions {
                feature_id: Some("id".into()),
                size_valve: valve,
                tile_size_limit: limit,
                compressed_tile_size_limit: None,
                ..Default::default()
            };
            let expected_features = members.len() - expected.len();
            let cache = test_gzip_cache();
            let mvt = encode_tile(
                &cache,
                &members,
                &tile_box(TileCoord::new(0, 0, 0)),
                &opts,
                &[],
                &mut FillTally::default(),
                &Diagnostics::default(),
            );
            assert_eq!(
                (mvt.valve.dropped, mvt.valve.merged),
                (dropped, merged),
                "valve={:?}, features={}, bytes={}",
                mvt.valve,
                mvt.features,
                mvt.data.len()
            );
            let diagnostics = Diagnostics::default();
            let tiles = encode_members(
                &cache,
                members,
                0,
                &opts,
                None,
                &ExportTimers::default(),
                &diagnostics,
            )
            .unwrap();
            assert_eq!(tiles.len(), 1);
            assert_eq!(tiles[0].feature_count, expected_features);
            let losses = diagnostics.source_losses().unwrap();
            let actual: Vec<_> = losses
                .iter()
                .map(|loss| {
                    let loss = loss.unwrap();
                    assert_eq!(loss.feature_id, Some(100 + loss.id));
                    (loss.id, loss.cause)
                })
                .collect();
            assert_eq!(actual, expected, "dropped={dropped}, merged={merged}");
        }
    }

    #[test]
    fn duplicate_feature_ids_do_not_cancel_another_source_rows_loss() {
        let diagnostics = crate::diagnostics::Diagnostics::default();
        let geoms = vec![
            Geometry::Point(geo::Point::new(1.0, 1.0)),
            Geometry::Polygon(geo::Polygon::new(
                geo::LineString::from(vec![
                    (0.0, 0.0),
                    (0.000001, 0.0),
                    (0.000001, 0.000001),
                    (0.0, 0.0),
                ]),
                vec![],
            )),
        ];
        let members: Vec<Member> = geoms
            .into_iter()
            .enumerate()
            .map(|(row, geom)| {
                diagnostics
                    .source_member_loss(
                        row as u64,
                        7,
                        0,
                        crate::diagnostics::SourceLossCause::ClipDropped,
                    )
                    .unwrap();
                Member {
                    key: 0,
                    seq: row as u64,
                    rank: point_rank(row as u64),
                    geom,
                    id: Some(7),
                    props: SharedProps::new(vec![]),
                    bbox: GapBox::NONE,
                    layer: 0,
                }
            })
            .collect();
        assert_eq!(members[0].source_row(), 0);
        let tiles = encode_members(
            &test_gzip_cache(),
            members,
            0,
            &ExportOptions {
                feature_id: Some("id".into()),
                tile_size_limit: None,
                compressed_tile_size_limit: None,
                ..Default::default()
            },
            None,
            &ExportTimers::default(),
            &diagnostics,
        )
        .unwrap();
        assert_eq!(tiles.len(), 1);
        assert_eq!(tiles[0].feature_count, 1);
        let losses = diagnostics.source_losses().unwrap();
        assert_eq!(losses.len(), 1);
        assert_eq!(losses.iter().next().unwrap().unwrap().id, 1);
        assert_eq!(losses.iter().next().unwrap().unwrap().feature_id, Some(7));
        assert_eq!(
            losses.iter().next().unwrap().unwrap().cause,
            crate::diagnostics::SourceLossCause::Quantized
        );
    }

    /// A tile whose own features all quantize away is not written, so a
    /// #750 fill drawn for it must not count its host as emitted: an
    /// emission cancels the host's recorded loss. `features` excludes the fill, while
    /// `source_ids` includes it, which is what the `features > 0` guard in
    /// `encode_members` separates.
    #[test]
    fn mutation_regression_fill_of_an_empty_tile_does_not_emit_its_host() {
        use crate::diagnostics::{Diagnostics, SourceLossCause};

        let triangle = Geometry::Polygon(geo::Polygon::new(
            geo::LineString::from(vec![
                (0.0, 0.0),
                (0.000001, 0.0),
                (0.000001, 0.000001),
                (0.0, 0.0),
            ]),
            vec![],
        ));
        let members = vec![Member {
            key: 0,
            seq: 0,
            rank: point_rank(0),
            geom: triangle,
            props: SharedProps::new(vec![]),
            id: Some(7),
            bbox: GapBox::NONE,
            layer: 0,
        }];
        let fills = coverage_fill::tests::test_fill_map([(
            0,
            0,
            vec![vec![vec![
                (0, 0),
                (1000, 0),
                (1000, 1000),
                (0, 1000),
                (0, 0),
            ]]],
        )]);
        let opts = ExportOptions {
            feature_id: Some("id".into()),
            tile_size_limit: None,
            compressed_tile_size_limit: None,
            ..Default::default()
        };
        let diagnostics = Diagnostics::default();
        // The host was already lost upstream; an emission would cancel that.
        diagnostics
            .source_member_loss(0, 7, 0, SourceLossCause::ClipDropped)
            .unwrap();
        let tiles = encode_members(
            &test_gzip_cache(),
            members,
            0,
            &opts,
            Some(&fills),
            &ExportTimers::default(),
            &diagnostics,
        )
        .unwrap();
        assert!(tiles.iter().all(|t| t.feature_count == 0), "no own feature");
        let losses = diagnostics.source_losses().unwrap();
        let causes: Vec<_> = losses.iter().map(|l| l.unwrap().cause).collect();
        assert_eq!(causes, vec![SourceLossCause::ClipDropped]);
    }
}
