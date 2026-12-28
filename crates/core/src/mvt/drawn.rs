//! #922: merging polygons that a size-valve pass already drew. A pass unions
//! what the pass before it drew, in tile units, so it never goes back to the
//! source geometry, and the features it starts from hold only what shows.

use std::rc::Rc;

use super::{
    encode_tile_polygons, resolve_part_overlaps, ring_area2, zigzag_decode, zigzag_encode,
    EncodedFeatureGeometry, TileRing, CMD_CLOSE_PATH, CMD_LINE_TO, CMD_MOVE_TO,
};
use crate::vector_tile::tile::GeomType;

/// Whether the drawn polygons of `commands` are one valid MultiPolygon.
#[cfg(test)]
pub(crate) fn polygons_are_valid(commands: &[u32]) -> bool {
    let mut parts = Vec::new();
    decode_polygons(commands, &mut parts);
    !super::tile_polygon::polygons_invalid(&parts)
}

/// The polygons of a command stream [`super::encode_finalized`] wrote.
fn decode_polygons(commands: &[u32], out: &mut Vec<Vec<TileRing>>) {
    let first = out.len();
    let (mut cursor, mut ring): ((i32, i32), TileRing) = ((0, 0), Vec::new());
    let mut words = commands.iter().copied();
    while let Some(command) = words.next() {
        match command & 7 {
            CMD_MOVE_TO | CMD_LINE_TO => {
                for _ in 0..command >> 3 {
                    let (Some(dx), Some(dy)) = (words.next(), words.next()) else {
                        return;
                    };
                    cursor.0 += zigzag_decode(dx);
                    cursor.1 += zigzag_decode(dy);
                    ring.push(cursor);
                }
            }
            CMD_CLOSE_PATH => {
                let mut ring = std::mem::take(&mut ring);
                ring.push(ring[0]);
                if out.len() == first || ring_area2(&ring) > 0 {
                    out.push(vec![ring]);
                } else if let Some(polygon) = out.last_mut() {
                    polygon.push(ring);
                }
            }
            _ => return,
        }
    }
}

/// How many features [`EncodedFeatureGeometry::merge_drawn`] unions at once.
const UNION_AT_ONCE: usize = 256;

impl EncodedFeatureGeometry {
    /// The features `drawn` as one, on the grid of `extent`: their polygons,
    /// unioned where they touch. They were drawn on the grid of `from`, and if
    /// that is another one, among `outlines`.
    pub(crate) fn merge_drawn(
        drawn: impl Iterator<Item = Self>,
        (from, extent): (u32, u32),
        outlines: Option<&Outlines>,
        diagnostics: &crate::diagnostics::Diagnostics,
    ) -> Self {
        let (mut polygons, mut some) = (Vec::new(), Vec::new());
        let (mut count, mut has_coords) = (0, false);
        for feature in drawn {
            // Some at a time: all of a pile of overlapping features at once
            // takes many times the memory of what is left of them.
            if count % UNION_AT_ONCE == 0 && count > 0 {
                polygons.append(&mut resolve_part_overlaps(std::mem::take(&mut some)));
            }
            count += 1;
            has_coords |= !matches!(feature, Self::Unencodable);
            if let Self::Parts(parts) = feature {
                for (commands, _) in parts {
                    decode_polygons(&commands, &mut some);
                }
            }
        }
        polygons.append(&mut some);
        if count > 1 {
            polygons = resolve_part_overlaps(polygons);
        }
        if let Some(outlines) = outlines {
            let stays = |r: &mut TileRing| rescale(r, from.into(), extent.into(), outlines);
            polygons.retain_mut(|rings| {
                let outer = stays(&mut rings[0]);
                let mut holes = rings.split_off(1);
                holes.retain_mut(stays);
                rings.append(&mut holes);
                outer
            });
            polygons = resolve_part_overlaps(polygons);
        }
        let commands = encode_tile_polygons(polygons, diagnostics);
        if !commands.is_empty() {
            Self::Parts(vec![(commands, GeomType::Polygon)])
        } else if has_coords {
            Self::Quantized
        } else {
            Self::Unencodable
        }
    }
}

/// Drawn features held between two passes of the size valve, as the bytes a
/// tile writes them in: a quarter of the memory of their commands.
#[derive(Default)]
pub(crate) struct Packed {
    ends: Vec<usize>,
    bytes: Vec<u8>,
}

impl Packed {
    pub(crate) fn len(&self) -> usize {
        self.ends.len()
    }

    /// How many of them show nothing.
    pub(crate) fn blank(&self) -> usize {
        let blank = |i: &usize| matches!(self.bytes(*i), [] | [0]);
        (0..self.len()).filter(blank).count()
    }

