//! The merge step of the tile size valve (#745): when a tile is over its size
//! limit, merge lines and polygons instead of dropping them, so a polygon
//! coverage keeps drawing its whole area.
//!
//! A feature takes some 40 bytes of tags in a tile, and a vertex one or two,
//! so there are two steps (#922):
//!
//! 1. **Collect** ([`collect_apart`]): features near each other that do not
//!    touch become one, up to [`COLLECTED`] of them. This saves their tags and
//!    changes nothing in the picture. A click lights all of one, so they come
//!    from no wider a place than the size of the tile asks for ([`REACH`]).
//! 2. **Dissolve** ([`coalesce_members`]), only if the outlines alone are too
//!    much: this is tippecanoe's `--coalesce-densest-as-needed` (`tile.cpp`,
//!    `write_tile` and `find_feature_to_accumulate_onto`). Each line and
//!    polygon has one **partner** ([`Partners`]): the nearest member of its
//!    kind and layer that ranks before it ([`mixed_rank`]). Its **gap** is the
//!    squared world distance from the partner, small where the tile is dense.
//!    A feature whose gap is below the threshold `mingap` is unioned with its
//!    partner, and so with every feature the partner is unioned with. Partners
//!    do not depend on the threshold, so groups only grow with it. What is
//!    left is collected again.
//!
//! The threshold comes from the vertices that features share, which a union
//! erases ([`Partners::for_vertices`]).
//!
//! The first member of a feature in the input is kept: its id, attributes and
//! place in the draw order win.
//!
//! DIVERGENCE FROM TIPPECANOE:
//! - The gap is measured to the corners of the feature's bbox, not to every
//!   vertex. Squared distance is convex, so the bbox gap is never smaller
//!   than tippecanoe's and the bias is the same everywhere; it also lets the
//!   export scan, which reads only bboxes, compute it.
//! - Tippecanoe merges a feature into the one before it in the input, and
//!   measures the gap from there. The groups are then runs of the input, so
//!   they have the shape its order has: strips about 3 times as wide as tall
//!   on a file sorted over a box that crosses the date line, which showed as
//!   horizontal grain (#922). A partner is chosen by place alone. The input is
//!   not reordered, nor is the order features draw in.
//! - Tippecanoe unions all it merges. Features that do not touch need none:
//!   they share their tags and keep their outlines.
//! - The members are the tile's own. Tippecanoe measures from the previous
//!   feature of the whole layer (`serial.cpp`), which a shard may not have
//!   read (#854). So a tile's groups do not depend on row groups, partitions
//!   or shards.
//! - The threshold is one above the gap chosen, so that gap itself merges.
//!   Tippecanoe uses the gap itself; on a regular grid, where every gap is
//!   equal, that never merges anything, because the test is `gap < mingap`.

use std::collections::{BTreeMap, HashMap};
use std::sync::{PoisonError, RwLock, RwLockReadGuard};

use geo::{CoordsIter, Geometry};

use super::{Member, SharedProps, TileBounds};
use crate::mvt::EncodedFeatureGeometry;

/// The gap of a member with no predecessor in its tile, or with no bbox.
/// Never below any threshold, so such a member is never merged.
pub(super) const GAP_NONE: u64 = u64::MAX;

/// The gap from the point `from` to a bbox, both in world units: the largest
/// squared distance to one of its corners, saturating below [`GAP_NONE`].
pub(super) fn gap_to_box(from: (f64, f64), b: &TileBounds) -> u64 {
    let mut d2_max = 0.0_f64;
    for x in [b.lng_min, b.lng_max] {
        for y in [b.lat_min, b.lat_max] {
            let (dx, dy) = (x - from.0, y - from.1);
            d2_max = d2_max.max(dx * dx + dy * dy);
        }
    }
    // `as` saturates at `u64::MAX`; keep one below so a real gap never reads
    // as GAP_NONE.
    (d2_max as u64).min(GAP_NONE - 1)
}

/// A bbox's centre: the point the next row's gap is measured from
/// (tippecanoe's index point).
pub(super) fn box_centre(b: &TileBounds) -> (f64, f64) {
    (
        f64::midpoint(b.lng_min, b.lng_max),
        f64::midpoint(b.lat_min, b.lat_max),
    )
}

/// The box a member's gap is measured from and to: its feature's, unclipped,
/// in steps of [`Self::STEP`] world units.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct GapBox([i32; 4]);

impl GapBox {
    /// World units a step: `i32` steps reach the copies of the world a
    /// feature past the date line lies in.
    const STEP: f64 = 4.0;
    /// Of a member whose gap nobody reads, or that has none.
    pub(super) const NONE: Self = Self([i32::MAX, i32::MAX, i32::MIN, i32::MIN]);

    /// Of `geom`, placed on the plane.
    #[cfg(test)]
    pub(super) fn of(geom: &Geometry<f64>) -> Self {
        use geo::BoundingRect;
        geom.bounding_rect().map_or(Self::NONE, |r| {
            let (min, max) = (r.min(), r.max());
            Self::of_box(&TileBounds::new(min.x, min.y, max.x, max.y))
        })
    }

    pub(super) fn of_box(b: &TileBounds) -> Self {
        Self([b.lng_min, b.lat_min, b.lng_max, b.lat_max].map(|v| (v / Self::STEP) as i32))
    }

    pub(super) fn words(self) -> [i32; 4] {
        self.0
    }

    pub(super) fn from_words(words: [i32; 4]) -> Self {
        Self(words)
    }

    /// Boxes whose [`tile_gaps`] in one layer are `(STEP * step)^2`, the
    /// first excepted: it has none.
    #[cfg(test)]
    pub(super) fn stepping(steps: impl IntoIterator<Item = i32>) -> impl Iterator<Item = Self> {
        steps.into_iter().scan(0, |x, step| {
            *x += step;
            Some(Self([*x, 0, *x, 0]))
        })
    }

    /// Its centre's place along the world's Hilbert curve, moved by `shift`
    /// of the 2^29 cells a world is wide there.
    fn curve_key(self, shift: i64) -> u64 {
        let [x0, y0, x1, y1] = self.0.map(i64::from);
        let cell = |a: i64, b: i64| {
            let from_edge = i64::midpoint(a, b) + (1 << 31);
            ((from_edge >> 1) + shift).min((1 << 31) - 1) as u32
        };
        crate::pmtiles_writer::xy_to_hilbert(31, cell(x0, x1), cell(y0, y1))
    }

    fn bounds(self) -> Option<TileBounds> {
        let [x0, y0, x1, y1] = self.0.map(|v| f64::from(v) * Self::STEP);
        (self != Self::NONE).then(|| TileBounds::new(x0, y0, x1, y1))
    }
}

/// Each member's gap to the member before it, of any kind, in its layer: the
/// gaps the export scan predicts a tile's floor from ([`Partners::floor`]).
/// `ordered` is one tile's members in `seq` (input) order.
pub(super) fn tile_gaps(ordered: &[&Member]) -> Vec<u64> {
    let mut prev: Option<(u16, (f64, f64))> = None;
    ordered
        .iter()
        .map(|m| {
            let Some(b) = m.bbox.bounds() else {
                return GAP_NONE;
            };
            let gap = match prev {
                Some((layer, from)) if layer == m.layer => gap_to_box(from, &b),
                _ => GAP_NONE,
            };
            prev = Some((m.layer, box_centre(&b)));
            gap
        })
        .collect()
}

/// Which members can merge into which: only lines with lines and polygons
/// with polygons. Points and geometry collections never merge.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum MergeKind {
    Line,
    Polygon,
}

