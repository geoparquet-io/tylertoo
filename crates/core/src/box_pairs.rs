//! The one search for pairs of boxes that meet, shared by every validity
//! and crossing check that needs edge or part pairs: the integer tile
//! checks (`mvt`, `mvt::tile_polygon`) and the f64 ring checks (`clip`,
//! `overview::simplify` through `clip::any_edge_pair`), and the coverage
//! fill's grouping of touching shapes.

use std::cmp::Ordering;

/// A box coordinate the sweep can sort: a total order, so an f64 NaN sorts
/// (last) instead of breaking the sort.
pub(crate) trait SweepCoord: Copy + PartialOrd {
    fn sweep_cmp(&self, other: &Self) -> Ordering;
}

impl SweepCoord for i32 {
    fn sweep_cmp(&self, other: &Self) -> Ordering {
        self.cmp(other)
    }
}

impl SweepCoord for f64 {
    fn sweep_cmp(&self, other: &Self) -> Ordering {
        self.total_cmp(other)
    }
}

#[cfg(test)]
thread_local! {
    /// Box pairs a sweep compared, on this thread.
    pub(crate) static SWEEP_CANDIDATES: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// Visit every pair of boxes that meet, once, and stop at the first pair
/// `hit` accepts. A plane sweep over x: boxes are sorted by their min x and
/// each is paired with the following ones until their min x passes its max
/// x, so the work is O(n log n + k) for k box-meeting pairs rather than
/// O(n²). Which of a pair comes first in `hit(i, j)` follows the sort, not
/// the input order.
pub(crate) fn any_box_pair<T: SweepCoord>(
    boxes: &[(T, T, T, T)],
    mut hit: impl FnMut(usize, usize) -> bool,
) -> bool {
    let mut order: Vec<u32> = (0..boxes.len() as u32).collect();
    order.sort_unstable_by(|&a, &b| boxes[a as usize].0.sweep_cmp(&boxes[b as usize].0));
    for (p, &i) in order.iter().enumerate() {
        let bi = boxes[i as usize];
        for &j in &order[p + 1..] {
            let bj = boxes[j as usize];
            if bj.0 > bi.2 {
                break;
            }
            #[cfg(test)]
            SWEEP_CANDIDATES.with(|c| c.set(c.get() + 1));
            // Written as "not apart" so a NaN coordinate still reaches `hit`.
            if !(bi.3 < bj.1 || bj.3 < bi.1) && hit(i as usize, j as usize) {
                return true;
            }
        }
    }
    false
}

/// Boxes per horizontal strip in [`swept_pairs`].
const STRIP_BOXES: usize = 256;

/// Boxes from which [`par_meeting_pairs`], and the checks a caller makes on
/// each box before it, run on rayon's workers.
/// Below it the work is microseconds, less than starting the helpers costs.
pub(crate) const PAR_BOXES: usize = 2 * STRIP_BOXES;

/// Most strips [`swept_pairs`] cuts the boxes' y range into.
const MAX_STRIPS: usize = 1024;

/// Mean boxes sharing a box's x range below which [`swept_pairs`] keeps
/// the x sweep.
const X_SWEEP_DENSITY: i64 = 8;

type IBox = (i32, i32, i32, i32);

/// Boxes in a [`Block`].
const LANES: usize = 8;

/// Boxes up to which [`any_meeting_pair`] compares every pair: a tree or a
/// sort costs more.
const PAIRWISE_BOXES: usize = 16;

/// Pairs a node of a [`BoxTree`] may be expected to meet on its level before
/// the boxes are swept instead.
const MAX_NODE_PAIRS: f64 = 16.0;

/// Every pair of [`any_box_pair`], in no fixed order and either way round:
/// `hit` stops the search by returning true.
///
/// PERF (#922): edges follow each other along a ring, and parts mostly the
/// input's spatial order, so neighbours in the list are neighbours on the
/// tile. A tree over runs of [`LANES`] boxes then finds the pairs without a
/// sort, comparing a box with a whole run at once. Where the list has no such
/// order the boxes are swept ([`swept_pairs`]).
pub(crate) fn any_meeting_pair(boxes: &[IBox], mut hit: impl FnMut(usize, usize) -> bool) -> bool {
    if boxes.len() <= PAIRWISE_BOXES {
        #[cfg(test)]
        SWEEP_CANDIDATES.with(|c| c.set(c.get() + (boxes.len() * boxes.len() / 2) as u64));
        return boxes.iter().enumerate().any(|(i, a)| {
            (i + 1..boxes.len()).any(|j| {
                let b = &boxes[j];
                (a.0 <= b.2) & (b.0 <= a.2) & (a.1 <= b.3) & (b.1 <= a.3) && hit(i, j)
            })
        });
    }
    match BoxTree::of(boxes) {
        Some(tree) => tree.join(tree.root(), &mut hit),
        None => swept_pairs(boxes, hit),
    }
}

/// [`LANES`] boxes, a column a side, so one box is compared with all of them
/// in a few vector instructions.
#[derive(Clone, Copy)]
struct Block {
    x0: [i32; LANES],
    y0: [i32; LANES],
    x1: [i32; LANES],
    y1: [i32; LANES],
}

impl Block {
    /// Up to [`LANES`] boxes; the lanes left over meet nothing.
    fn of(boxes: &[IBox]) -> Self {
        let mut block = Self {
            x0: [i32::MAX; LANES],
            y0: [i32::MAX; LANES],
            x1: [i32::MIN; LANES],
            y1: [i32::MIN; LANES],
        };
        for (k, b) in boxes.iter().enumerate() {
            (block.x0[k], block.y0[k], block.x1[k], block.y1[k]) = *b;
        }
        block
    }

    fn bounds(&self) -> IBox {
        let min = |v: &[i32; LANES]| v.iter().fold(i32::MAX, |a, &b| a.min(b));
        let max = |v: &[i32; LANES]| v.iter().fold(i32::MIN, |a, &b| a.max(b));
        (min(&self.x0), min(&self.y0), max(&self.x1), max(&self.y1))
    }

    fn get(&self, k: usize) -> IBox {
        (self.x0[k], self.y0[k], self.x1[k], self.y1[k])
    }

    /// The lanes that meet `b`, a bit each.
    #[inline]
    fn meeting(&self, b: IBox) -> u32 {
        #[cfg(test)]
        SWEEP_CANDIDATES.with(|c| c.set(c.get() + LANES as u64));
        let mut lanes = 0;
        for k in 0..LANES {
            let meets = (self.x0[k] <= b.2)
                & (b.0 <= self.x1[k])
                & (self.y0[k] <= b.3)
                & (b.1 <= self.y1[k]);
            lanes |= u32::from(meets) << k;
        }
        lanes
    }
}

/// Two blocks of one level, `a <= b`, whose boxes are to be paired.
#[derive(Clone, Copy)]
struct BlockPair {
    level: usize,
    a: usize,
    b: usize,
}

/// Runs of boxes in list order, and runs of those runs, up to one block.
/// Lane `k` of block `i` is block `LANES * i + k` of the level below, or that
/// box on level 0.
struct BoxTree(Vec<Vec<Block>>);

impl BoxTree {
    /// `None` where the runs overlap so much that the list has no spatial
    /// order to use: with `m` runs a level, spread evenly, each is expected
    /// to meet `2 * widths * heights / (m * area)` others.
    fn of(boxes: &[IBox]) -> Option<Self> {
        let blocks =
            |boxes: &[IBox]| -> Vec<Block> { boxes.chunks(LANES).map(Block::of).collect() };
        let mut levels = vec![blocks(boxes)];
        while levels[levels.len() - 1].len() > 1 {
            let bounds: Vec<IBox> = levels[levels.len() - 1].iter().map(Block::bounds).collect();
            let len = |lo: i32, hi: i32| (i64::from(hi) - i64::from(lo) + 1) as f64;
            let (mut all, mut widths, mut heights) = (bounds[0], 0.0, 0.0);
            for b in &bounds {
                all = (
                    all.0.min(b.0),
                    all.1.min(b.1),
                    all.2.max(b.2),
                    all.3.max(b.3),
                );
                widths += len(b.0, b.2);
                heights += len(b.1, b.3);
            }
            let area = len(all.0, all.2) * len(all.1, all.3);
            if 2.0 * widths * heights > MAX_NODE_PAIRS * bounds.len() as f64 * area {
                return None;
            }
            levels.push(blocks(&bounds));
        }
        Some(Self(levels))
    }

    fn root(&self) -> BlockPair {
        BlockPair {
            level: self.0.len() - 1,
            a: 0,
            b: 0,
        }
    }

    /// Give `hit` the meeting pairs between the entries of two blocks: boxes
    /// on level 0, blocks of the level below above it.
    #[inline]
    fn entries(&self, at: BlockPair, mut hit: impl FnMut(usize, usize) -> bool) -> bool {
        let BlockPair { level, a, b } = at;
        let (from, to) = (&self.0[level][a], &self.0[level][b]);
        let mut rows = if a == b {
            (1 << LANES) - 1
        } else {
            from.meeting(to.bounds())
        };
        while rows != 0 {
            let i = rows.trailing_zeros() as usize;
            rows &= rows - 1;
            let mut lanes = to.meeting(from.get(i));
            if a == b {
                // Each pair once; a box is no pair of its own, a block is.
                lanes &= (!0 << i) << u32::from(level == 0);
            }
            while lanes != 0 {
                let j = lanes.trailing_zeros() as usize;
                lanes &= lanes - 1;
                if hit(a * LANES + i, b * LANES + j) {
                    return true;
                }
            }
        }
        false
    }

    /// Give `hit` every meeting pair of boxes under two blocks.
    fn join(&self, at: BlockPair, hit: &mut impl FnMut(usize, usize) -> bool) -> bool {
        if at.level == 0 {
            return self.entries(at, hit);
        }
        let level = at.level - 1;
        self.entries(at, |a, b| self.join(BlockPair { level, a, b }, hit))
    }

    /// The block pairs [`Self::join`] visits on the highest level that has
    /// `count` of them, or on the lowest.
    fn frontier(&self, count: usize) -> Vec<BlockPair> {
        let mut pairs = vec![self.root()];
        while pairs.len() < count && pairs[0].level > 0 {
            let level = pairs[0].level - 1;
            let mut below = Vec::new();
            for &at in &pairs {
                self.entries(at, |a, b| {
                    below.push(BlockPair { level, a, b });
                    false
                });
            }
            pairs = below;
        }
        pairs
    }
}

/// [`any_box_pair`] in horizontal strips: the same pairs, each with the same
/// one first in `hit(i, j)`, but not in the same order. Each strip runs the
/// x sweep over the boxes that reach it, and a pair is visited only in the
/// strip holding the bottom of the two boxes' overlap; a box reaching more
/// than two strips is paired by the x sweep instead. An x-only sweep pairs
/// every box with all the boxes that share its x range, however far apart
/// in y: on a merged feature spanning the tile (#772) that is about 170
/// candidates per pair that meets.
pub(crate) fn swept_pairs(
    boxes: &[(i32, i32, i32, i32)],
    mut hit: impl FnMut(usize, usize) -> bool,
) -> bool {
    let Some(s) = Strips::cut(boxes) else {
        return any_box_pair(boxes, hit);
    };
    (0..boxes.len()).any(|p| s.tall_run(boxes, p, &mut hit))
        || (0..s.members.len())
            .any(|k| (0..s.members[k].len()).any(|p| s.strip_run(boxes, k, p, &mut hit)))
}

/// A sweep's callback: true stops the sweep.
type PairHit<'a> = dyn FnMut(usize, usize) -> bool + 'a;

/// Gives the pairs of the run at a position to a callback.
type RunPairs<'a> = dyn Fn(usize, &mut PairHit<'_>) -> bool + Sync + 'a;