    pub(crate) fn push(&mut self, geometry: &EncodedFeatureGeometry) {
        use prost::encoding::encode_varint;
        match geometry {
            EncodedFeatureGeometry::Unencodable => {}
            EncodedFeatureGeometry::Quantized => self.bytes.push(0),
            EncodedFeatureGeometry::Parts(parts) => {
                for (commands, kind) in parts {
                    self.bytes.push(*kind as u8);
                    encode_varint(commands.len() as u64, &mut self.bytes);
                    for &word in commands {
                        encode_varint(u64::from(word), &mut self.bytes);
                    }
                }
            }
        }
        self.ends.push(self.bytes.len());
    }

    /// Give back what room was left to grow in.
    pub(crate) fn finish(mut self) -> Self {
        self.ends.shrink_to_fit();
        self.bytes.shrink_to_fit();
        self
    }

    /// The bytes of all.
    pub(crate) fn all(&self) -> &[u8] {
        &self.bytes
    }

    fn bytes(&self, i: usize) -> &[u8] {
        let start = i.checked_sub(1).map_or(0, |before| self.ends[before]);
        &self.bytes[start..self.ends[i]]
    }

    pub(crate) fn size(&self, i: usize) -> usize {
        self.bytes(i).len()
    }

    pub(crate) fn get(&self, i: usize) -> EncodedFeatureGeometry {
        let mut bytes = self.bytes(i);
        if bytes.is_empty() {
            return EncodedFeatureGeometry::Unencodable;
        }
        let mut parts = Vec::with_capacity(1);
        while let Some((&kind, rest)) = bytes.split_first() {
            bytes = rest;
            let Ok(kind @ (GeomType::Point | GeomType::Linestring | GeomType::Polygon)) =
                GeomType::try_from(i32::from(kind))
            else {
                return EncodedFeatureGeometry::Quantized;
            };
            let mut word = || prost::encoding::decode_varint(&mut bytes).expect("packed here");
            let words = word();
            parts.push(((0..words).map(|_| word() as u32).collect(), kind));
        }
        EncodedFeatureGeometry::Parts(parts)
    }

    pub(crate) fn iter(&self) -> impl Iterator<Item = EncodedFeatureGeometry> + Clone + '_ {
        (0..self.len()).map(|i| self.get(i))
    }

    /// Each one's [`EncodedFeatureGeometry::drawn_box`].
    pub(crate) fn boxes(&self) -> Vec<Option<[i32; 4]>> {
        let all: Vec<usize> = (0..self.len()).collect();
        crate::owner_map::owner_map(&all, |&i| self.get(i).drawn_box())
    }
}

/// Call `visit` with each vertex of a command stream. Returns the last.
fn walk(commands: &[u32], mut visit: impl FnMut((i32, i32))) -> (i32, i32) {
    let (mut cursor, mut at) = ((0, 0), 0);
    while let Some(command) = commands.get(at) {
        at += 1;
        if command & 7 == CMD_CLOSE_PATH {
            continue;
        }
        for pair in commands[at..]
            .as_chunks::<2>()
            .0
            .iter()
            .take((command >> 3) as usize)
        {
            cursor.0 += zigzag_decode(pair[0]);
            cursor.1 += zigzag_decode(pair[1]);
            visit(cursor);
            at += 2;
        }
    }
    cursor
}

/// The vertices of a command stream, those after each `MoveTo` on their own.
pub(crate) fn parts(commands: &[u32]) -> Vec<Vec<(i32, i32)>> {
    let (mut all, mut cursor, mut at) = (Vec::new(), (0_i32, 0_i32), 0);
    while let Some(command) = commands.get(at) {
        at += 1;
        if command & 7 == CMD_CLOSE_PATH {
            continue;
        }
        let steps = commands[at..].as_chunks::<2>().0;
        for step in steps.iter().take((command >> 3) as usize) {
            cursor.0 = cursor.0.wrapping_add(zigzag_decode(step[0]));
            cursor.1 = cursor.1.wrapping_add(zigzag_decode(step[1]));
            if command & 7 == CMD_MOVE_TO || all.is_empty() {
                all.push(Vec::new());
            }
            all.last_mut().expect("pushed").push(cursor);
            at += 2;
        }
    }
    all
}

/// [`EncodedFeatureGeometry::cells`] holds no more crossings than this, 16 MB.
/// Only an outline far finer than the cells has as many.
const MOST_CROSSINGS: usize = 1 << 20;

impl EncodedFeatureGeometry {
    /// The box of what it draws, in tile units: `[x0, y0, x1, y1]`.
    pub(crate) fn drawn_box(&self) -> Option<[i32; 4]> {
        let Self::Parts(parts) = self else {
            return None;
        };
        let mut b = [i32::MAX, i32::MAX, i32::MIN, i32::MIN];
        for (commands, _) in parts {
            walk(commands, |(x, y)| {
                b = [b[0].min(x), b[1].min(y), b[2].max(x), b[3].max(y)];
            });
        }
        (b[0] <= b[2]).then_some(b)
    }