fn merge_kind(g: &Geometry<f64>) -> Option<MergeKind> {
    match g {
        Geometry::Line(_) | Geometry::LineString(_) | Geometry::MultiLineString(_) => {
            Some(MergeKind::Line)
        }
        Geometry::Polygon(_)
        | Geometry::MultiPolygon(_)
        | Geometry::Rect(_)
        | Geometry::Triangle(_) => Some(MergeKind::Polygon),
        Geometry::Point(_) | Geometry::MultiPoint(_) | Geometry::GeometryCollection(_) => None,
    }
}

pub(super) fn is_polygon(member: &Member) -> bool {
    merge_kind(&member.geom) == Some(MergeKind::Polygon)
}

/// Which of two members may be the other's partner: at random, but the same in
/// every tile, shard and run. [`Member::rank`] alone follows the input's rows,
/// and where those run in lines the groups would have a direction again.
fn mixed_rank(m: &Member) -> u64 {
    xxhash_rust::xxh3::xxh3_64(&m.rank.to_le_bytes())
}

/// How far a tile is merged.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Level {
    /// Features are collected ([`collect_apart`]) until so many are left. 0
    /// when that is all it can.
    pub(super) keep: Option<usize>,
    /// Features with a gap below this first merge with their partner.
    pub(super) mingap: u64,
}

/// The feature each member of a tile merges with, and its gap to it.
pub(super) struct Partners {
    /// [`GAP_NONE`] for a member that has no partner.
    gaps: Vec<u64>,
    /// The same groups at each threshold, with no member far from the one that
    /// stands for it: the smaller group joined to the larger, least gap first.
    /// [`GAP_NONE`] for a member that never joins another.
    joined: Vec<(u64, u32)>,
}

impl Partners {
    /// Of members each with the gap to their partner in `to`. Those lead on to
    /// one another for as long as a tile has members (#922: lines always do),
    /// so no walk may follow them.
    fn new(gaps: Vec<u64>, to: &[u32]) -> Self {
        let mut p = Self {
            joined: vec![(GAP_NONE, 0); gaps.len()],
            gaps,
        };
        let mut size = vec![1u32; to.len()];
        let mut order: Vec<u32> = (0..to.len() as u32)
            .filter(|&i| p.gaps[i as usize] != GAP_NONE)
            .collect();
        order.sort_unstable_by_key(|&i| (p.gaps[i as usize], i));
        for i in order {
            let (i, gap) = (i as usize, p.gaps[i as usize]);
            let (a, b) = (p.root(i, GAP_NONE), p.root(to[i] as usize, GAP_NONE));
            let (small, large) = if size[a] < size[b] { (a, b) } else { (b, a) };
            p.joined[small] = (gap, large as u32);
            size[large] += size[small];
        }
        p
    }

    /// Of one tile's members in `seq` order.
    ///
    /// The nearest better-ranked member is searched for on both sides along
    /// two Hilbert curves, one shifted by a third of the world. Neighbours
    /// that an edge of one curve's cells parts lie together on the other
    /// (Chan's shifted quadtrees), so no such edge shows in the tile.
    pub(super) fn of(ordered: &[&Member]) -> Self {
        #[cfg(test)]
        crate::valve_counter::note(|c| c.gap_rows += ordered.len());
        let mut found = (vec![GAP_NONE; ordered.len()], vec![0; ordered.len()]);
        let mut curve: Vec<(u64, u32)> = Vec::with_capacity(ordered.len());
        for shift in [0, (1 << 29) / 3] {
            curve.clear();
            let mergeable = ordered
                .iter()
                .zip(0..)
                .filter(|(m, _)| m.bbox != GapBox::NONE && merge_kind(&m.geom).is_some());
            curve.extend(mergeable.map(|(m, i)| (m.bbox.curve_key(shift), i)));
            curve.sort_unstable();
            Self::search(&mut found, ordered, curve.iter().map(|&(_, i)| i));
            Self::search(&mut found, ordered, curve.iter().rev().map(|&(_, i)| i));
        }
        Self::new(found.0, &found.1)
    }

    /// Of one tile's members in `seq` order, each the one before it of its
    /// layer and kind, as tippecanoe has it. For lines: many cross, and the
    /// nearest of those are all at the same gap of 0.
    pub(super) fn in_order(ordered: &[&Member]) -> Self {
        let (mut gaps, mut to) = (tile_gaps(ordered), vec![0; ordered.len()]);
        let mut last: HashMap<(u16, MergeKind), u32> = HashMap::new();
        for ((m, gap), i) in ordered.iter().zip(&mut gaps).zip(0..) {
            let before = merge_kind(&m.geom).and_then(|kind| last.insert((m.layer, kind), i));
            match before {
                Some(before) => to[i as usize] = before,
                None => *gap = GAP_NONE,
            }
        }
        Self::new(gaps, &to)
    }

    /// Take, for each member of `walk`, a better partner among those before it.
    fn search(
        (gaps, to): &mut (Vec<u64>, Vec<u32>),
        ordered: &[&Member],
        walk: impl Iterator<Item = u32>,
    ) {
        // Per layer and kind, the members passed that no later one outranks,
        // the best first: each is the last passed of those above its rank.
        let mut passed: HashMap<(u16, MergeKind), Vec<u32>> = HashMap::new();
        let member = |i: u32| ordered[i as usize];
        let rank = |i: u32| (mixed_rank(member(i)), i);
        for i in walk {
            let m = member(i);
            let (Some(kind), Some(b)) = (merge_kind(&m.geom), m.bbox.bounds()) else {
                continue;
            };
            let before = passed.entry((m.layer, kind)).or_default();
            while before.last().is_some_and(|&p| rank(p) > rank(i)) {
                before.pop();
            }
            if let Some(&p) = before.last() {
                let gap = member(p)
                    .bbox
                    .bounds()
                    .map_or(GAP_NONE, |from| gap_to_box(box_centre(&from), &b));
                let (best, to) = (&mut gaps[i as usize], &mut to[i as usize]);
                // Not by row: of neighbours equally near, as in a grid, those
                // the input runs along would win.
                if gap < *best || gap == *best && rank(p) < rank(*to) {
                    (*best, *to) = (gap, p);
                }
            }
            before.push(i);
        }
    }

    /// The threshold at which merging leaves `fraction` of the vertices that
    /// features have, from a sample `vertices` of them by their place, and
    /// the share it erases of all that merging can. [`GAP_NONE`] if no
    /// threshold leaves so few.
    pub(super) fn for_vertices(&self, vertices: &[((i32, i32), u32)], fraction: f64) -> (u64, f64) {
        if vertices.is_empty() {
            // No polygon was drawn: joining the lines erases nothing.
            return (GAP_NONE, 0.0);
        }
        let mut erased: Vec<(u64, usize)> = Vec::new();
        for place in vertices.chunk_by(|a, b| a.0 == b.0) {
            let first = place[0].1 as usize;
            let joins = place[1..]
                .iter()
                .map(|v| self.joins_at(first, v.1 as usize));
            if let Some(at) = joins.max().filter(|&at| at != 0 && at != GAP_NONE) {
                erased.push((at, place.len()));
            }
        }
        erased.sort_unstable();
        let goal = vertices.len() as f64 * (1.0 - fraction);
        let all: usize = erased.iter().map(|&(_, n)| n).sum();
        if all == 0 {
            return (GAP_NONE, f64::INFINITY);
        }
        let mut sum = 0;
        let at = erased.iter().find(|&&(_, n)| {
            sum += n;
            sum as f64 >= goal
        });
        (at.map_or(GAP_NONE, |&(at, _)| at), goal / all as f64)
    }