/// [`any_meeting_pair`]'s pairs, each given to `found` from rayon's workers
/// in no fixed order; what it returns for them is collected (#908: one
/// merged feature can hold a million parts).
pub(crate) fn par_meeting_pairs<T: Send>(
    boxes: &[(i32, i32, i32, i32)],
    found: impl Fn(usize, usize) -> Option<T> + Sync,
) -> Vec<T> {
    if boxes.len() < PAR_BOXES {
        let mut out = Vec::new();
        any_meeting_pair(boxes, |i, j| {
            out.extend(found(i, j));
            false
        });
        return out;
    }
    if let Some(tree) = BoxTree::of(boxes) {
        let work = tree.frontier(MAX_STRIPS);
        return crate::tile_trace::wait("box_pairs", |site| {
            crate::owner_map::owner_map(&work, |&at| {
                site.body(|| {
                    let mut out = Vec::new();
                    tree.join(at, &mut |i, j| {
                        out.extend(found(i, j));
                        false
                    });
                    out
                })
            })
        })
        .into_iter()
        .flatten()
        .collect();
    }
    // The pairs of the runs `0..count`.
    let sweep = |count: usize, run: &RunPairs<'_>| -> Vec<T> {
        let step = (count / MAX_STRIPS).max(1);
        let starts: Vec<usize> = (0..count).step_by(step).collect();
        crate::tile_trace::wait("box_pairs", |site| {
            crate::owner_map::owner_map(&starts, |&start| {
                site.body(|| {
                    let mut out = Vec::new();
                    for p in start..(start + step).min(count) {
                        run(p, &mut |i, j| {
                            out.extend(found(i, j));
                            false
                        });
                    }
                    out
                })
            })
        })
        .into_iter()
        .flatten()
        .collect()
    };
    let Some(s) = Strips::cut(boxes) else {
        let order = x_order(boxes);
        return sweep(boxes.len(), &|p, mut hit| {
            x_run(boxes, &order[p..], &mut hit)
        });
    };
    let mut pairs = sweep(boxes.len(), &|p, mut hit| s.tall_run(boxes, p, &mut hit));
    pairs.extend(sweep(s.members.len(), &|k, mut hit| {
        (0..s.members[k].len()).any(|p| s.strip_run(boxes, k, p, &mut hit))
    }));
    pairs
}