    /// How many cells [`Self::cells`] tells apart.
    pub(crate) const CELLS: usize = 256 * 256;

    /// The cells whose centre the polygons it draws cover, in runs along the
    /// rows: of 256 a side of the tile. No cells if the outlines cross more
    /// rows than [`MOST_CROSSINGS`].
    pub(crate) fn cells(&self, extent: u32) -> Vec<std::ops::Range<usize>> {
        const SIDE: f64 = 256.0;
        let Self::Parts(parts) = self else {
            return Vec::new();
        };
        let mut polygons = Vec::new();
        for (commands, _) in parts {
            decode_polygons(commands, &mut polygons);
        }
        let at = |v: i32| f64::from(v) * SIDE / f64::from(extent) - 0.5;
        // The cells with their centre in `[a, b)`.
        let between = |a: f64, b: f64| {
            let whole = |v: f64| v.ceil().clamp(0.0, SIDE) as usize;
            whole(a)..whole(b)
        };
        let edges = || {
            let edges = polygons.iter().flatten().flat_map(|ring| ring.windows(2));
            edges.map(|edge| {
                let [a, b] = [edge[0], edge[1]].map(|(x, y)| (at(x), at(y)));
                let (a, b) = if a.1 < b.1 { (a, b) } else { (b, a) };
                (a, b, between(a.1, b.1))
            })
        };
        let count = edges().map(|(.., rows)| rows.len()).sum();
        if count > MOST_CROSSINGS {
            return Vec::new();
        }
        // Where the outlines cross the middle of each row of cells.
        let mut crossings: Vec<(usize, f64)> = Vec::with_capacity(count);
        for (a, b, rows) in edges() {
            for row in rows {
                let along = (row as f64 - a.1) / (b.1 - a.1);
                crossings.push((row, a.0 + along * (b.0 - a.0)));
            }
        }
        crossings.sort_unstable_by(|a, b| a.0.cmp(&b.0).then(a.1.total_cmp(&b.1)));
        let runs = crossings.as_chunks::<2>().0.iter().map(|[a, b]| {
            let columns = between(a.1, b.1);
            a.0 * 256 + columns.start..a.0 * 256 + columns.end
        });
        runs.filter(|run| !run.is_empty()).collect()
    }

    /// The features `drawn`, all lines or all polygons, one after the other as
    /// one feature.
    pub(crate) fn collect_drawn(drawn: impl Iterator<Item = Self>) -> Self {
        let mut all: Option<(Vec<u32>, GeomType)> = None;
        let (mut end, mut has_coords) = ((0, 0), false);
        for feature in drawn {
            has_coords |= !matches!(feature, Self::Unencodable);
            let Self::Parts(parts) = feature else {
                continue;
            };
            for (commands, kind) in parts {
                let last = walk(&commands, |_| ());
                let (out, _) = all.get_or_insert_with(|| (Vec::new(), kind));
                let start = out.len();
                out.extend(commands);
                // Only the first vertex counts from where the last part ended.
                if let Some([dx, dy]) = out.get_mut(start + 1..start + 3) {
                    *dx = zigzag_encode(zigzag_decode(*dx) - end.0);
                    *dy = zigzag_encode(zigzag_decode(*dy) - end.1);
                    end = last;
                }
            }
        }
        match all {
            Some(all) => Self::Parts(vec![all]),
            None if has_coords => Self::Quantized,
            None => Self::Unencodable,
        }
    }

    /// The same on a grid twice as fine, half a unit back. All its coordinates
    /// are odd there, so no edge falls on the edge or the centre of a pixel,
    /// where MapLibre leaves holes along the borders of what it fills (#922).
    pub(crate) fn between_lines(mut self) -> Self {
        if let Self::Parts(parts) = &mut self {
            for (commands, _) in parts {
                let (mut at, mut back) = (0, 1);
                while let Some(&command) = commands.get(at) {
                    at += 1;
                    if command & 7 == CMD_CLOSE_PATH {
                        continue;
                    }
                    let end = at + 2 * (command >> 3) as usize;
                    for step in &mut commands[at..end] {
                        *step = zigzag_encode(2 * zigzag_decode(*step));
                    }
                    if back != 0 {
                        for step in &mut commands[at..at + 2] {
                            *step = zigzag_encode(zigzag_decode(*step) - back);
                        }
                        back = 0;
                    }
                    at = end;
                }
            }
        }
        self
    }
}

type Edge = ((i32, i32), (i32, i32));

/// More pairs of edges than this are not compared
/// ([`Shape::touches`]).
const MOST_EDGE_PAIRS: usize = 4096;