    /// How many features `floor` saves over the gaps in input order, which
    /// the export scan predicted it from.
    pub(super) fn floor(ordered: &[&Member], floor: u64) -> usize {
        let input = mergeable_gaps(ordered, &tile_gaps(ordered));
        input.iter().filter(|&&gap| gap < floor).count()
    }

    /// The threshold from which `a` and `b` are in one group.
    pub(super) fn joins_at(&self, mut a: usize, mut b: usize) -> u64 {
        let mut at = 0;
        while a != b {
            // Gaps only grow along a way, so the lesser never passes the
            // member where the two meet.
            let from = if self.joined[a].0 <= self.joined[b].0 {
                &mut a
            } else {
                &mut b
            };
            let (gap, to) = self.joined[*from];
            if gap == GAP_NONE {
                return GAP_NONE;
            }
            (at, *from) = (gap + 1, to as usize);
        }
        at
    }

    /// Those of the members that have a partner, ascending.
    pub(super) fn sorted_gaps(&self) -> Vec<u64> {
        let gaps = self.gaps.iter().copied();
        let mut gaps: Vec<u64> = gaps.filter(|&gap| gap != GAP_NONE).collect();
        gaps.sort_unstable();
        gaps
    }

    /// Whether no two of the members can merge.
    pub(super) fn is_empty(&self) -> bool {
        self.gaps.iter().all(|&gap| gap == GAP_NONE)
    }

    /// The member that stands for `i`'s group, joined by gaps below `mingap`.
    fn root(&self, mut i: usize, mingap: u64) -> usize {
        while self.joined[i].0 < mingap {
            #[cfg(test)]
            crate::valve_counter::note(|c| c.root_steps += 1);
            i = self.joined[i].1 as usize;
        }
        i
    }
}

/// A tile feature after merging: a kept member and the members whose parts it
/// now carries besides its own.
pub(super) struct Merged<'a> {
    pub(super) target: &'a Member,
    /// Where its members' geometries are, if not on them.
    pub(super) source: Option<&'a Source>,
    ordered: &'a [&'a Member],
    /// How many members were merged into this one.
    pub(super) absorbed: usize,
    /// The members its geometry is made of, as indices into the `ordered` slice
    /// given to [`coalesce_members`]: the kept member, then each merged one
    /// in the order its parts are appended (#758).
    pub(super) members: Vec<usize>,
}

impl Merged<'_> {
    /// Its members along the Hilbert curve, so that a union of some at a time
    /// takes neighbours.
    pub(super) fn near_first(&self) -> Vec<usize> {
        let mut members = self.members.clone();
        members.sort_by_cached_key(|&i| self.ordered[i].bbox.curve_key(0));
        members
    }

    pub(super) fn is_line(&self) -> bool {
        merge_kind(&self.target.geom) == Some(MergeKind::Line)
    }

    pub(super) fn is_polygon(&self) -> bool {
        is_polygon(self.target)
    }

    /// Encode its geometry for a tile. The parts are never concatenated: on
    /// a coarse tile of a coverage that held most of the tile's coordinates a
    /// second time.
    pub(super) fn encode(
        &self,
        tb: &TileBounds,
        extent: u32,
        diagnostics: &crate::diagnostics::Diagnostics,
    ) -> EncodedFeatureGeometry {
        let source = self.source.map(Source::read);
        let geom = |&i: &usize| match &source {
            Some(geoms) => &geoms[i],
            None => &self.ordered[i].geom,
        };
        if self.absorbed == 0 {
            return EncodedFeatureGeometry::encode(geom(&self.members[0]), tb, extent, diagnostics);
        }
        let parts = self.members.iter().map(geom);
        EncodedFeatureGeometry::encode_merged(parts, tb, extent, diagnostics)
    }

    /// Same count as the concatenated geometry, without deep copies just
    /// to decide whether encoding is large enough to parallelize.
    pub(super) fn coords_count(&self) -> usize {
        if let Some(source) = self.source {
            return self
                .members
                .iter()
                .map(|&i| source.coords[i] as usize)
                .sum();
        }
        if self.absorbed == 0 {
            return self.target.geom.coords_count();
        }
        self.members
            .iter()
            .map(|&i| match &self.ordered[i].geom {
                Geometry::Rect(_) => 5,
                Geometry::Triangle(_) => 4,
                g => g.coords_count(),
            })
            .sum()
    }

    pub(super) fn props(&self) -> &SharedProps {
        &self.target.props
    }
}

/// The geometries of a tile of polygons, taken off its members so that they
/// can go once a pass has drawn them: the passes after work on what it drew,
/// and an open tile held 16 bytes for each of its millions of source points.
pub(super) struct Source {
    geoms: RwLock<Vec<Geometry<f64>>>,
    coords: Vec<u32>,
}

impl Source {
    /// The coordinates a tile holds from which it is worth it: 32 MiB. A usual
    /// tile fits at once and would only pay for the move. Unit tests take all.
    const HEAVY: usize = if cfg!(test) { 1 } else { 1 << 21 };

    /// Those of `members`, in `seq` order if `sort`, which keep an empty
    /// polygon each. `None`, and nothing taken, if they hold little, or some
    /// are not polygons: those are drawn again from their source.
    pub(super) fn take(members: &mut [Member], sort: bool) -> Option<Self> {
        let mut members: Vec<&mut Member> = members.iter_mut().collect();
        if sort {
            members.sort_unstable_by_key(|m| m.seq);
        }
        let polygons =
            |m: &&mut Member| matches!(m.geom, Geometry::Polygon(_) | Geometry::MultiPolygon(_));
        let coords = || members.iter().map(|m| m.geom.coords_count());
        if !members.iter().all(polygons) || coords().sum::<usize>() < Self::HEAVY {
            return None;
        }
        let empty = || Geometry::Polygon(geo::Polygon::new(geo::LineString::new(vec![]), vec![]));
        let coords = coords().map(|n| n as u32).collect();
        let geoms = members
            .iter_mut()
            .map(|m| std::mem::replace(&mut m.geom, empty()));
        Some(Self {
            geoms: RwLock::new(geoms.collect()),
            coords,
        })
    }

    fn read(&self) -> RwLockReadGuard<'_, Vec<Geometry<f64>>> {
        self.geoms.read().unwrap_or_else(PoisonError::into_inner)
    }

    /// Give them back: every member is drawn.
    pub(super) fn release(&self) {
        #[cfg(test)]
        crate::valve_counter::note(|c| c.released += self.read().len());
        drop(std::mem::take(
            &mut *self.geoms.write().unwrap_or_else(PoisonError::into_inner),
        ));
    }
}

/// Merge every line and polygon whose gap is below `mingap` with its partner.
///
/// `ordered` must be in `seq` order. The first member of a group is kept, and
/// the result is in the order of kept members. Without `partners` nothing
/// merges.
pub(super) fn coalesce_members<'a>(
    ordered: &'a [&'a Member],
    partners: Option<&Partners>,
    mingap: u64,
) -> Vec<Merged<'a>> {
    #[cfg(test)]
    crate::valve_counter::note(|c| c.coalesce_calls += 1);
    let mut merged: Vec<Merged<'a>> = Vec::new();
    // By the member that stands for a group: its place in `merged`.
    let mut group = vec![u32::MAX; ordered.len()];
    for (i, member) in ordered.iter().enumerate() {
        let root = partners.map_or(i, |p| p.root(i, mingap));
        if let Some(target) = merged.get_mut(group[root] as usize) {
            target.absorbed += 1;
            target.members.push(i);
        } else {
            group[root] = merged.len() as u32;
            merged.push(Merged {
                target: member,
                source: None,
                ordered,
                absorbed: 0,
                members: vec![i],
            });
        }
    }
    merged
}