/// What `found` returns for the first pair, in [`any_box_pair`]'s order, that
/// it returns something for. It must not depend on which of a pair is `i`.
///
/// PERF (#922): that order pairs a box with its whole column. From
/// [`PAR_BOXES`] the pairs come from [`par_meeting_pairs`] instead, and the
/// one whose boxes come first in the order wins.
#[expect(
    clippy::disallowed_types,
    reason = "#779: one search's best so far; no diagnostic globals"
)]
pub(crate) fn first_swept_pair<T: Send>(
    boxes: &[IBox],
    found: impl Fn(usize, usize) -> Option<T> + Sync,
) -> Option<T> {
    use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
    if boxes.len() < PAR_BOXES {
        let mut first = None;
        any_box_pair(boxes, |i, j| {
            first = found(i, j);
            first.is_some()
        });
        return first;
    }
    let mut place = vec![0_u32; boxes.len()];
    for (p, i) in x_order(boxes).into_iter().enumerate() {
        place[i as usize] = p as u32;
    }
    let best = AtomicU64::new(u64::MAX);
    par_meeting_pairs(boxes, |i, j| {
        let (p, q) = (place[i].min(place[j]), place[i].max(place[j]));
        let at = u64::from(p) << 32 | u64::from(q);
        if at > best.load(Relaxed) {
            return None;
        }
        let value = found(i, j)?;
        best.fetch_min(at, Relaxed);
        Some((at, value))
    })
    .into_iter()
    .min_by_key(|&(at, _)| at)
    .map(|(_, value)| value)
}