/// Nor are more pairs than this of a ring and an edge of the other feature.
const MOST_START_EDGES: usize = 1 << 20;

/// On which side of `edge` the point `p` lies: 0 on its line.
fn side((a, b): Edge, p: (i32, i32)) -> i64 {
    let [ax, ay, bx, by, px, py] = [a.0, a.1, b.0, b.1, p.0, p.1].map(i64::from);
    ((bx - ax) * (py - ay) - (by - ay) * (px - ax)).signum()
}

/// Whether two edges share a point, their ends included.
fn cross(p: Edge, q: Edge) -> bool {
    let apart =
        |a0: i32, a1: i32, b0: i32, b1: i32| a0.max(a1) < b0.min(b1) || b0.max(b1) < a0.min(a1);
    !apart(p.0 .0, p.1 .0, q.0 .0, q.1 .0)
        && !apart(p.0 .1, p.1 .1, q.0 .1, q.1 .1)
        && side(p, q.0) * side(p, q.1) <= 0
        && side(q, p.0) * side(q, p.1) <= 0
}

/// Whether `p`, on none of `edges`, is inside the rings they make.
fn within(p: (i32, i32), edges: &[Edge]) -> bool {
    let passed = edges.iter().filter(|w| {
        let (a, b) = if w.0 .1 < w.1 .1 {
            (w.0, w.1)
        } else {
            (w.1, w.0)
        };
        a.1 <= p.1 && p.1 < b.1 && side((a, b), p) > 0
    });
    passed.count() % 2 == 1
}

/// The polygons of a drawn feature, to ask whether they touch another's.
struct Shape {
    /// `[x0, y0, x1, y1]`
    bounds: [i32; 4],
    edges: Vec<Edge>,
    /// The first vertex of each ring.
    starts: Vec<(i32, i32)>,
}

impl Shape {
    /// `None` if `drawn` shows nothing.
    fn of(drawn: &EncodedFeatureGeometry) -> Option<Self> {
        let bounds = drawn.drawn_box()?;
        let mut polygons = Vec::new();
        if let EncodedFeatureGeometry::Parts(parts) = drawn {
            for (commands, _) in parts {
                decode_polygons(commands, &mut polygons);
            }
        }
        let rings = || polygons.iter().flatten();
        Some(Self {
            bounds,
            edges: rings()
                .flat_map(|r| r.windows(2).map(|w| (w[0], w[1])))
                .collect(),
            starts: rings().map(|r| r[0]).collect(),
        })
    }

    /// Whether the two share a point. Two long outlines close together are
    /// taken to, rather than compared.
    fn touches(&self, other: &Self) -> bool {
        let (a, b) = (self.bounds, other.bounds);
        let low = (a[0].max(b[0]), a[1].max(b[1]));
        let high = (a[2].min(b[2]), a[3].min(b[3]));
        // The edges that could reach the other's.
        let near = |&((x0, y0), (x1, y1)): &Edge| {
            x0.max(x1) >= low.0
                && y0.max(y1) >= low.1
                && x0.min(x1) <= high.0
                && y0.min(y1) <= high.1
        };
        let near_a = self.edges.iter().copied().filter(near);
        let near_b: Vec<Edge> = other.edges.iter().copied().filter(near).collect();
        if near_a.clone().count() * near_b.len() > MOST_EDGE_PAIRS
            || near_a
                .into_iter()
                .any(|p| near_b.iter().any(|&q| cross(p, q)))
        {
            return true;
        }
        // No edges cross, so each ring is all inside the other or all outside.
        let starts = |of: &Self| -> Vec<(i32, i32)> {
            let near = |&(x, y): &(i32, i32)| {
                (low.0..=high.0).contains(&x) && (low.1..=high.1).contains(&y)
            };
            of.starts.iter().copied().filter(near).collect()
        };
        let (from_a, from_b) = (starts(self), starts(other));
        from_a.len() * other.edges.len() + from_b.len() * self.edges.len() > MOST_START_EDGES
            || from_a.into_iter().any(|p| within(p, &other.edges))
            || from_b.into_iter().any(|p| within(p, &self.edges))
    }
}

/// Tells which of the features `drawn` touch. Collecting asks for each feature
/// about those of a few open groups, so the last ones asked for stay decoded.
pub(crate) struct Touching<'a> {
    drawn: &'a Packed,
    last: Vec<Option<(usize, Rc<Shape>)>>,
    /// How many edges those have.
    edges: usize,
}

impl<'a> Touching<'a> {
    const LAST: usize = 1024;

    /// Of so many edges in all, some 2 MB, or they could take more memory than
    /// the tile.
    const MOST_EDGES: usize = 1 << 17;

    /// An outline of more bytes, at least two an edge, is taken to touch, so
    /// none is decoded that would push most others out.
    const LONG: usize = Self::MOST_EDGES / 4;

