//! Which features of a tile over its size limit are dropped last (#925, #939),
//! for the drop valve, the fallback of the merge valve and the joined tiles of
//! a pyramid.
//!
//! - **Points** by their rank ([`super::point_rank`]), which thins them evenly
//!   and alike in every tile and zoom (#768).
//! - **Polygons** by their rank over the square of their size, so a shape twice
//!   as wide is kept four times as often. What is kept is spread evenly, with
//!   no empty blocks where shapes are small. One in 128 goes by its rank alone,
//!   so a place of tiny shapes keeps some.
//! - **Lines** by the length of the road each is a part of, less if it is of
//!   many short lines, two in three the first of the tile and one the first of
//!   its part of it. So roads stay mostly whole, and no part of the tile is
//!   without.
//!
//! Points, lines and polygons lose the same share each.
//!
//! DIVERGENCE FROM TIPPECANOE: `--drop-smallest-as-needed` drops below one
//! size, which empties every place of small shapes, and knows no roads.

use std::cmp::Ordering;

/// An end of a line: its place, the next vertex, and which feature it is of.
struct End {
    at: (f64, f64),
    next: (f64, f64),
    feature: u32,
}

#[derive(Clone, Copy)]
enum Kind {
    Point,
    /// With its length, and its centre.
    Line(f64, (f64, f64)),
    /// With its size.
    Polygon(f64),
}

/// A tile's features, to be put in order. Sizes and places are in any unit.
#[derive(Default)]
pub(crate) struct DropOrder {
    /// With its rank, least kept first; that of a line comes from its road.
    features: Vec<(Kind, f64)>,
    ends: Vec<End>,
}

/// Roads are also ranked in each of this many parts of the tile a side.
const PARTS: f64 = 16.0;

/// Two lines go on as one road if they turn by less than this, in radians.
const TURN: f64 = 1.05;

/// Where more lines meet than this, none goes on: that is no crossroads.
const MOST_AT_A_PLACE: usize = 12;

impl DropOrder {
    /// How many features it has.
    pub(crate) fn len(&self) -> usize {
        self.features.len()
    }

    pub(crate) fn point(&mut self, rank: u64) {
        self.features.push((Kind::Point, rank as f64));
    }

    /// Of a width and height that make `size` together.
    pub(crate) fn polygon(&mut self, rank: u64, size: f64) {
        self.features.push((Kind::Polygon(size), rank as f64));
    }

    pub(crate) fn line<P>(&mut self, parts: impl Iterator<Item = P>)
    where
        P: Iterator<Item = (f64, f64)>,
    {
        let feature = self.features.len() as u32;
        let mut length = 0.0;
        let (mut low, mut high) = ((f64::MAX, f64::MAX), (f64::MIN, f64::MIN));
        for part in parts {
            let part: Vec<_> = part.collect();
            for w in part.windows(2) {
                length += libm::hypot(w[1].0 - w[0].0, w[1].1 - w[0].1);
            }
            for &(x, y) in &part {
                low = (low.0.min(x), low.1.min(y));
                high = (high.0.max(x), high.1.max(y));
            }
            if let ([a, b, ..], [.., c, d]) = (&part[..], &part[..]) {
                self.ends.push(End {
                    at: *a,
                    next: *b,
                    feature,
                });
                self.ends.push(End {
                    at: *d,
                    next: *c,
                    feature,
                });
            }
        }
        let centre = (f64::midpoint(low.0, high.0), f64::midpoint(low.1, high.1));
        self.features.push((Kind::Line(length, centre), 0.0));
    }

    /// The places of the features, the last to drop first.
    pub(crate) fn finish(mut self) -> Vec<usize> {
        let roads = self.road_scores();
        for ((_, score), road) in self.features.iter_mut().zip(&roads) {
            if let Some(road) = road {
                *score = -road;
            }
        }
        let by_score = |a: &usize, b: &usize| {
            let score = |i: usize| self.features[i].1;
            score(*a).total_cmp(&score(*b)).then(a.cmp(b))
        };
        // Of each kind, which share of it is kept before the feature.
        let mut share = vec![0.0_f64; self.features.len()];
        for kind in 0..3 {
            let of = |i: &usize| match self.features[*i].0 {
                Kind::Point => kind == 0,
                Kind::Line(..) => kind == 1,
                Kind::Polygon(_) => kind == 2,
            };
            let mut some: Vec<usize> = (0..share.len()).filter(of).collect();
            some.sort_unstable_by(by_score);
            match kind {
                1 => self.spread(&mut some),
                2 => self.by_size(&mut some),
                _ => {}
            }
            for (at, &i) in some.iter().enumerate() {
                share[i] = at as f64 / some.len() as f64;
            }
        }
        let mut order: Vec<usize> = (0..share.len()).collect();
        order.sort_by(|&a, &b| share[a].total_cmp(&share[b]).then(a.cmp(&b)));
        order
    }