/// Indices of `boxes` by min x: [`any_box_pair`]'s order.
fn x_order(boxes: &[(i32, i32, i32, i32)]) -> Vec<u32> {
    let mut order: Vec<u32> = (0..boxes.len() as u32).collect();
    order.sort_unstable_by_key(|&i| boxes[i as usize].0);
    order
}

/// The x sweep's pairs of `run[0]` with the boxes after it in `run`.
fn x_run(
    boxes: &[(i32, i32, i32, i32)],
    run: &[u32],
    hit: &mut impl FnMut(usize, usize) -> bool,
) -> bool {
    let i = run[0];
    let bi = boxes[i as usize];
    for &j in &run[1..] {
        let bj = boxes[j as usize];
        if bj.0 > bi.2 {
            break;
        }
        #[cfg(test)]
        SWEEP_CANDIDATES.with(|c| c.set(c.get() + 1));
        if bj.1 <= bi.3 && bi.1 <= bj.3 && hit(i as usize, j as usize) {
            return true;
        }
    }
    false
}

/// [`swept_pairs`]'s cut of the boxes into horizontal strips.
struct Strips {
    /// All boxes by min x.
    order: Vec<u32>,
    /// Positions in `order` of the boxes reaching more than two strips.
    tall: Vec<usize>,
    /// Per strip, the other boxes reaching it, by min x.
    members: Vec<Vec<u32>>,
    y0: i32,
    span: i64,
}