    pub(crate) fn new(drawn: &'a Packed) -> Self {
        Self {
            drawn,
            last: vec![None; drawn.len().min(Self::LAST)],
            edges: 0,
        }
    }

    /// Of two whose boxes meet.
    pub(crate) fn touch(&mut self, a: usize, b: usize) -> bool {
        if [a, b]
            .iter()
            .any(|&i| self.drawn.bytes(i).len() > Self::LONG)
        {
            return true;
        }
        let (a, b) = (self.shape(a), self.shape(b));
        a.zip(b).is_some_and(|(a, b)| a.touches(&b))
    }

    fn shape(&mut self, i: usize) -> Option<Rc<Shape>> {
        let at = i % self.last.len();
        if let Some((_, shape)) = self.last[at].as_ref().filter(|last| last.0 == i) {
            return Some(Rc::clone(shape));
        }
        let shape = Rc::new(Shape::of(&self.drawn.get(i))?);
        if self.edges + shape.edges.len() > Self::MOST_EDGES {
            self.last.fill(None);
            self.edges = 0;
        }
        self.edges += shape.edges.len();
        let before = self.last[at].replace((i, Rc::clone(&shape)));
        self.edges -= before.map_or(0, |(_, shape)| shape.edges.len());
        Some(shape)
    }
}

/// The coarsest grid that still has a line for every pixel of a retina screen.
const SPECK_EXTENT: i64 = 1024;

/// The outlines a tile drew, for [`rescale`] to see how close they lie.
pub(crate) struct Outlines {
    /// The least coordinate, and how many there are from it.
    low: i32,
    side: i32,
    /// A bit for each point: whether an outline passes through it, has a
    /// vertex there, and has the vertex of a second ring there.
    lines: Vec<u64>,
    corners: Vec<u64>,
    shared: Vec<u64>,
}

impl Outlines {
    /// The points [`Self::of`] marks at most: 20 times what a full tile of
    /// fields has. Only gaps past them may widen.
    const MOST_POINTS: i64 = 1 << 25;

    /// None are kept on a finer grid than this: 3 bits a point would take
    /// gigabytes at 65,536, where a gap of one unit is far below a pixel.
    const MOST_EXTENT: u32 = 8192;

    /// Those of `features`, on the grid of `extent`.
    pub(crate) fn of(features: &Packed, extent: u32) -> Self {
        let (low, side) = match extent {
            ..=Self::MOST_EXTENT => (-(extent as i32 / 8), (extent + extent / 4) as i32),
            _ => (0, 0),
        };
        let none = vec![0; (side as usize).pow(2).div_ceil(64)];
        let mut all = Self {
            low,
            side,
            lines: none.clone(),
            corners: none.clone(),
            shared: none,
        };
        let mut left = Self::MOST_POINTS;
        let mut polygons = Vec::new();
        for feature in features.iter() {
            if let EncodedFeatureGeometry::Parts(parts) = feature {
                for (commands, _) in parts {
                    decode_polygons(&commands, &mut polygons);
                }
            }
            for ring in polygons.drain(..).flatten() {
                for w in ring.windows(2) {
                    let (dx, dy) = (w[1].0 - w[0].0, w[1].1 - w[0].1);
                    let n = dx.abs().max(dy.abs());
                    left -= i64::from(n);
                    if left < 0 {
                        return all;
                    }
                    let part = |d: i32, k: i32| {
                        let n = i64::from(n);
                        (2 * i64::from(d) * i64::from(k) + n).div_euclid(2 * n) as i32
                    };
                    for k in 1..=n {
                        if let Some((word, bit)) =
                            all.at(w[0].0 + part(dx, k), w[0].1 + part(dy, k))
                        {
                            all.lines[word] |= bit;
                            if k == n {
                                all.shared[word] |= all.corners[word] & bit;
                                all.corners[word] |= bit;
                            }
                        }
                    }
                }
            }
        }
        all
    }

    fn at(&self, x: i32, y: i32) -> Option<(usize, u64)> {
        let (x, y) = (x - self.low, y - self.low);
        let inside = (0..self.side).contains(&x) && (0..self.side).contains(&y);
        inside.then(|| {
            let at = y as usize * self.side as usize + x as usize;
            (at / 64, 1 << (at % 64))
        })
    }

    fn has(&self, bits: &[u64], x: i32, y: i32) -> bool {
        self.at(x, y)
            .is_some_and(|(word, bit)| bits[word] & bit != 0)
    }
}

/// The length of an edge, in units, along which [`rescale`] closes a narrow gap.
/// Along shorter ones it would make one outline of two all over a dense place,
/// which fades; from 8 on, more gaps show than in the unlimited tile.
const LONG_EDGE: i32 = 6;