/// How many features go into one ([`collect_apart`]): tags take some 40 of a
/// feature's 50 bytes, so 32 to one leaves them a tenth of the tile.
pub(super) const COLLECTED: usize = 32;

/// How many features [`collect_apart`] fills at once.
const OPEN: usize = 16;

/// The widest place a collected feature may lie in, in pixels of a tile 512
/// wide: a click lights all of it. Few features may lie further apart than
/// that, so it is at least [`REACH_MEMBERS`].
const REACH: f64 = 96.0;

/// [`REACH`] in mean distances between a tile's members.
const REACH_MEMBERS: f64 = 5.0;

/// To how many features a tile of so many members is collected where that does
/// not make it fit. Their tags then take a quarter of its `limit`, and less
/// where it has more than 24,000 members: those lie 3 pixels apart, too close
/// to click one, so borders count for more.
pub(super) fn few(limit: usize, members: usize) -> usize {
    let dense = (members as f64 / 24e3).max(1.0);
    (limit as f64 / (110.0 * dense * dense).min(400.0)) as usize
}

/// Collect features that lie apart, up to [`COLLECTED`] in one. It saves
/// their tags and erases no border, for no two of one feature touch.
///
/// `boxes` are those of `features` on the grid of `extent`, and `touch` tells
/// of two whose boxes meet if they do. Those of a layer and kind are collected
/// within the least distance that leaves no more than `keep`, or if none does,
/// than `few`. Also returns the fewest it could have left.
pub(super) fn collect_apart<'a>(
    features: Vec<Merged<'a>>,
    boxes: &[Option<[i32; 4]>],
    mut touch: impl FnMut(usize, usize) -> bool,
    extent: u32,
    (keep, few): (usize, usize),
) -> (Vec<Merged<'a>>, usize) {
    let mut curve: Vec<(u64, u32)> = Vec::new();
    for ((m, b), i) in features.iter().zip(boxes).zip(0..) {
        if let (Some([x0, y0, x1, y1]), true) = (*b, m.target.bbox != GapBox::NONE) {
            // Twice the centre, from past the largest buffer.
            let cell = |a: i32, b: i32| (a + b + (1 << 17)).max(0) as u32;
            let key = crate::pmtiles_writer::xy_to_hilbert(31, cell(x0, x1), cell(y0, y1));
            curve.push((key, i));
        }
    }
    curve.sort_unstable();
    let mut within = |reach: i32| {
        groups_within(&features, boxes, &curve, reach, |a, b| {
            touch(a as usize, b as usize)
        })
    };
    let members: usize = features.iter().map(|m| m.members.len()).sum();
    let apart = REACH_MEMBERS / (members as f64).sqrt();
    let most = f64::from(extent) * apart.max(REACH / 512.0);
    let alone = features.len() - curve.len();
    let (mut short, mut enough) = (0, most as i32);
    let mut groups = within(enough);
    let least = alone + groups.len();
    let aim = if least <= keep { keep } else { few.max(least) };
    while alone + groups.len() < aim && enough - short > (extent / 128).max(1) as i32 {
        let reach = (short + enough) / 2;
        let nearer = within(reach);
        if alone + nearer.len() <= aim {
            (groups, enough) = (nearer, reach);
        } else {
            short = reach;
        }
    }
    // A step of the reach may take more than it has to.
    let mut spare = keep.saturating_sub(alone + groups.len());
    groups.retain(|group| {
        let undo = group.len() - 1 <= spare;
        spare -= if undo { group.len() - 1 } else { 0 };
        !undo
    });
    let mut features: Vec<Option<Merged<'a>>> = features.into_iter().map(Some).collect();
    let mut out: Vec<Merged<'a>> = Vec::with_capacity(groups.len());
    for mut group in groups {
        let first = (0..group.len()).min_by_key(|&at| {
            features[group[at] as usize]
                .as_ref()
                .map_or(usize::MAX, |m| m.members[0])
        });
        group.swap(0, first.unwrap_or(0));
        let mut members = group.iter().filter_map(|&i| features[i as usize].take());
        let Some(mut kept) = members.next() else {
            continue;
        };
        for m in members {
            kept.members.extend(m.members);
        }
        kept.absorbed = kept.members.len() - 1;
        out.push(kept);
    }
    out.extend(features.into_iter().flatten());
    out.sort_unstable_by_key(|m| m.members[0]);
    (out, least)
}