impl Strips {
    /// The strips for `boxes`, or `None` where the x sweep is cheaper.
    fn cut(boxes: &[(i32, i32, i32, i32)]) -> Option<Self> {
        if boxes.len() < 2 * STRIP_BOXES {
            return None;
        }
        // About the boxes the x sweep pairs each box with, from every 16th
        // box. Where that is few (a ring's edges: about two), the strips'
        // sort and lists cost more than they save. shortcut: a uniform-x
        // estimate, so boxes bunched in x with an outlier far off keep the
        // x sweep and its cost; bucket min x if a profile shows that.
        let (x0, x1, widths) =
            boxes
                .iter()
                .step_by(16)
                .fold((i32::MAX, i32::MIN, 0_i64), |(lo, hi, w), b| {
                    (
                        lo.min(b.0),
                        hi.max(b.2),
                        // Inclusive: a vertical edge still shares its x.
                        w + i64::from(b.2) - i64::from(b.0) + 1,
                    )
                });
        if 16 * widths < X_SWEEP_DENSITY * (i64::from(x1) - i64::from(x0) + 1) {
            return None;
        }
        let (y0, y1) = boxes.iter().fold((i32::MAX, i32::MIN), |(lo, hi), b| {
            (lo.min(b.1), hi.max(b.3))
        });
        let span = i64::from(y1) - i64::from(y0) + 1;
        // Strips no lower than the mean box, so a box reaches about two.
        let heights: i64 = boxes.iter().map(|b| i64::from(b.3) - i64::from(b.1)).sum();
        let mean_height = (heights / boxes.len() as i64).max(1);
        let count = (boxes.len() / STRIP_BOXES)
            .min(MAX_STRIPS)
            .min(usize::try_from(span / mean_height).unwrap_or(usize::MAX));
        if count < 2 {
            return None;
        }
        let mut s = Self {
            // `any_box_pair`'s order, so each strip is a subsequence of it.
            order: x_order(boxes),
            tall: Vec::new(),
            members: vec![Vec::new(); count],
            y0,
            span,
        };
        // Two boxes are compared in every strip they share, so a box
        // reaching more than two strips is tall: its pairs are found once,
        // in x order.
        for p in 0..s.order.len() {
            let i = s.order[p];
            let b = boxes[i as usize];
            let (lo, hi) = (s.strip_of(b.1), s.strip_of(b.3));
            if hi - lo > 1 {
                s.tall.push(p);
                continue;
            }
            for list in &mut s.members[lo..=hi] {
                list.push(i);
            }
        }
        Some(s)
    }

    fn strip_of(&self, y: i32) -> usize {
        ((i64::from(y) - i64::from(self.y0)) * self.members.len() as i64 / self.span) as usize
    }