/// Move `ring` from the grid of `from` to the nearest lines of the coarser one
/// of `to`; a coordinate midway goes up, in every feature alike, so a border
/// that two share stays one line.
///
/// It goes down where that closes a gap one unit wide along a [`LONG_EDGE`],
/// which would show if it widened to two. Rounded all one way, half of those
/// gaps widen; rounded outwards everywhere, shapes grow (#922).
///
/// A ring that collapses stays as the smallest triangle: a dense place is made
/// of such rings, and would fade without them. Not on a grid coarser than
/// [`SPECK_EXTENT`], where that would draw it far larger than it is, nor if it
/// is one unit already: of those, as many stay as cover the same.
/// `false` if it goes.
fn rescale(ring: &mut TileRing, from: i64, to: i64, outlines: &Outlines) -> bool {
    let scaled = |v: i32, down: bool| {
        (2 * i64::from(v) * to + from - i64::from(down)).div_euclid(2 * from) as i32
    };
    let area2 = ring_area2(ring);
    let n = ring.len() - 1;
    // The fill lies left of a ring's direction, so outside is to the right.
    let mut moved: TileRing = (0..n)
        .map(|i| {
            let (before, (x, y), after) = (ring[(i + n - 1) % n], ring[i], ring[i + 1]);
            let alone = !outlines.has(&outlines.shared, x, y);
            let gap = |x, y| alone && outlines.has(&outlines.lines, x, y);
            let wide = (after.0 - x).abs().max((before.0 - x).abs()) >= LONG_EDGE;
            let tall = (after.1 - y).abs().max((before.1 - y).abs()) >= LONG_EDGE;
            (
                scaled(x, tall && after.1 < before.1 && gap(x - 1, y)),
                scaled(y, wide && after.0 > before.0 && gap(x, y - 1)),
            )
        })
        .collect();
    moved.push(moved[0]);
    moved.dedup();
    *ring = moved;
    if ring.len() >= 4 && ring_area2(ring) != 0 {
        return true;
    }
    let (x, y) = ring[0];
    let (a, b) = ((x + 1, y), (x, y + 1));
    let (a, b) = if area2 > 0 { (a, b) } else { (b, a) };
    *ring = vec![(x, y), a, b, (x, y)];
    to >= SPECK_EXTENT && area2.abs() > 2
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diagnostics::Diagnostics;

    const SIDE: i32 = 120;

    fn meet(a: &EncodedFeatureGeometry, b: &EncodedFeatureGeometry) -> bool {
        Shape::of(a).unwrap().touches(&Shape::of(b).unwrap())
    }

    /// Which unit cells `features` cover (their rings run along the grid).
    fn covered(features: &[&EncodedFeatureGeometry]) -> Vec<bool> {
        let mut cells = vec![false; (SIDE * SIDE) as usize];
        for feature in features {
            let EncodedFeatureGeometry::Parts(parts) = feature else {
                continue;
            };
            let mut polygons = Vec::new();
            decode_polygons(&parts[0].0, &mut polygons);
            for (i, cell) in cells.iter_mut().enumerate() {
                let (x, y) = (i as i32 % SIDE, i as i32 / SIDE);
                let left = |w: &[(i32, i32)]| {
                    w[0].0 <= x
                        && w[0].0 == w[1].0
                        && (w[0].1.min(w[1].1)..w[0].1.max(w[1].1)).contains(&y)
                };
                *cell |= polygons.iter().any(|rings| {
                    rings
                        .iter()
                        .flat_map(|r| r.windows(2))
                        .filter(|w| left(w))
                        .count()
                        % 2
                        == 1
                });
            }
        }
        cells
    }

    /// Merging what is already drawn covers what it covered, gaps and all.
    #[test]
    fn merging_drawn_features_draws_the_same_cells() {
        let diagnostics = Diagnostics::default();
        let mut seed = 0x2545_f491_4f6c_dd1d_u64;
        let mut random = |n: i32| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % n as u64) as i32
        };
        for _ in 0..120 {
            let boxes: Vec<EncodedFeatureGeometry> = (0..60)
                .map(|_| {
                    let (x, y) = (1 + random(95), 1 + random(95));
                    let (w, h) = (2 + random(20), 2 + random(20));
                    let ring = vec![(x, y), (x + w, y), (x + w, y + h), (x, y + h), (x, y)];
                    EncodedFeatureGeometry::Parts(vec![(
                        encode_tile_polygons(vec![vec![ring]], &diagnostics),
                        GeomType::Polygon,
                    )])
                })
                .collect();
            let all: Vec<_> = boxes.iter().collect();
            let merged = EncodedFeatureGeometry::merge_drawn(
                all.iter().map(|&g| g.clone()),
                (4096, 4096),
                None,
                &diagnostics,
            );
            assert!(covered(&all) == covered(&[&merged]));
        }
    }

    /// On half the grid fields cover as much as they did, but for a gap one
    /// unit wide between long edges: twice as wide it would show, so it closes.
    /// Between short ones it stays, or a town becomes one plot (#922).
    #[test]
    fn half_the_grid_closes_only_long_narrow_gaps() {
        let diagnostics = Diagnostics::default();
        for (gap, size) in [
            (1, LONG_EDGE),
            (2, LONG_EDGE),
            (3, LONG_EDGE),
            (1, 4),
            (2, 4),
        ] {
            let (mut packed, mut before, mut after) = (Packed::default(), 0, 0);
            for i in 0..400 {
                let (w, h) = (size + i % 20 % 2, size + i / 20 % 2);
                let x = i % 20 * (size + gap) + i % 20 / 2;
                let y = i / 20 * (size + gap) + i / 20 / 2;
                let ring = vec![(x, y), (x + w, y), (x + w, y + h), (x, y + h), (x, y)];
                before += ring_area2(&ring);
                packed.push(&EncodedFeatureGeometry::Parts(vec![(
                    encode_tile_polygons(vec![vec![ring]], &diagnostics),
                    GeomType::Polygon,
                )]));
            }
            let all = packed.iter().collect::<Vec<_>>();
            let outlines = Outlines::of(&packed, 4096);
            let half = EncodedFeatureGeometry::merge_drawn(
                all.into_iter(),
                (4096, 2048),
                Some(&outlines),
                &diagnostics,
            );
            let EncodedFeatureGeometry::Parts(parts) = half else {
                panic!("the fields are gone");
            };
            let mut polygons = Vec::new();
            decode_polygons(&parts[0].0, &mut polygons);
            after += 4 * polygons
                .iter()
                .flatten()
                .map(|r| ring_area2(r))
                .sum::<i64>();
            let grown = after as f64 / before as f64 - 1.0;
            if gap == 1 && size == LONG_EDGE {
                assert_eq!(polygons.len(), 1, "a gap is left");
            } else {
                assert!(polygons.len() > 90, "gaps of {gap} closed");
                assert!(grown.abs() < 0.05, "{grown:+.3} of the area at {gap}");
            }
        }
    }

    /// A zigzag of tall edges crosses every row at each: past a limit its cells
    /// are not looked for, or 100,000 edges would take 400 MB.
    #[test]
    fn the_cells_of_an_outline_take_bounded_memory() {
        let cells = |edges: i32| {
            let mut ring: TileRing = (0..edges).map(|i| (i, i % 2 * 4096)).collect();
            ring.push(ring[0]);
            let commands = super::super::encode_finalized(&[vec![ring]]);
            EncodedFeatureGeometry::Parts(vec![(commands, GeomType::Polygon)]).cells(4096)
        };
        assert!(!cells(4_000).is_empty());
        assert!(cells(4_200).is_empty() && cells(100_000).is_empty());
    }

    /// Polygons touch if they share a point, not if only their boxes do.
    #[test]
    fn touching_is_told_from_boxes_that_meet() {
        let draw = |rings: Vec<TileRing>| {
            let commands = encode_tile_polygons(vec![rings], &Diagnostics::default());
            EncodedFeatureGeometry::Parts(vec![(commands, GeomType::Polygon)])
        };
        let square =
            |x: i32, y: i32, w: i32| vec![(x, y), (x + w, y), (x + w, y + w), (x, y + w), (x, y)];
        let mut hole = square(10, 10, 80);
        hole.reverse();
        let frame = draw(vec![square(0, 0, 100), hole]);
        let corner = draw(vec![vec![(0, 0), (50, 0), (0, 50), (0, 0)]]);
        for (a, b, touch) in [
            (&frame, draw(vec![square(100, 20, 9)]), true),
            (&frame, draw(vec![square(101, 20, 9)]), false),
            (&frame, draw(vec![square(2, 2, 3)]), true),
            (&frame, draw(vec![square(20, 20, 9)]), false),
            (&frame, draw(vec![square(90, 20, 3)]), true),
            (&frame, draw(vec![square(-9, -9, 300)]), true),
            (&corner, draw(vec![square(26, 26, 20)]), false),
            (&corner, draw(vec![square(25, 25, 20)]), true),
        ] {
            assert_eq!(meet(a, &b), touch, "{b:?}");
            assert_eq!(meet(&b, a), touch, "{b:?}");
        }
        // Whichever of its polygons lies in the other.
        let far = vec![vec![square(500, 0, 9)], vec![square(20, 20, 9)]];
        let commands = encode_tile_polygons(far, &Diagnostics::default());
        let far = EncodedFeatureGeometry::Parts(vec![(commands, GeomType::Polygon)]);
        let filled = draw(vec![square(0, 0, 100)]);
        assert!(meet(&far, &filled) && meet(&filled, &far));
        assert!(!meet(&far, &frame) && !meet(&frame, &far));
    }

    /// Fields with hundreds of vertices are as common as squares: decoded for
    /// each question, they took most of a tile's time (#922).
    #[test]
    fn detailed_shapes_stay_decoded_within_the_budget() {
        let shape = |vertices: i32| {
            let top = (0..vertices).rev().map(|i| (i, 9 + i % 2));
            let ring = [(0, 0), (vertices - 1, 0)].into_iter().chain(top);
            let rings = vec![ring.chain([(0, 0)]).collect()];
            let commands = encode_tile_polygons(vec![rings], &Diagnostics::default());
            EncodedFeatureGeometry::Parts(vec![(commands, GeomType::Polygon)])
        };
        let mut drawn = Packed::default();
        for vertices in [500, 600, Touching::LONG as i32] {
            drawn.push(&shape(vertices));
        }
        let mut touching = Touching::new(&drawn);
        assert!(touching.touch(0, 1));
        let edges = touching.edges;
        assert!(edges > 1000 && touching.last.iter().flatten().count() == 2);
        // The long one is not decoded, and pushes none out.
        assert!(touching.touch(0, 2) && touching.touch(2, 1));
        assert!(touching.edges == edges && touching.last[2].is_none());
    }

    /// `--extent` has no upper bound, so what is kept for each point has.
    #[test]
    fn outlines_of_a_huge_grid_take_little_memory() {
        for extent in [4096, 65_536, 1 << 30] {
            let outlines = Outlines::of(&Packed::default(), extent);
            assert!(outlines.lines.len() < 1 << 21, "{extent}");
            assert!(!outlines.has(&outlines.lines, 1, 1));
        }
    }

    /// Written between the lines of a grid twice as fine, every coordinate is
    /// odd and every part keeps its shape and place.
    #[test]
    fn a_coarse_grid_is_written_between_the_lines() {
        let ring = |x: i32| vec![(x, 1), (x + 9, 1), (x + 9, 8), (x, 1)];
        let commands = encode_tile_polygons(
            vec![vec![ring(-3)], vec![ring(20)]],
            &Diagnostics::default(),
        );
        let drawn = EncodedFeatureGeometry::Parts(vec![(commands, GeomType::Polygon)]);
        let decoded = |g: EncodedFeatureGeometry| {
            let EncodedFeatureGeometry::Parts(parts) = g else {
                panic!("nothing drawn");
            };
            let mut polygons = Vec::new();
            decode_polygons(&parts[0].0, &mut polygons);
            polygons.concat()
        };
        let mut expected = decoded(drawn.clone());
        for at in expected.iter_mut().flatten() {
            *at = (2 * at.0 - 1, 2 * at.1 - 1);
        }
        assert_eq!(decoded(drawn.between_lines()), expected);
    }

    #[test]
    fn a_ring_that_collapses_on_a_coarser_grid_stays_as_a_speck() {
        let alone = Outlines::of(&Packed::default(), 4096);
        let scaled = |mut ring: TileRing| {
            rescale(&mut ring, 4096, 1024, &alone);
            ring
        };
        assert_eq!(
            scaled(vec![(0, 0), (9, 0), (9, 9), (0, 9), (0, 0)]),
            [(0, 0), (2, 0), (2, 2), (0, 2), (0, 0)]
        );
        let outer = scaled(vec![(8, 8), (9, 8), (9, 11), (8, 8)]);
        assert_eq!(outer, [(2, 2), (3, 2), (2, 3), (2, 2)]);
        let hole = scaled(vec![(8, 8), (9, 11), (9, 8), (8, 8)]);
        assert_eq!(hole, [(2, 2), (2, 3), (3, 2), (2, 2)]);
        let mut ring = vec![(8, 8), (9, 8), (9, 11), (8, 8)];
        assert!(!rescale(&mut ring, 4096, 512, &alone));
    }

    /// Every fourth square of one unit rounds to one four times as large. A
    /// speck for each of the others drew a tile of such squares 7 times over.
    #[test]
    fn specks_do_not_grow_with_the_grid() {
        let mut rings: Vec<TileRing> = (0..4096)
            .map(|i| (i % 64 * 5, i / 64 * 5))
            .map(|(x, y)| vec![(x, y), (x + 1, y), (x + 1, y + 1), (x, y + 1), (x, y)])
            .collect();
        let alone = Outlines::of(&Packed::default(), 4096);
        for (from, to) in [(4096, 2048), (2048, 1024), (1024, 512)] {
            rings.retain_mut(|ring| rescale(ring, from, to, &alone));
            let area2: i64 = rings.iter().map(|r| ring_area2(r)).sum();
            let area = area2 * (4096 / to).pow(2) / 2;
            assert!((3700..4500).contains(&area), "{area} of 4096 on {to}");
        }
    }
}
