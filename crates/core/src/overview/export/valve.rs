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
fn draws_one_point<T>(mut points: impl Iterator<Item = (T, T)>, world: T) -> bool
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

/// The drop valve fills a tile to more than this share of its limit, and aims
/// at the other.
const FULL: f64 = 0.95;
const FILL: f64 = 0.98;

/// The drop valve: while the tile is over its limit, keep a proportional
/// count of members and re-encode, and then as many more as there is room for.
/// [`order_to_drop`] decides which survive.
///
/// Before #745 this was a single pass that never re-measured, and a tile
/// whose survivors still encoded too big was written over its limit (45 of
/// 1,286 tiles on the FTW Moldova benchmark).
pub(super) fn drop_members_to_fit<M: TileFeature>(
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
    let (full, fit) = fit_pass(traced, opts, (members.len(), 0), || {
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
    let blank = full.quantized + full.unencodable;
    drop(full);
    let order = order_to_drop(members);
    // Features and size in limits: of the smallest that did not fit, and of the
    // tile to write.
    let mut over = (members.len(), 1.0 / fit);
    let mut out: Option<(usize, f64, TileMvt)> = None;
    let mut passes = 1u32;
    while passes < MAX_DROP_PASSES {
        let keep = match &out {
            // It is full, or one feature alone is too much.
            Some((keep, size, _)) if *size > FULL || keep + 1 >= over.0 => break,
            // Fill the room it left: between the two.
            Some((keep, size, _)) => {
                let share = (FILL - size) / (over.1 - size);
                keep + ((over.0 - keep) as f64 * share) as usize
            }
            None => drop_keep(over.0, 1.0 / over.1, passes - 1),
        };
        let keep = keep.clamp(1, over.0 - 1);
        passes += 1;
        let traced = trace_pass("drop", passes, keep as u64);
        let kept = keep_first(members, &order, keep);
        let (shed, fit) = fit_pass(traced, opts, (kept.len(), 0), || {
            build_tile_layers(gzip_cache, layers, &kept, tb, opts, &[], diagnostics)
        });
        let last = keep <= 1 || passes == MAX_DROP_PASSES;
        if fit < 1.0 {
            over = (keep, 1.0 / fit);
        }
        if fit >= 1.0 || out.is_none() && last {
            out = Some((keep, 1.0 / fit, shed));
        }
    }
    let (keep, size, shed) = out.expect("the last pass is kept");
    log::debug!(target: LOG_TARGET,
        "oversized tile ({} bytes): dropped {} of {} features ({passes} encodes){}",
        full_bytes,
        members.len() - keep,
        members.len(),
        if size > 1.0 {
            "; still over the limit"
        } else {
            ""
        },
    );
    let fitted = TileMvt {
        oversized: true,
        valve: ValveTally {
            dropped: members.len() - keep,
            undrawn: blank as isize - (shed.quantized + shed.unencodable) as isize,
            passes,
            over_limit: usize::from(size > 1.0),
            ..ValveTally::default()
        },
        ..shed
    };
    let kept = keep_first(members, &order, keep);
    with_fill(fitted, opts, fill, fill_tally, |f| {
        build_tile_layers(gzip_cache, layers, &kept, tb, opts, f, diagnostics)
    })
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

/// A tile that fits in less of its limit than this was joined too far, and is
/// tried again. So is one with room for twice its features.
const WELL_FILLED: f64 = 0.75;

/// As [`WELL_FILLED`], of a tile that is tried again.
const REFILLED: f64 = 0.85;

/// How much worse outlines compress than attributes: medians of 0.5 to 1.8 on
/// the tiles of six datasets.
const OUTLINE_GZIP: f64 = 1.36;

/// How the size of a tile comes about: the share of its features it may keep,
/// if outlines stay as they are and each feature has its share of the
/// attributes, and its outlines, in limits.
pub(super) fn parts_fit(mvt: &mut TileMvt, opts: &ExportOptions) -> (f64, f64) {
    let share = |limit: Option<usize>, size: usize, outlines: f64| match limit {
        Some(limit) if limit > 0 => {
            let size = size as f64 / limit as f64;
            let of = (AIM - size * outlines) / (size * (1.0 - outlines)).max(f64::EPSILON);
            (of, size * outlines)
        }
        _ => (f64::INFINITY, 0.0),
    };
    let raw = share(opts.tile_size_limit, mvt.data.len(), mvt.outline_share);
    let gzip = mvt.data.gzipped(&mvt.gzip_cache).map_or(0, |gz| gz.len());
    let outlines = mvt.outline_share * OUTLINE_GZIP;
    let outlines = outlines / (outlines + 1.0 - mvt.outline_share);
    let gzip = share(opts.compressed_tile_size_limit, gzip, outlines);
    (raw.0.min(gzip.0), raw.1.max(gzip.1))
}

/// A tile keeps this share of its features from one pass to the next at the
/// least, and so many times as many at the most: the fewer are left, the more
/// each join saves.
const LEAST_SHARE: f64 = 0.125;

/// The share of its features a tile may keep, from what joining some of
/// them saved: the features and size of the pass before, and of this one.
fn joined_fit((more, over): (f64, f64), (left, size): (f64, f64)) -> Option<f64> {
    let each = (over - size) / (more - left);
    (each.is_finite() && each > 0.0).then_some(1.0 - (size - AIM) / each / left)
}

/// The share of its features a tile may keep on its next pass, by the last two
/// passes. With one, by what its attributes take, `share`.
fn next_share(before: Option<(f64, f64)>, now: (f64, f64), share: f64, dissolved: bool) -> f64 {
    let guess = if dissolved {
        // Borders halve with a quarter of the unions.
        (AIM / now.1).powi(2)
    } else if share > 1.0 {
        // Of the room a pass left, a first guess is too much.
        1.0 + 0.85 * (share - 1.0)
    } else {
        share
    };
    let share = before.and_then(|b| joined_fit(b, now)).unwrap_or(guess);
    share.clamp(LEAST_SHARE, 1.0 / LEAST_SHARE)
}

/// The features a tile keeps before it goes to a coarser grid, if outlines are
/// most of it: the tags of so many take a tenth of its `limit`.
fn few(limit: usize, members: usize) -> usize {
    (limit / 400).max(members / 256).max(1)
}

/// Outlines of more limits than this do not fit on any grid. Halving one saves
/// a sixth, or a third if they are fine.
const TOO_MUCH_OUTLINE: f64 = 1.4;

/// So many times [`few`] unions fill a tile whose outlines are one limit, on
/// a coarser grid: fewer where they are denser.
const REGIONS: f64 = 5.5;

/// Of the features its floor keeps, those a tile predicted over its limit
/// starts from: so most fit on the first pass.
const OWN_FLOOR: f64 = 0.45;

/// The most encodes the merge valve gives a tile. Real ones take 3 to 5.
const MOST_PASSES: u32 = 14;

/// One encode of a tile by the merge valve.
struct ValvePass<'a> {
    extent: u32,
    /// How far it was joined, if it was.
    level: Option<coalesce_valve::Level>,
    merged: Vec<coalesce_valve::Merged<'a>>,
    /// What it drew, if it dissolved borders.
    drawn: Option<Drawn>,
    mvt: TileMvt,
    /// Its size in limits: up to 1 fits.
    size: f64,
}

/// The features of a tile as drawn on one grid, by their kept member (#922).
/// Passes work on those instead of the source geometry: on what shows.
pub(super) struct Drawn {
    /// Kept members, ascending.
    kept: Vec<usize>,
    geometry: crate::mvt::Packed,
    extent: u32,
}

impl Drawn {
    /// The groups to join its features in, which are a tile's `members`, each
    /// on its own.
    pub(super) fn groups(
        &self,
        alike: &mut coalesce_valve::Alike,
        level: coalesce_valve::Level,
    ) -> Vec<Vec<usize>> {
        alike.groups(level, || {
            let mut touching = crate::mvt::Touching::new(&self.geometry);
            move |a, b| touching.touch(a, b)
        })
    }

    /// The size of its outlines alone, in limits: joining saves none of it. 0
    /// if they surely fit. And whether most steps are of one unit at the most,
    /// as of a coast and not of a parcel: a coarser grid saves much of those.
    fn outlines(&self, cache: &TileGzipCache, opts: &ExportOptions) -> (f64, bool) {
        let bytes = self.geometry.all();
        let of = |limit: Option<usize>, size: usize| match limit {
            Some(limit) if limit > 0 => size as f64 / limit as f64,
            _ => 0.0,
        };
        let limit = opts.compressed_tile_size_limit;
        // Outlines compress to half or less.
        let gzip = if of(limit, bytes.len()) > 2.0 {
            cache
                .compress(bytes)
                .map_or(0.0, |gzip| of(limit, gzip.len()))
        } else {
            0.0
        };
        let fine = bytes.iter().filter(|&&step| step <= 2).count() > bytes.len() / 2;
        (of(opts.tile_size_limit, bytes.len()).max(gzip), fine)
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

    /// Draw `merged`, each from the features of `last` it is made of.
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

/// Whether a tile that fits, or did before as `fitted`, is well filled, or
/// `keep` features would not fill it better. It has so many `now`, of a size.
fn settled(fitted: Option<&ValvePass<'_>>, (left, size): (f64, f64), keep: usize) -> bool {
    let keep = keep as f64;
    match fitted {
        Some(fitted) if size > 1.0 => fitted.size > REFILLED || keep <= fitted.merged.len() as f64,
        Some(_) => (size > REFILLED && keep < 2.0 * left) || keep <= left,
        None => (size > WELL_FILLED && keep < 2.0 * left) || keep <= left,
    }
}

/// The merge valve (#745, #939): join the like members of a tile over its
/// limit, then union neighbours, on a coarser grid if need be, until it fits.
/// Then join less, if that left much room. See [`coalesce_valve`].
///
/// No pass but the first two starts from the source (#922): the first that
/// joins draws each member on its own, and later ones join or union that.
///
/// A tile under its limit is encoded exactly as [`drop_to_fit`] would. When
/// joining cannot go any further and the tile is still over, the features that
/// can join nothing are dropped as the drop valve does. Then halve the extent
/// to 512 before dropping joined features. Only a lone feature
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
    let mut draw_indices: Vec<usize> = (0..ordered.len()).collect();
    draw_indices.sort_by_key(|&i| ordered[i].seq);
    if let FeatureOrder::Column { name, descending } = &opts.feature_order {
        draw_indices
            .sort_by(|&a, &b| compare_by_feature_order(ordered[a], ordered[b], name, *descending));
    }
    let mut draw_rank = vec![0; ordered.len()];
    for (rank, i) in draw_indices.into_iter().enumerate() {
        draw_rank[i] = rank;
    }
    let draw_order = |feats: &mut Vec<&coalesce_valve::Merged<'_>>| {
        feats.sort_unstable_by_key(|m| draw_rank[m.members[0]]);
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
    let polygons = ordered.iter().any(|m| coalesce_valve::is_polygon(m));
    let count = std::cell::Cell::new(0u32);
    let limits = [opts.tile_size_limit, opts.compressed_tile_size_limit];
    let limit = limits.into_iter().flatten().filter(|&l| l > 0).min();
    let few = few(limit.unwrap_or(0), ordered.len());
    let least = coalesce_valve::least(&ordered, few);
    // #768: where `--valve-scope smooth` starts a tile.
    let floor = (opts.floor.merge > 0).then(|| {
        let saves = coalesce_valve::joined_by_floor(&ordered, opts.floor.merge);
        let mut keep = ordered.len() - saves;
        if opts.floor.own {
            // Of those that can join.
            let alone = coalesce_valve::alone(&ordered);
            keep = alone + ((keep - alone) as f64 * OWN_FLOOR) as usize;
        }
        coalesce_valve::Level {
            keep: keep.max(least).max(few.min(ordered.len() / 4)),
            dissolve: false,
        }
    });
    let coarsest = (opts.extent / 4).max(MIN_VALVE_EXTENT).min(opts.extent);
    // How to dissolve a tile first, by the size of its outlines.
    let dissolve = |outlines: f64, fine: bool| {
        let regions = (REGIONS * few as f64 / outlines) as usize;
        let (extent, few) = match fine {
            true if outlines <= 2.0 => ((opts.extent / 2).max(coarsest), regions),
            false if outlines <= TOO_MUCH_OUTLINE => (opts.extent, 3 * few),
            _ => (coarsest, regions),
        };
        let keep = few.max(least).min(ordered.len());
        let dissolve = true;
        (extent, Some(coalesce_valve::Level { keep, dissolve }))
    };
    let draw_units = || {
        let mut merged = coalesce_valve::Merged::none(&ordered);
        merged.iter_mut().for_each(|m| m.source = source.as_ref());
        let units = Drawn::draw(None, &merged, (tb, opts.extent), diagnostics);
        source.iter().for_each(coalesce_valve::Source::release);
        units
    };
    // Every member drawn on its own.
    let mut units = floor.map(|_| draw_units());
    let (outlines, fine) = (units.as_ref()).map_or((0.0, false), |u| u.outlines(gzip_cache, opts));
    let mut alike = None;
    let mut run = |extent, level: Option<coalesce_valve::Level>| {
        let fine = opts.extent;
        let reduced = at_extent(opts, extent);
        let opts = reduced.as_ref();
        count.set(count.get() + 1);
        let kind = if extent < opts.extent {
            "halve"
        } else {
            "merge"
        };
        let traced = trace_pass(kind, count.get(), level.map_or(0, |l| l.keep as u64));
        let mut merged = match level {
            None => coalesce_valve::Merged::none(&ordered),
            Some(level) => {
                let units = units.get_or_insert_with(draw_units);
                let alike = alike.get_or_insert_with(|| {
                    coalesce_valve::Alike::of(&ordered, &units.geometry, fine)
                });
                crate::tile_trace::stage(Stage::Coalesce, || {
                    coalesce_valve::Merged::all(&ordered, units.groups(alike, level))
                })
            }
        };
        merged.iter_mut().for_each(|m| m.source = source.as_ref());
        let dissolved = units.as_ref().filter(|_| level.is_some_and(|l| l.dissolve));
        let grid = (tb, extent);
        let drawn = dissolved.map(|u| Drawn::draw(Some(u), &merged, grid, diagnostics));
        let mut feats: Vec<&coalesce_valve::Merged<'_>> = merged.iter().collect();
        draw_order(&mut feats);
        let merges = ordered.len() - merged.len();
        let from = drawn.as_ref().or(units.as_ref());
        let (mvt, fit) = fit_pass(traced, opts, (feats.len(), merges), || {
            build(&feats, opts, from, &[])
        });

        ValvePass {
            extent,
            level,
            merged,
            drawn,
            mvt,
            size: 1.0 / fit,
        }
    };
    let mut pass = if outlines > 0.9 && polygons {
        let (extent, level) = dissolve(outlines, fine);
        run(extent, level)
    } else {
        run(opts.extent, floor)
    };
    // Features and size of the last pass on this grid: the two tell what a
    // feature costs.
    let mut before: Option<(f64, f64)> = None;
    let mut fitted: Option<ValvePass<'_>> = None;
    while count.get() < MOST_PASSES {
        let left = pass.merged.len();
        let now = (left as f64, pass.size);
        let dissolved = pass.level.is_some_and(|l| l.dissolve);
        let beside = !opts.floor.own && !dissolved && count.get() == 1;
        if pass.size <= 1.0 && (left == ordered.len() || beside) {
            break;
        }
        let (share, outlines) = parts_fit(&mut pass.mvt, opts);
        let share = next_share(before, now, share, dissolved);
        let keep = (now.0 * share).min(ordered.len() as f64) as usize;
        before = Some(now);
        // Where many touch, more are left than it asks for.
        let asked = pass.level.map_or(left, |l| l.keep.min(left));
        // Nothing is left to join.
        let last = dissolved || !polygons || pass.level.is_none();
        if pass.size > 1.0 && last && asked <= least {
            break;
        }
        let mut extent = pass.extent;
        let mut level = coalesce_valve::Level {
            keep: keep * asked / left,
            dissolve: dissolved,
        };
        // It fits, or was filled too far: then between the two.
        if pass.size <= 1.0 || fitted.is_some() {
            if settled(fitted.as_ref(), now, keep) {
                break;
            }
            if pass.size <= 1.0 {
                fitted = Some(pass);
            }
            pass = run(extent, Some(level));
            continue;
        }
        level.keep = level.keep.min(asked * 9 / 10).max(least);
        let mut next = Some(level);
        // Joining further would not do: the outlines alone take the room.
        let stuck = asked <= least || left > 2 * asked.max(few);
        if !dissolved && polygons && (stuck || (keep < few && outlines > 0.5)) {
            before = None;
            (extent, next) = dissolve(outlines, fine);
        } else if dissolved && keep < few && extent > coarsest {
            // Nor would dissolving more.
            before = None;
            extent /= 2;
            level.keep = asked;
            next = Some(level);
        }
        drop(pass);
        pass = run(extent, next);
    }
    if pass.size > 1.0 {
        pass = fitted.unwrap_or(pass);
    }
    if pass.size > 1.0 && ordered.iter().any(|m| coalesce_valve::can_join(m)) {
        units.get_or_insert_with(draw_units);
    }
    let blank = units.as_ref().map(|units| units.geometry.blank());
    let undrawn = |mvt: &TileMvt| {
        blank.map_or(0, |blank| {
            blank as isize - (mvt.quantized + mvt.unencodable) as isize
        })
    };
    let over = match pass {
        over if over.size > 1.0 => over,
        ValvePass {
            extent,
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
                oversized: absorbed > 0 && (passes > 1 || opts.floor.own),
                valve: ValveTally {
                    merged: absorbed,
                    undrawn: undrawn(&mvt),
                    passes,
                    reduced_extent: (extent < opts.extent).then_some(extent),
                    ..ValveTally::default()
                },
                ..mvt
            };
            let mut feats: Vec<&coalesce_valve::Merged<'_>> = merged.iter().collect();
            draw_order(&mut feats);
            let from = drawn.as_ref().or(units.as_ref());
            let mut fitted = with_fill(fitted, opts, fill, fill_tally, |f| {
                build(&feats, opts, from, f)
            });
            if absorbed > 0 && opts.feature_id.is_some() {
                account_merged_sources(&merged, &feats, &ordered, &mut fitted);
            }
            return fitted;
        }
    };
    // Joined as far as it goes and still over.
    // DIVERGENCE FROM TIPPECANOE: tippecanoe exits ("Can't increase
    // feature gap threshold further"); we finish the tile.
    let ValvePass {
        extent,
        merged,
        drawn,
        mvt,
        size,
        ..
    } = over;
    let mut drawn = drawn.or(units);
    let reduced = at_extent(opts, extent);
    let mut passes = count.get();
    let absorbed = ordered.len() - merged.len();
    let mut feats: Vec<&coalesce_valve::Merged<'_>> = merged.iter().collect();
    draw_order(&mut feats);
    let (whole, single): (Vec<_>, Vec<_>) = feats.iter().copied().partition(|m| m.joins());
    let mut kept = feats;
    let mut dropped = 0;
    let mut out = mvt;
    let mut fit = 1.0 / size;
    if !single.is_empty() {
        // Drop unmerged features until it fits, as the drop valve does.
        // With merged features in the tile, every single may go before
        // merged coverage is touched; alone, the largest single stays.
        let min_keep = usize::from(whole.is_empty());
        let order = order_to_drop(&single);
        let mut keep = single.len();
        for cut in 0..MAX_DROP_PASSES {
            // Nothing left to drop: go straight to the backstop.
            if keep <= min_keep {
                break;
            }
            keep = drop_keep(keep, fit, cut).min(keep - 1).max(min_keep);
            kept = whole.clone();
            if keep > 0 {
                kept.extend(keep_first(&single, &order, keep).into_iter().copied());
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
    tally.undrawn = undrawn(&out);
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

/// `members` by their places, the last the size valve drops first: see
/// [`drop_order`]. Points rank by the point and not the tile, so a point a tile
/// keeps is kept by its child tiles too when they keep as large a share, and
/// neighbouring tiles agree across their edge (#768).
pub(super) fn order_to_drop<M: TileFeature>(members: &[M]) -> Vec<usize> {
    let mut order = drop_order::DropOrder::default();
    let places = |line: &geo::LineString<f64>| line.0.clone().into_iter().map(|c| (c.x, c.y));
    for m in members {
        match m.own_geometry() {
            Geometry::Point(_) | Geometry::MultiPoint(_) => order.point(m.rank()),
            Geometry::Line(l) => {
                order.line([[l.start, l.end].into_iter().map(|c| (c.x, c.y))].into_iter())
            }
            Geometry::LineString(line) => order.line(std::iter::once(places(line))),
            Geometry::MultiLineString(lines) => order.line(lines.0.iter().map(places)),
            _ => order.polygon(m.rank(), m.size()),
        }
    }
    order.finish()
}

/// Of `members`, the first `keep` of `order` ([`order_to_drop`]), in their own
/// order: what is left draws as it would in a tile that keeps all.
pub(super) fn keep_first<'a, M>(members: &'a [M], order: &[usize], keep: usize) -> Vec<&'a M> {
    let mut kept = order[..keep.clamp(1, order.len())].to_vec();
    kept.sort_unstable();
    kept.into_iter().map(|i| &members[i]).collect()
}

/// [`keep_first`] of members put in order for this once.
pub(super) fn select_kept_members<M: TileFeature>(members: &[M], keep: usize) -> Vec<&M> {
    keep_first(members, &order_to_drop(members), keep)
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
fn select_kept_by_rank<M>(members: &[M], keep: usize, rank: impl Fn(&M) -> u64) -> Vec<&M> {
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
        let groups = vec![vec![0, 1], vec![2], vec![3]];
        let merged = coalesce_valve::Merged::all(&ordered, groups);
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
            assert!(mvt.source_ids.contains(&1), "merged feature is kept");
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
            // The later of two equal lines covers the other.
            let mut expected = vec![(0, SourceLossCause::Merged)];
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
                vec![(0, SourceLossCause::Merged)],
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
                    (0, SourceLossCause::Merged),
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