    /// Reorder `polygons`, lowest rank first, by that place over the square of
    /// their size, but for the first in 128. The place and not the rank, for
    /// ranks are only even over all rows: a layer may hold every second one.
    fn by_size(&self, polygons: &mut [usize]) {
        let few = polygons.len() / 128;
        let mut scores: Vec<(f64, usize)> = polygons[few..]
            .iter()
            .zip(few..)
            .map(|(&i, at)| match self.features[i].0 {
                Kind::Polygon(size) => (at as f64 / (size * size).max(f64::MIN_POSITIVE), i),
                _ => (0.0, i),
            })
            .collect();
        scores.sort_unstable_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)));
        for (polygon, (_, i)) in polygons[few..].iter_mut().zip(scores) {
            *polygon = i;
        }
    }

    /// Reorder `lines`, longest road first, so that each comes as soon as its
    /// place in the tile or that in its part of the tile says.
    fn spread(&self, lines: &mut [usize]) {
        let centre = |i: usize| match self.features[i].0 {
            Kind::Line(_, centre) => centre,
            _ => (0.0, 0.0),
        };
        let (mut low, mut high) = ((f64::MAX, f64::MAX), (f64::MIN, f64::MIN));
        for (x, y) in lines.iter().map(|&i| centre(i)) {
            low = (low.0.min(x), low.1.min(y));
            high = (high.0.max(x), high.1.max(y));
        }
        let part = |v: f64, low: f64, high: f64| ((v - low) / (high - low) * PARTS) as u8;
        let mut by_part: Vec<((u8, u8), usize)> = lines
            .iter()
            .enumerate()
            .map(|(at, &i)| {
                let (x, y) = centre(i);
                ((part(x, low.0, high.0), part(y, low.1, high.1)), at)
            })
            .collect();
        by_part.sort_unstable();
        let mut order: Vec<(f64, usize)> = Vec::with_capacity(lines.len());
        for part in by_part.chunk_by(|a, b| a.0 == b.0) {
            for (in_part, &(_, at)) in part.iter().enumerate() {
                let in_part = 2.0 * in_part as f64 / part.len() as f64;
                order.push((in_part.min(at as f64 / lines.len() as f64), at));
            }
        }
        order.sort_unstable_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)));
        let before = lines.to_vec();
        for (line, (_, at)) in lines.iter_mut().zip(order) {
            *line = before[at];
        }
    }

    /// The length of the road each line is a part of, times the mean length of
    /// its lines to the power of 1.5: short ones take more bytes. At each place
    /// the two lines that go on straightest are one road.
    fn road_scores(&mut self) -> Vec<Option<f64>> {
        fn root(road: &mut [u32], mut i: u32) -> u32 {
            while road[i as usize] != i {
                road[i as usize] = road[road[i as usize] as usize];
                i = road[i as usize];
            }
            i
        }
        let place = |a: (f64, f64), b: (f64, f64)| -> Ordering {
            a.0.total_cmp(&b.0).then(a.1.total_cmp(&b.1))
        };
        self.ends.sort_by(|a, b| {
            let next = place(a.next, b.next);
            place(a.at, b.at).then(next).then(a.feature.cmp(&b.feature))
        });
        let mut road: Vec<u32> = (0..self.features.len() as u32).collect();
        for ends in self.ends.chunk_by(|a, b| a.at == b.at) {
            if ends.len() > MOST_AT_A_PLACE {
                continue;
            }
            let way = |e: &End| libm::atan2(e.next.1 - e.at.1, e.next.0 - e.at.0);
            let mut pairs: Vec<(f64, usize, usize)> = Vec::new();
            for (i, a) in ends.iter().enumerate() {
                for (j, b) in ends.iter().enumerate().skip(i + 1) {
                    let turn = ((way(a) - way(b)).abs() - std::f64::consts::PI).abs();
                    if turn < TURN && a.feature != b.feature {
                        pairs.push((turn, i, j));
                    }
                }
            }
            pairs.sort_by(|a, b| a.0.total_cmp(&b.0).then((a.1, a.2).cmp(&(b.1, b.2))));
            let mut taken = [false; MOST_AT_A_PLACE];
            for (_, i, j) in pairs {
                if !taken[i] && !taken[j] {
                    (taken[i], taken[j]) = (true, true);
                    let a = root(&mut road, ends[i].feature);
                    let b = root(&mut road, ends[j].feature);
                    road[a.max(b) as usize] = a.min(b);
                }
            }
        }
        let mut sums = vec![(0.0, 0.0); road.len()];
        for (i, (kind, _)) in self.features.iter().enumerate() {
            if let Kind::Line(length, _) = kind {
                let sum = &mut sums[root(&mut road, i as u32) as usize];
                *sum = (sum.0 + length, sum.1 + 1.0);
            }
        }
        let mut of = |(i, (kind, _)): (usize, &(Kind, f64))| {
            let (length, lines) = sums[root(&mut road, i as u32) as usize];
            let mean: f64 = length / lines;
            matches!(kind, Kind::Line(..)).then_some(length * mean * mean.sqrt())
        };
        self.features.iter().enumerate().map(&mut of).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::super::point_rank;
    use super::*;

    fn kept(order: DropOrder, keep: usize) -> Vec<usize> {
        let mut kept = order.finish();
        kept.truncate(keep);
        kept.sort_unstable();
        kept
    }

    /// Half the tile is large shapes, half tiny ones, in input order. All
    /// parts of the tiny half keep some, and a large shape is kept more often.
    /// The same where a filter left every second row.
    #[test]
    fn polygons_thin_evenly_and_the_large_ones_least() {
        for row in [|i| i, |i| 2 * i + 1] {
            assert_even(row);
        }
    }

    fn assert_even(row: fn(u64) -> u64) {
        let mut order = DropOrder::default();
        for i in 0..8_192 {
            let size = if i < 4_096 { 20.0 } else { 2.0 };
            order.polygon(point_rank(row(i)), size);
        }
        let kept = kept(order, 1_024);
        let large = kept.iter().filter(|&&i| i < 4_096).count();
        assert!((800..1_024).contains(&large), "{large}");
        for part in 0..16 {
            let part = 4_096 + part * 256..4_096 + (part + 1) * 256;
            assert!(kept.iter().any(|i| part.contains(i)), "{part:?} is empty");
        }
    }

    /// A road in many short pieces stays whole beside longer lines that go
    /// nowhere, and not the lines that branch off it.
    #[test]
    fn a_road_is_kept_whole() {
        let mut order = DropOrder::default();
        let mut line = |a: (f64, f64), b: (f64, f64)| order.line([[a, b].into_iter()].into_iter());
        for i in 0..100 {
            let x = f64::from(i);
            line((x, 0.0), (x + 1.0, 0.1 * f64::from(i % 2)));
            line((x + 1.0, 0.0), (x + 1.0, 3.0));
        }
        for i in 0..100 {
            // The same road again, every other piece the other way round.
            let (a, b) = ((f64::from(i), 90.0), (f64::from(i + 1), 90.0));
            let (a, b) = if i % 2 == 0 { (a, b) } else { (b, a) };
            line(a, b);
        }
        let kept = kept(order, 100);
        let road = kept.iter().filter(|&&i| i >= 200).count();
        // The other half goes to the longest of each part.
        assert!(road >= 50, "{road} of the road's 100 pieces");
    }

    /// Many short lines take more bytes than one as long.
    #[test]
    fn a_road_of_fewer_lines_goes_first() {
        let mut order = DropOrder::default();
        for i in 0..11 {
            let at = f64::from(i) * 10.0;
            order.line([[(at, 0.0), (at + 10.0, 0.0)].into_iter()].into_iter());
        }
        order.line([[(0.0, 90.0), (100.0, 90.0)].into_iter()].into_iter());
        assert_eq!(kept(order, 1), [11]);
    }

    /// Short roads far from the long ones are kept too.
    #[test]
    fn no_part_of_the_tile_is_without_lines() {
        let mut order = DropOrder::default();
        for i in 0..1_600_u32 {
            let (x, y) = (f64::from(i % 40), f64::from(i / 40));
            let long = if x < 20.0 { 5.0 } else { 0.1 };
            order.line([[(x, y), (x, y + long)].into_iter()].into_iter());
        }
        let kept = kept(order, 400);
        for part in 0..4 {
            let near = |i: &&usize| **i % 40 >= 20 && **i / 400 == part;
            assert!(kept.iter().filter(near).count() > 5, "part {part}");
        }
    }

    /// The kinds of a mixed tile lose the same share each, and what a larger
    /// share keeps holds all of a smaller one.
    #[test]
    fn every_kind_keeps_its_share() {
        let order = || {
            let mut order = DropOrder::default();
            for i in 0..300 {
                match i % 3 {
                    0 => order.point(point_rank(i)),
                    1 => order.polygon(point_rank(i), i as f64),
                    _ => order.line([[(i as f64, 0.0), (0.0, 9.0)].into_iter()].into_iter()),
                }
            }
            order
        };
        let some = kept(order(), 60);
        for kind in 0..3 {
            let share = some.iter().filter(|&&i| i % 3 == kind).count();
            assert!((18..=22).contains(&share), "{kind}: {share}");
        }
        let more = kept(order(), 150);
        assert!(some.iter().all(|i| more.contains(i)));
    }

    /// Nothing to tell features by: an empty line, a polygon of no size.
    #[test]
    fn degenerate_features_are_put_in_order() {
        let mut order = DropOrder::default();
        order.line(std::iter::empty::<std::iter::Empty<(f64, f64)>>());
        order.line([[(1.0, 1.0)].into_iter()].into_iter());
        order.polygon(u64::MAX, 0.0);
        order.polygon(0, 0.0);
        assert_eq!(order.finish().len(), 4);
        assert!(DropOrder::default().finish().is_empty());
    }
}