    /// The x-order pairs of the box at `p` in `order` that involve a tall
    /// box: a tall box meets every box after it in the window, a short one
    /// only the tall boxes after it.
    fn tall_run(
        &self,
        boxes: &[(i32, i32, i32, i32)],
        p: usize,
        hit: &mut impl FnMut(usize, usize) -> bool,
    ) -> bool {
        let next = self.tall.partition_point(|&q| q < p);
        if self.tall.get(next) == Some(&p) {
            return x_run(boxes, &self.order[p..], hit);
        }
        let i = self.order[p];
        let bi = boxes[i as usize];
        for &q in &self.tall[next..] {
            let j = self.order[q];
            let bj = boxes[j as usize];
            if bj.0 > bi.2 {
                break;
            }
            #[cfg(test)]
            SWEEP_CANDIDATES.with(|c| c.set(c.get() + 1));
            if bj.1 <= bi.3 && bi.1 <= bj.3 && hit(i as usize, j as usize) {
                return true;
            }
        }
        false
    }

    /// The pairs of the `p`th box of strip `k` with the boxes after it
    /// there, each pair only in the strip holding the bottom of its overlap.
    fn strip_run(
        &self,
        boxes: &[(i32, i32, i32, i32)],
        k: usize,
        p: usize,
        hit: &mut impl FnMut(usize, usize) -> bool,
    ) -> bool {
        let list = &self.members[k];
        let i = list[p];
        let bi = boxes[i as usize];
        for &j in &list[p + 1..] {
            let bj = boxes[j as usize];
            if bj.0 > bi.2 {
                break;
            }
            #[cfg(test)]
            SWEEP_CANDIDATES.with(|c| c.set(c.get() + 1));
            if bj.1 <= bi.3
                && bi.1 <= bj.3
                && self.strip_of(bi.1.max(bj.1)) == k
                && hit(i as usize, j as usize)
            {
                return true;
            }
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The f64 ring checks (`clip::any_edge_pair`) pair their edges through
    /// this sweep, not a copy of it.
    #[test]
    fn f64_ring_edges_go_through_the_one_sweep() {
        let mut ring: Vec<geo::Coord<f64>> = (0..64)
            .map(|k| {
                let t = f64::from(k) / 64.0 * std::f64::consts::TAU;
                geo::coord! { x: t.cos(), y: t.sin() }
            })
            .collect();
        ring.push(ring[0]);
        SWEEP_CANDIDATES.with(|c| c.set(0));
        assert!(!crate::clip::any_edge_pair(&ring, |_, _| false));
        assert!(SWEEP_CANDIDATES.with(|c| c.get()) > 0);
    }

    /// #908: the parallel sweep finds the serial sweep's pairs, on boxes cut
    /// into strips (with tall boxes) and on boxes that keep the x sweep.
    #[test]
    fn parallel_sweep_finds_the_serial_pairs() {
        let mut seed = 0x9e37_79b9_7f4a_7c15_u64;
        let mut random = |n: i32| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % n as u64) as i32
        };
        let striped: Vec<_> = (0..20_000)
            .map(|k| {
                let (x, y) = (random(400), random(40_000));
                let h = if k % 97 == 0 { 9_000 } else { random(30) };
                (x, y, x + random(20), y + h)
            })
            .collect();
        let sparse: Vec<_> = (0..3_000)
            .map(|k| (k * 10, random(100), k * 10 + 15, random(100) + 50))
            .collect();
        assert!(Strips::cut(&striped).is_some() && Strips::cut(&sparse).is_none());
        assert!(BoxTree::of(&striped).is_none() && BoxTree::of(&sparse).is_some());
        for boxes in [&striped, &sparse] {
            let mut serial = Vec::new();
            any_box_pair(boxes, |i, j| {
                serial.push((i.min(j), i.max(j)));
                false
            });
            let mut parallel = par_meeting_pairs(boxes, |i, j| Some((i.min(j), i.max(j))));
            serial.sort_unstable();
            parallel.sort_unstable();
            assert!(!serial.is_empty());
            assert_eq!(serial, parallel);
        }
    }