/// The features on `curve` in groups of up to [`COLLECTED`] that do not touch,
/// each in a box at most `reach` across.
fn groups_within(
    features: &[Merged<'_>],
    boxes: &[Option<[i32; 4]>],
    curve: &[(u64, u32)],
    reach: i32,
    mut touch: impl FnMut(u32, u32) -> bool,
) -> Vec<Vec<u32>> {
    type Box = [i32; 4];
    type Open = Vec<(Box, Vec<u32>)>;
    let meet = |a: &Box, b: &Box| a[0] <= b[2] && b[0] <= a[2] && a[1] <= b[3] && b[1] <= a[3];
    let around = |a: &Box, b: &Box| {
        let [x0, y0] = [a[0].min(b[0]), a[1].min(b[1])];
        [x0, y0, a[2].max(b[2]), a[3].max(b[3])]
    };
    let across = |b: &Box| i64::from(b[2] - b[0]).pow(2) + i64::from(b[3] - b[1]).pow(2);
    let reach = i64::from(reach).pow(2);
    let mut open: BTreeMap<(u16, MergeKind), Open> = BTreeMap::new();
    let mut groups: Vec<Vec<u32>> = Vec::new();
    for &(_, i) in curve {
        let m = &features[i as usize];
        let (Some(kind), Some(at)) = (merge_kind(&m.target.geom), &boxes[i as usize]) else {
            groups.push(vec![i]);
            continue;
        };
        let mut touches = |&j: &u32| boxes[j as usize].is_some_and(|b| meet(at, &b)) && touch(j, i);
        let open = open.entry((m.target.layer, kind)).or_default();
        let mut free = |(all, g): &(Box, Vec<u32>)| {
            across(&around(all, at)) <= reach
                && (kind == MergeKind::Line || !g.iter().any(&mut touches))
        };
        if let Some(n) = open.iter().position(&mut free) {
            let (all, group) = &mut open[n];
            *all = around(all, at);
            group.push(i);
            if group.len() == COLLECTED {
                groups.push(open.remove(n).1);
            }
        } else {
            if open.len() == OPEN {
                groups.push(open.remove(0).1);
            }
            open.push((*at, vec![i]));
        }
    }
    groups.extend(open.into_values().flatten().map(|(_, group)| group));
    groups
}

/// The gaps the threshold is chosen from: those of the members that can
/// merge (lines and polygons with a predecessor).
pub(super) fn mergeable_gaps(ordered: &[&Member], gaps: &[u64]) -> Vec<u64> {
    ordered
        .iter()
        .zip(gaps)
        .filter(|(m, &gap)| gap != GAP_NONE && merge_kind(&m.geom).is_some())
        .map(|(_, &gap)| gap)
        .collect()
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use geo::{
        coord, line_string, point, polygon, LineString, MultiLineString, MultiPolygon, Polygon,
        Rect,
    };

    use super::*;

    fn gap_to_rect(from: (f64, f64), rect: &Rect<f64>) -> u64 {
        {
            let (min, max) = (rect.min(), rect.max());
            gap_to_box(from, &TileBounds::new(min.x, min.y, max.x, max.y))
        }
    }

    fn member(seq: u64, geom: Geometry<f64>, gap: u64, layer: u16) -> (Member, u64) {
        let m = Member {
            key: 0,
            seq,
            rank: super::super::point_rank(seq),
            bbox: GapBox::of(&geom),
            geom,
            props: SharedProps::new(vec![(Arc::from("n"), crate::mvt::PropertyValue::UInt(seq))]),
            id: Some(seq * 10),
            layer,
        };
        (m, gap)
    }

    /// Partners at chosen gaps: each member's is the one of its kind and
    /// layer before it.
    fn runs(ordered: &[&Member], gaps: &[u64]) -> Partners {
        let like = |i: usize, j: usize| {
            ordered[i].layer == ordered[j].layer
                && merge_kind(&ordered[i].geom) == merge_kind(&ordered[j].geom)
        };
        let before = |i: usize| (0..i).rev().find(|&j| like(i, j));
        let gaps = (0..ordered.len()).map(|i| match (merge_kind(&ordered[i].geom), before(i)) {
            (Some(_), Some(_)) => gaps[i],
            _ => GAP_NONE,
        });
        let to: Vec<u32> = (0..ordered.len())
            .map(|i| before(i).unwrap_or(0) as u32)
            .collect();
        Partners::new(gaps.collect(), &to)
    }

    /// Features in strips, as in a file sorted over a box far wider than its
    /// data (#922): merged groups are as tall as they are wide, and no line of
    /// the curves' cells shows between them.
    #[test]
    fn members_in_strips_merge_into_compact_groups() {
        const N: usize = 96;
        let cells = || (0..N * N).map(|i| (i % N, i / N));
        // The curve of a box eight times as wide as tall: its runs are strips.
        let mut strips: Vec<_> = cells().collect();
        strips.sort_by_key(|&(x, y)| {
            crate::pmtiles_writer::xy_to_hilbert(10, x as u32, 8 * y as u32)
        });
        assert_compact(N, &strips);
        assert_compact(N, &cells().collect::<Vec<_>>());
    }

    /// The squares `cells` of an `n` by `n` grid, merged once.
    fn assert_compact(n: usize, cells: &[(usize, usize)]) {
        let at = |i: usize| (i * 100_000) as f64;
        let ms: Vec<Member> = (0..)
            .zip(cells)
            .map(|(seq, &(x, y))| {
                let (min, max) = ((at(x), at(y)), (at(x + 1), at(y + 1)));
                member(seq, Rect::new(min, max).into(), 0, 0).0
            })
            .collect();
        let ordered: Vec<&Member> = ms.iter().collect();
        let partners = Partners::of(&ordered);
        let mut gaps: Vec<u64> = partners.gaps.clone();
        gaps.retain(|&gap| gap != GAP_NONE);
        gaps.sort_unstable();
        let mingap = gaps[gaps.len() * 3 / 4] + 1;
        let merged = coalesce_members(&ordered, Some(&partners), mingap);
        assert!(merged.len() < ordered.len() / 3, "{} left", merged.len());
        let (mut wide, mut tall, mut groups) = (0, 0, 0);
        // How many groups cross each column's edge.
        let mut across = vec![0; n];
        for m in merged.iter().filter(|m| m.absorbed > 0) {
            let span = |axis: &dyn Fn((usize, usize)) -> usize| {
                let on = || m.members.iter().map(|&i| axis(cells[i]));
                (on().min().unwrap(), on().max().unwrap())
            };
            let ((x0, x1), (y0, y1)) = (span(&|c| c.0), span(&|c| c.1));
            wide += x1 - x0 + 1;
            tall += y1 - y0 + 1;
            groups += 1;
            across[x0 + 1..=x1].iter_mut().for_each(|c| *c += 1);
        }
        let shape = wide as f64 / tall as f64;
        assert!((0.9..1.1).contains(&shape), "{shape} times as wide as tall");
        assert!(wide < 6 * groups, "{} wide", wide / groups);
        let mean = across.iter().sum::<usize>() / n;
        let least = across[4..n - 4].iter().min().unwrap();
        assert!(
            *least > mean / 3,
            "{least} cross an edge, {mean} on average"
        );
    }

    /// A tile whose polygons all overlap can still merge to one feature.
    #[test]
    fn a_pile_can_merge_to_one_feature() {
        let stacked: Vec<Member> = (0..5)
            .map(|i| {
                let x = i as f64 * 10.0;
                member(i, Rect::new((x, 0.0), (x + 100.0, 100.0)).into(), 0, 0).0
            })
            .collect();
        let ordered: Vec<&Member> = stacked.iter().collect();
        let partners = Partners::of(&ordered);
        assert_eq!(
            coalesce_members(&ordered, Some(&partners), GAP_NONE).len(),
            1
        );
    }

    fn square(x: f64) -> Geometry<f64> {
        Geometry::Polygon(polygon![
            (x: x, y: 0.0), (x: x + 1.0, y: 0.0), (x: x + 1.0, y: 1.0), (x: x, y: 1.0), (x: x, y: 0.0)
        ])
    }

    fn line(x: f64) -> Geometry<f64> {
        Geometry::LineString(line_string![(x: x, y: 0.0), (x: x + 1.0, y: 1.0)])
    }

    /// The one multi-geometry `m` draws: the target's parts, then every absorbed
    /// member's. The encoder's reference: it never builds it.
    fn concat_geometry(m: &Merged<'_>) -> Geometry<f64> {
        let target = &m.target.geom;
        if m.absorbed == 0 {
            return target.clone();
        }
        let absorbed = m.members[1..].iter().map(|&i| m.ordered[i]);
        match merge_kind(target) {
            Some(MergeKind::Polygon) => {
                let mut polys: Vec<Polygon<f64>> = Vec::new();
                push_polygons(target, &mut polys);
                for m in absorbed {
                    push_polygons(&m.geom, &mut polys);
                }
                Geometry::MultiPolygon(MultiPolygon(polys))
            }
            Some(MergeKind::Line) => {
                let mut lines: Vec<LineString<f64>> = Vec::new();
                push_lines(target, &mut lines);
                for m in absorbed {
                    push_lines(&m.geom, &mut lines);
                }
                Geometry::MultiLineString(MultiLineString(lines))
            }
            // Points and collections are never merge targets.
            None => target.clone(),
        }
    }

    fn push_polygons(g: &Geometry<f64>, out: &mut Vec<Polygon<f64>>) {
        match g {
            Geometry::Polygon(p) => out.push(p.clone()),
            Geometry::MultiPolygon(mp) => out.extend(mp.0.iter().cloned()),
            Geometry::Rect(r) => out.push(r.to_polygon()),
            Geometry::Triangle(t) => out.push(t.to_polygon()),
            _ => {}
        }
    }

    fn push_lines(g: &Geometry<f64>, out: &mut Vec<LineString<f64>>) {
        match g {
            Geometry::LineString(l) => out.push(l.clone()),
            Geometry::MultiLineString(ml) => out.extend(ml.0.iter().cloned()),
            Geometry::Line(l) => out.push(LineString::from(vec![l.start, l.end])),
            _ => {}
        }
    }

    fn polygon_count(g: &Geometry<f64>) -> usize {
        match g {
            Geometry::Polygon(_) => 1,
            Geometry::MultiPolygon(mp) => mp.0.len(),
            _ => 0,
        }
    }

    /// A merged feature encodes to what its concatenated geometry does:
    /// polygons that overlap, touch, have a hole or vanish on the grid, and
    /// lines of one part, of many, and too short to draw.
    #[test]
    fn a_merged_feature_encodes_as_its_concatenation() {
        let tb = TileBounds::new(0., 0., 64., 64.);
        let shift = |g: Geometry<f64>, x: f64| {
            use geo::MapCoords;
            g.map_coords(|c| coord! { x: c.x * 4. + x, y: c.y * 4. + 7. })
        };
        let hole = Geometry::Polygon(Polygon::new(
            LineString::from(vec![(0., 0.), (9., 0.), (9., 9.), (0., 9.), (0., 0.)]),
            vec![LineString::from(vec![
                (3., 3.),
                (6., 3.),
                (6., 6.),
                (3., 3.),
            ])],
        ));
        let tiny = Geometry::Rect(geo::Rect::new((40., 40.), (40.0001, 40.0001)));
        let polygons = [
            shift(square(0.), 1.),
            shift(square(0.), 3.),
            Geometry::MultiPolygon(MultiPolygon(vec![])),
            hole,
            tiny.clone(),
            Geometry::MultiPolygon(MultiPolygon(
                [shift(square(0.), 20.), shift(square(0.), 24.)]
                    .map(|g| Polygon::try_from(g).unwrap())
                    .to_vec(),
            )),
        ];
        let part = LineString::from(vec![(5., 5.), (9., 30.), (2., 1.)]);
        let point = LineString::from(vec![(5., 5.)]);
        let lines = [
            shift(line(0.), 1.),
            Geometry::MultiLineString(MultiLineString(vec![part.clone(), point.clone(), part])),
            Geometry::LineString(point.clone()),
            Geometry::Line(geo::Line::new((1., 2.), (3., 4.))),
        ];
        let empty = || Geometry::MultiPolygon(MultiPolygon(vec![]));
        for (geoms, drawn) in [
            (polygons.to_vec(), true),
            (lines.to_vec(), true),
            (vec![tiny.clone(), tiny], false),
            (
                vec![
                    Geometry::LineString(point.clone()),
                    Geometry::LineString(point),
                ],
                false,
            ),
            (vec![empty(), empty()], false),
        ] {
            let (ms, gaps): (Vec<Member>, Vec<u64>) = (0..)
                .zip(geoms)
                .map(|(i, g)| member(i, g, if i == 0 { GAP_NONE } else { 1 }, 0))
                .unzip();
            let ordered: Vec<&Member> = ms.iter().collect();
            let merged = coalesce_members(&ordered, Some(&runs(&ordered, &gaps)), 2);
            assert_eq!(merged.len(), 1);
            let silent = &crate::diagnostics::Diagnostics::silent();
            let whole = concat_geometry(&merged[0]);
            let want = EncodedFeatureGeometry::encode(&whole, &tb, 4096, silent);
            let got = merged[0].encode(&tb, 4096, silent);
            assert_eq!(matches!(got, EncodedFeatureGeometry::Parts(_)), drawn);
            assert_eq!(got, want);
        }
    }

    #[test]
    fn mutation_regression_merged_coords_count() {
        // An unabsorbed Rect has four coordinates; once concatenated it is
        // represented by a closed five-coordinate polygon ring.
        let (ms, gaps): (Vec<Member>, Vec<u64>) = [
            member(
                0,
                Geometry::Rect(geo::Rect::new((0., 0.), (1., 1.))),
                GAP_NONE,
                0,
            ),
            member(
                1,
                Geometry::Triangle(geo::Triangle::new(
                    coord! { x: 2., y: 0. },
                    coord! { x: 3., y: 0. },
                    coord! { x: 2., y: 1. },
                )),
                1,
                0,
            ),
            member(2, square(4.), 1, 0),
        ]
        .into_iter()
        .unzip();
        let ordered: Vec<_> = ms.iter().collect();
        let separate = coalesce_members(&ordered, Some(&runs(&ordered, &gaps)), 0);
        assert_eq!(
            separate
                .iter()
                .map(Merged::coords_count)
                .collect::<Vec<_>>(),
            [4, 3, 5]
        );
        let merged = coalesce_members(&ordered, Some(&runs(&ordered, &gaps)), 2);
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].absorbed, 2);
        assert_eq!(merged[0].coords_count(), 14);
        assert_eq!(concat_geometry(&merged[0]).coords_count(), 14);
    }

    #[test]
    fn mutation_regression_tile_feature_coords_count_forwards() {
        use super::super::TileFeature;

        fn count<T: TileFeature>(feature: T) -> usize {
            feature.coords_count()
        }

        let (ms, gaps): (Vec<Member>, Vec<u64>) =
            [member(0, line(0.), GAP_NONE, 0), member(1, line(2.), 1, 0)]
                .into_iter()
                .unzip();
        let ordered: Vec<_> = ms.iter().collect();
        for (threshold, expected) in [(0, 2), (2, 4)] {
            let merged = coalesce_members(&ordered, Some(&runs(&ordered, &gaps)), threshold);
            assert_eq!(TileFeature::coords_count(&merged[0]), expected);
            assert_eq!(count(&merged[0]), expected);
        }
    }

    #[test]
    fn gap_is_the_farthest_corner_squared() {
        let from = (0.0, 0.0);
        let near = Rect::new(coord! { x: 0.0, y: 0.0 }, coord! { x: 3.0, y: 4.0 });
        assert_eq!(gap_to_rect(from, &near), 25);
        let far = Rect::new(coord! { x: -30.0, y: -40.0 }, coord! { x: 3.0, y: 4.0 });
        assert_eq!(gap_to_rect(from, &far), 2500);
    }

    #[test]
    fn gap_saturates_below_gap_none() {
        const H: f64 = crate::world::HALF_WORLD;
        let from = (-H, H);
        let world = Rect::new(coord! { x: -H, y: -H }, coord! { x: H, y: H });
        // dx² + dy² is 2^65 here, past u64.
        assert_eq!(gap_to_rect(from, &world), GAP_NONE - 1);
    }

    /// The gaps of features `x`, 400 units wide, in one tile.
    fn gaps_at(xs: &[(f64, u16)]) -> Vec<u64> {
        let ms: Vec<Member> = xs
            .iter()
            .map(|&(x, layer)| {
                let rect = Rect::new(coord! { x: x, y: 0.0 }, coord! { x: x + 400.0, y: 400.0 });
                member(0, rect.into(), 0, layer).0
            })
            .collect();
        tile_gaps(&ms.iter().collect::<Vec<_>>())
    }

    #[test]
    fn a_gap_runs_from_the_member_before_in_the_layer() {
        let gap = |from: f64, x: f64| {
            let b = TileBounds::new(x, 0.0, x + 400.0, 400.0);
            gap_to_box((from + 200.0, 200.0), &b)
        };
        assert_eq!(
            gaps_at(&[(0.0, 0), (1000.0, 0), (-800.0, 0), (0.0, 1), (4000.0, 1)]),
            [
                GAP_NONE,
                gap(0.0, 1000.0),
                gap(1000.0, -800.0),
                GAP_NONE,
                gap(0.0, 4000.0)
            ]
        );
    }

    /// A feature past the date line keeps its place, two worlds out.
    #[test]
    fn a_box_past_the_world_keeps_its_place() {
        let far = 1.5 * crate::world::WORLD;
        assert_eq!(
            gaps_at(&[(far, 0), (far + 1000.0, 0)]),
            gaps_at(&[(0.0, 0), (1000.0, 0)])
        );
    }

    #[test]
    fn a_member_without_a_box_has_no_gap_and_is_no_predecessor() {
        let (mut a, _) = member(0, square(0.0), 0, 0);
        let (b, _) = member(1, square(8.0), 0, 0);
        a.bbox = GapBox::NONE;
        assert_eq!(tile_gaps(&[&b, &a, &b])[1], GAP_NONE);
        assert_eq!(tile_gaps(&[&b, &a, &b])[2], tile_gaps(&[&b, &b])[1]);
    }

    #[test]
    fn dense_polygons_merge_into_the_previous_kept_polygon() {
        let (ms, gaps): (Vec<Member>, Vec<u64>) = [
            member(0, square(0.0), GAP_NONE, 0),
            member(1, square(1.0), 5, 0),
            member(2, square(2.0), 50, 0),
            member(3, square(3.0), 5, 0),
        ]
        .into_iter()
        .unzip();
        let ordered: Vec<&Member> = ms.iter().collect();
        let out = coalesce_members(&ordered, Some(&runs(&ordered, &gaps)), 10);
        let seqs: Vec<u64> = out.iter().map(|m| m.target.seq).collect();
        assert_eq!(
            seqs,
            [0, 2],
            "gaps below 10 merge into the kept polygon before them"
        );
        assert_eq!(out[0].absorbed, 1);
        assert_eq!(polygon_count(&concat_geometry(&out[0])), 2);
        assert_eq!(out[1].absorbed, 1);
        // The kept member's id and attributes win.
        assert_eq!(out[0].target.id, Some(0));
        assert_eq!(
            out[0].props().iter().next().unwrap().1.to_owned(),
            crate::mvt::PropertyValue::UInt(0)
        );
    }

    #[test]
    fn zero_threshold_merges_nothing() {
        let (ms, gaps): (Vec<Member>, Vec<u64>) = [
            member(0, square(0.0), GAP_NONE, 0),
            member(1, square(1.0), 0, 0),
        ]
        .into_iter()
        .unzip();
        let ordered: Vec<&Member> = ms.iter().collect();
        let out = coalesce_members(&ordered, Some(&runs(&ordered, &gaps)), 0);
        assert_eq!(out.len(), 2);
        assert!(out.iter().all(|m| m.absorbed == 0));
    }

    #[test]
    fn points_and_collections_never_merge() {
        let (ms, gaps): (Vec<Member>, Vec<u64>) = [
            member(0, Geometry::Point(point!(x: 0.0, y: 0.0)), GAP_NONE, 0),
            member(1, Geometry::Point(point!(x: 0.1, y: 0.0)), 1, 0),
            member(
                2,
                Geometry::GeometryCollection(geo::GeometryCollection(vec![square(0.0)])),
                1,
                0,
            ),
        ]
        .into_iter()
        .unzip();
        let ordered: Vec<&Member> = ms.iter().collect();
        assert_eq!(
            coalesce_members(&ordered, Some(&runs(&ordered, &gaps)), u64::MAX).len(),
            3
        );
    }

    #[test]
    fn merges_stay_within_kind_and_layer() {
        let (ms, gaps): (Vec<Member>, Vec<u64>) = [
            member(0, square(0.0), GAP_NONE, 0),
            member(1, line(1.0), GAP_NONE, 0),
            member(2, square(2.0), 1, 1), // layer 1 has no polygon yet: kept
            member(3, square(3.0), 1, 0), // into seq 0, not the layer-1 polygon
            member(4, line(4.0), 1, 0),   // into the line, not a polygon
        ]
        .into_iter()
        .unzip();
        let ordered: Vec<&Member> = ms.iter().collect();
        let out = coalesce_members(&ordered, Some(&runs(&ordered, &gaps)), 10);
        let seqs: Vec<(u64, usize)> = out.iter().map(|m| (m.target.seq, m.absorbed)).collect();
        assert_eq!(seqs, [(0, 1), (1, 1), (2, 0)]);
        assert!(
            matches!(concat_geometry(&out[1]), Geometry::MultiLineString(ml) if ml.0.len() == 2)
        );
        // Each feature names its members by their index in `ordered`, kept
        // member first, in the order their parts are appended (#758).
        let members: Vec<&[usize]> = out.iter().map(|m| m.members.as_slice()).collect();
        assert_eq!(members, [&[0, 3][..], &[1, 4], &[2]]);
    }

    #[test]
    fn coalesce_is_deterministic() {
        let (ms, gaps): (Vec<Member>, Vec<u64>) = (0..200)
            .map(|i| member(i, square(i as f64), (i * 7919) % 97, (i % 3) as u16))
            .unzip();
        let ordered: Vec<&Member> = ms.iter().collect();
        let a: Vec<(u64, usize)> = coalesce_members(&ordered, Some(&runs(&ordered, &gaps)), 40)
            .iter()
            .map(|m| (m.target.seq, m.absorbed))
            .collect();
        let b: Vec<(u64, usize)> = coalesce_members(&ordered, Some(&runs(&ordered, &gaps)), 40)
            .iter()
            .map(|m| (m.target.seq, m.absorbed))
            .collect();
        assert_eq!(a, b);
    }

    /// Two members are in one group from the threshold `joins_at` gives.
    #[test]
    fn members_join_at_the_threshold_told() {
        let place = |i: u64| f64::from((i * 7_919 % 10_007) as u32);
        let ms: Vec<Member> = (0..60)
            .map(|i| member(i, square(place(i)), 0, 0).0)
            .collect();
        let ordered: Vec<&Member> = ms.iter().collect();
        let partners = Partners::of(&ordered);
        for a in 0..60 {
            for b in 0..a {
                let at = partners.joins_at(a, b);
                assert_eq!(partners.root(a, at), partners.root(b, at), "{a} {b}");
                assert_ne!(
                    partners.root(a, at - 1),
                    partners.root(b, at - 1),
                    "{a} {b}"
                );
            }
        }
    }

    /// #922: groups by the partners themselves, however long the way, are the
    /// groups told; and no way told is long.
    #[test]
    fn groups_do_not_depend_on_how_far_partners_lead() {
        const N: usize = 4_096;
        let hash = |i: usize| xxhash_rust::xxh3::xxh3_64(&i.to_le_bytes());
        let one_way: Vec<u32> = (0..N as u32).map(|i| i.saturating_sub(1)).collect();
        let any: Vec<u32> = (0..N).map(|i| (hash(i) % i.max(1) as u64) as u32).collect();
        for to in [one_way, any] {
            // Few enough gaps that many are equal.
            let gap = |i: usize| match i % 100 {
                0 => GAP_NONE,
                _ => hash(!i) % 50,
            };
            let gaps: Vec<u64> = (0..N).map(gap).collect();
            let partners = Partners::new(gaps.clone(), &to);
            for mingap in [0, 1, 7, 49, 50, GAP_NONE] {
                let (ends, counts) = crate::valve_counter::measure(|| {
                    (0..N).map(|i| partners.root(i, mingap)).collect::<Vec<_>>()
                });
                assert!(counts.root_steps <= N * 12, "{}", counts.root_steps);
                let mut group: Vec<usize> = (0..N).collect();
                let mut seen = HashMap::new();
                for i in 0..N {
                    if gaps[i] < mingap {
                        group[i] = group[to[i] as usize];
                    }
                    assert_eq!(*seen.entry(ends[i]).or_insert(group[i]), group[i]);
                }
                let groups = (0..N).filter(|&i| group[i] == i).count();
                assert_eq!(seen.len(), groups);
                let near = |a: usize| (a, hash(a) as usize % N);
                for (a, b) in (0..N).map(near) {
                    assert_eq!(
                        partners.joins_at(a, b) <= mingap,
                        group[a] == group[b] || mingap == GAP_NONE
                    );
                }
            }
        }
    }

    /// No two boxes of a collected feature touch, each feature is in one, and
    /// they are full where there are enough apart.
    #[test]
    fn collected_features_lie_apart() {
        const N: usize = 64;
        let ms: Vec<Member> = (0..(N * N) as u64)
            .map(|i| member(i, square(i as f64), 0, 0).0)
            .collect();
        let ordered: Vec<&Member> = ms.iter().collect();
        // A coverage: each cell touches the eight around it.
        let boxes: Vec<_> = (0..N * N)
            .map(|i| ((i % N) as i32 * 10, (i / N) as i32 * 10))
            .map(|(x, y)| Some([x, y, x + 10, y + 10]))
            .collect();
        let (out, _) = collect_apart(
            coalesce_members(&ordered, None, 0),
            &boxes,
            |_, _| true,
            4096,
            (0, 0),
        );
        assert!(out.len() < 2 * N * N / COLLECTED, "{} left", out.len());
        let mut seen: Vec<usize> = Vec::new();
        for m in &out {
            assert_eq!(m.absorbed + 1, m.members.len());
            assert!(m.members.len() <= COLLECTED);
            assert_eq!(Some(&m.members[0]), m.members.iter().min());
            for (at, &a) in m.members.iter().enumerate() {
                for &b in &m.members[..at] {
                    let apart = (a % N).abs_diff(b % N).max((a / N).abs_diff(b / N));
                    assert!(apart > 1, "{a} and {b} touch");
                }
            }
            seen.extend(&m.members);
        }
        seen.sort_unstable();
        assert!(seen.into_iter().eq(0..N * N));
        assert!(out.windows(2).all(|w| w[0].members[0] < w[1].members[0]));
    }

    /// A click lights all of a collected feature, so it stays in one place: it
    /// does not take a few of each of many dense places far apart (#922).
    #[test]
    fn a_collected_feature_stays_in_one_place() {
        const PLACES: usize = 400;
        let ms: Vec<Member> = (0..(PLACES * 5) as u64)
            .map(|i| member(i, square(i as f64), 0, 0).0)
            .collect();
        let ordered: Vec<&Member> = ms.iter().collect();
        let boxes: Vec<_> = (0..PLACES * 5)
            .map(|i| (i / 5, (i % 5) as i32 * 20))
            .map(|(p, y)| ((p % 20) as i32 * 1_000, (p / 20) as i32 * 1_000 + y))
            .map(|(x, y)| Some([x, y, x + 10, y + 10]))
            .collect();
        let (out, _) = collect_apart(
            coalesce_members(&ordered, None, 0),
            &boxes,
            |_, _| true,
            4096,
            (0, 0),
        );
        // A walk along the curve may leave a place and come back.
        assert!(out.len() <= PLACES + PLACES / 50, "{}", out.len());
        for m in &out {
            assert!(m.members.iter().all(|i| i / 5 == m.members[0] / 5));
        }
    }

    /// On a tiny grid too the search for the reach ends.
    #[test]
    fn collecting_ends_on_a_tiny_grid() {
        let ms: Vec<Member> = (0..64)
            .map(|i| member(i, square(i as f64), 0, 0).0)
            .collect();
        let ordered: Vec<&Member> = ms.iter().collect();
        let boxes: Vec<_> = (0..64).map(|i| Some([i, 0, i, 1])).collect();
        for extent in [1, 16, 64, 127, 128] {
            for keep in 0..64 {
                let all = coalesce_members(&ordered, None, 0);
                collect_apart(all, &boxes, |_, _| false, extent, (keep, 0));
            }
        }
    }

    /// Without a polygon there is no border to spare, and joining is all that
    /// is left; polygons that share none have none to erase.
    #[test]
    fn a_tile_without_borders_is_told_from_one_without_polygons() {
        let (m, _) = member(0, square(0.0), 0, 0);
        let partners = Partners::of(&[&m]);
        assert_eq!(partners.for_vertices(&[], 0.5), (GAP_NONE, 0.0));
        for fraction in [0.5, 1.0] {
            let (at, of_borders) = partners.for_vertices(&[((0, 0), 0)], fraction);
            assert_eq!((at, of_borders), (GAP_NONE, f64::INFINITY));
        }
    }

    #[test]
    fn in_order_a_member_joins_the_last_of_its_layer_and_kind() {
        let line = |x: f64| line_string![(x: x, y: 0.0), (x: x + 1.0, y: 0.0)].into();
        let point = Geometry::Point(point!(x: 2.0, y: 0.0));
        let ms = [
            member(0, line(0.0), 0, 0).0,
            member(1, point, 0, 0).0,
            member(2, line(4.0), 0, 0).0,
            member(3, line(9.0), 0, 0).0,
            member(4, line(9.0), 0, 1).0,
        ];
        let ordered: Vec<&Member> = ms.iter().collect();
        let partners = Partners::in_order(&ordered);
        assert_eq!(partners.sorted_gaps().len(), 2);
        let all = coalesce_members(&ordered, Some(&partners), GAP_NONE);
        let groups: Vec<_> = all.into_iter().map(|m| m.members).collect();
        assert_eq!(groups, [vec![0, 2, 3], vec![1], vec![4]]);
    }

    /// The same tile comes out the same: which of the surplus is undone does
    /// not hang on the order of a hash map (#922).
    #[test]
    fn layers_are_collected_alike_each_time() {
        let ms: Vec<Member> = (0..64)
            .map(|i| member(i, square(i as f64), 0, i as u16 % 8).0)
            .collect();
        let ordered: Vec<&Member> = ms.iter().collect();
        let boxes: Vec<_> = (0..64).map(|i| Some([i, 0, i + 1, 1])).collect();
        let collect = || {
            let all = coalesce_members(&ordered, None, 0);
            let (out, _) = collect_apart(all, &boxes, |_, _| false, 4096, (30, 0));
            out.into_iter().map(|m| m.members).collect::<Vec<_>>()
        };
        let first = collect();
        assert!((0..20).all(|_| collect() == first));
    }

    /// Features are collected no further apart than it takes.
    #[test]
    fn collecting_reaches_no_further_than_it_has_to() {
        let ms: Vec<Member> = (0..4_096)
            .map(|i| member(i, square(i as f64), 0, 0).0)
            .collect();
        let ordered: Vec<&Member> = ms.iter().collect();
        let boxes: Vec<_> = (0..4_096)
            .map(|i| (i % 64 * 64, i / 64 * 64))
            .map(|(x, y)| Some([x, y, x + 10, y + 10]))
            .collect();
        let widest = |keep, few| {
            let all = coalesce_members(&ordered, None, 0);
            let (out, _) = collect_apart(all, &boxes, |_, _| true, 4096, (keep, few));
            assert!(out.len() <= keep.max(few).max(200), "{}", out.len());
            let across = |m: &Merged<'_>| {
                let of = |f: fn(usize) -> usize| {
                    let at = m.members.iter().map(|&i| f(i));
                    at.clone().max().unwrap() - at.min().unwrap()
                };
                of(|i| i % 64).max(of(|i| i / 64))
            };
            out.iter().map(across).max().unwrap()
        };
        assert!(widest(2_000, 0) <= 2);
        assert!(widest(0, 1_000) <= 4);
        // It cannot leave 10, and does not try for them.
        assert!(widest(10, 1_000) <= 4);
        assert!(widest(0, 0) > 4);
    }

    #[test]
    fn mergeable_gaps_skip_points_and_gap_none() {
        let (ms, gaps): (Vec<Member>, Vec<u64>) = [
            member(0, square(0.0), GAP_NONE, 0),
            member(1, square(1.0), 3, 0),
            member(2, Geometry::Point(point!(x: 0.0, y: 0.0)), 4, 0),
        ]
        .into_iter()
        .unzip();
        let ordered: Vec<&Member> = ms.iter().collect();
        assert_eq!(mergeable_gaps(&ordered, &gaps), [3]);
    }
}