    /// #922: tree, sweep and parallel sweep find the pairs of the plain
    /// sweep, each once, whatever the boxes' order, and stop when told to.
    #[test]
    fn every_search_finds_the_same_pairs() {
        let mut seed = 0x9e37_79b9_7f4a_7c15_u64;
        let mut random = |n: i32| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % n as u64) as i32
        };
        let (mut trees, mut sweeps) = (0, 0);
        for case in 0..2_000 {
            let n = random([20, 100, 700, 4_000][case % 4]) as usize;
            let (wander, size) = (1 + random(40), 1 + random(30));
            let (mut x, mut y) = (0, 0);
            let boxes: Vec<IBox> = (0..n)
                .map(|_| {
                    // A walk, with a jump now and then or at every step.
                    if case % 5 == 0 || random(50) == 0 {
                        (x, y) = (random(4_000) - 2_000, random(4_000) - 2_000);
                    }
                    x += random(2 * wander + 1) - wander;
                    y += random(2 * wander + 1) - wander;
                    (x, y, x + random(size), y + random(size))
                })
                .collect();
            let sorted = |found: &dyn Fn(&mut PairHit<'_>)| {
                let mut pairs = Vec::new();
                found(&mut |i, j| {
                    pairs.push((i.min(j), i.max(j)));
                    false
                });
                pairs.sort_unstable();
                pairs
            };
            let plain = sorted(&|hit| {
                any_box_pair(&boxes, hit);
            });
            assert_eq!(
                plain,
                sorted(&|hit| {
                    any_meeting_pair(&boxes, hit);
                })
            );
            assert_eq!(
                plain,
                sorted(&|hit| {
                    swept_pairs(&boxes, hit);
                })
            );
            let mut parallel = par_meeting_pairs(&boxes, |i, j| Some((i.min(j), i.max(j))));
            parallel.sort_unstable();
            assert_eq!(plain, parallel);
            // Ties in min x must fall as they do in the plain sweep.
            let odd = |i: usize, j: usize| ((i ^ j) % 13 == 12).then_some((i.min(j), i.max(j)));
            let mut first = None;
            any_box_pair(&boxes, |i, j| {
                first = odd(i, j);
                first.is_some()
            });
            assert_eq!(first_swept_pair(&boxes, odd), first);
            let mut seen = 0;
            let stopped = any_meeting_pair(&boxes, |_, _| {
                seen += 1;
                seen == 3
            });
            assert_eq!((stopped, seen), (plain.len() >= 3, plain.len().min(3)));
            if n > PAIRWISE_BOXES {
                match BoxTree::of(&boxes) {
                    Some(_) => trees += 1,
                    None => sweeps += 1,
                }
            }
        }
        assert!(
            trees > 100 && sweeps > 100,
            "{trees} trees, {sweeps} sweeps"
        );
    }

    /// The same boxes as i32 and as f64 meet in the same pairs, met in the
    /// same order.
    #[test]
    fn integer_and_float_boxes_pair_alike() {
        let ints: Vec<(i32, i32, i32, i32)> = (0..200)
            .map(|k: i32| {
                let (x, y) = ((k * 37) % 101, (k * 53) % 97);
                (x, y, x + k % 7, y + k % 5)
            })
            .collect();
        let floats: Vec<(f64, f64, f64, f64)> = ints
            .iter()
            .map(|&(a, b, c, d)| (a.into(), b.into(), c.into(), d.into()))
            .collect();
        fn pairs<T: SweepCoord>(boxes: &[(T, T, T, T)]) -> Vec<(usize, usize)> {
            let mut out = Vec::new();
            any_box_pair(boxes, |i, j| {
                out.push((i, j));
                false
            });
            out
        }
        let (a, b) = (pairs(&ints), pairs(&floats));
        assert!(!a.is_empty());
        assert_eq!(a, b);
    }
}
