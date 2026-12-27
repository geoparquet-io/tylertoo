//! #922: merging polygons that a size-valve pass already drew. A pass unions
//! what the pass before it drew, in tile units, so it never goes back to the
//! source geometry, and the features it starts from hold only what shows.

use super::{
    encode_tile_polygons, resolve_part_overlaps, ring_area2, zigzag_decode, zigzag_encode,
    EncodedFeatureGeometry, TileRing, CMD_CLOSE_PATH, CMD_LINE_TO, CMD_MOVE_TO,
};
use crate::vector_tile::tile::GeomType;
use std::collections::HashSet;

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
    /// unioned where they touch. They were drawn on the grid of `from`.
    pub(crate) fn merge_drawn(
        drawn: impl Iterator<Item = Self>,
        (from, extent): (u32, u32),
        shared: &HashSet<(i32, i32)>,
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
        if from != extent {
            let stays = |r: &mut TileRing| rescale(r, from.into(), extent.into(), shared);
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

    pub(crate) fn get(&self, i: usize) -> EncodedFeatureGeometry {
        let start = i.checked_sub(1).map_or(0, |before| self.ends[before]);
        let mut bytes = &self.bytes[start..self.ends[i]];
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

    pub(crate) fn iter(&self) -> impl Iterator<Item = EncodedFeatureGeometry> + '_ {
        (0..self.len()).map(|i| self.get(i))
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
}

/// One vertex in this many is looked at to tell what merging would save.
const SAMPLE: u64 = 8;

/// A sample of the places where the rings of `features`, given with their
/// names, have a vertex: each with the features that have one there. Merged,
/// they have none.
pub(crate) fn vertices_by_place(
    features: impl Iterator<Item = (u32, EncodedFeatureGeometry)>,
) -> Vec<((i32, i32), u32)> {
    let mut vertices = Vec::new();
    let mut polygons = Vec::new();
    for (name, feature) in features {
        if let EncodedFeatureGeometry::Parts(parts) = feature {
            for (commands, _) in parts {
                decode_polygons(&commands, &mut polygons);
            }
        }
        for ring in polygons.drain(..).flatten() {
            let sampled = ring[1..].iter().filter(|&&(x, y)| {
                let place = u64::from(x as u32) << 32 | u64::from(y as u32);
                place.wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 40 & (SAMPLE - 1) == 0
            });
            vertices.extend(sampled.map(|&at| (at, name)));
        }
    }
    vertices.sort_unstable();
    vertices
}

/// The vertices that more than one ring of `features` has.
pub(crate) fn shared_vertices(features: &Packed) -> HashSet<(i32, i32)> {
    // A quarter of the grid's columns at a time holds a quarter of the vertices.
    const TURNS: i32 = 4;
    let mut shared = HashSet::new();
    let mut vertices: Vec<(i32, i32)> = Vec::new();
    let mut polygons = Vec::new();
    for turn in 0..TURNS {
        vertices.clear();
        for feature in features.iter() {
            if let EncodedFeatureGeometry::Parts(parts) = feature {
                for (commands, _) in parts {
                    decode_polygons(&commands, &mut polygons);
                }
            }
            for ring in polygons.drain(..).flatten() {
                vertices.extend(ring[1..].iter().filter(|v| v.0.rem_euclid(TURNS) == turn));
            }
        }
        vertices.sort_unstable();
        shared.extend(vertices.windows(2).filter(|w| w[0] == w[1]).map(|w| w[0]));
    }
    shared
}

/// The coarsest grid that still has a line for every pixel of a retina screen.
const SPECK_EXTENT: i64 = 1024;

/// Move `ring` from the grid of `from` to the coarser one of `to`.
///
/// Half of all coordinates lie midway between two lines of half the grid.
/// Rounded all one way, half of the thin gaps between features widen, and a
/// gap a pixel wide shows: twice as many did (#922). So a vertex midway goes
/// to the side outside the fill, where it narrows the gap, but for one that
/// two features share: that goes one way, or their border would be two lines.
///
/// A gap this closes is rounded one way after all, and a ring that collapses
/// even so stays as the smallest triangle: a dense place is made of such
/// rings, and would fade without them. Not on a grid coarser than
/// [`SPECK_EXTENT`], where that would draw it far larger than it is: `false`.
fn rescale(ring: &mut TileRing, from: i64, to: i64, shared: &HashSet<(i32, i32)>) -> bool {
    let scaled = |v: i32, up: bool| {
        (2 * i64::from(v) * to + from - i64::from(!up)).div_euclid(2 * from) as i32
    };
    let outer = ring_area2(ring) > 0;
    let n = ring.len() - 1;
    let round = |narrow: bool| {
        // The fill lies left of a ring's direction, so outside is to the right.
        let mut moved: TileRing = (0..n)
            .map(|i| {
                let (before, (x, y), after) = (ring[(i + n - 1) % n], ring[i], ring[i + 1]);
                let one_way = !narrow || shared.contains(&(x, y));
                (
                    scaled(x, one_way || after.1 > before.1),
                    scaled(y, one_way || after.0 < before.0),
                )
            })
            .collect();
        moved.push(moved[0]);
        moved.dedup();
        (moved.len() >= 4 && ring_area2(&moved) != 0).then_some(moved)
    };
    // Twice the area, so a speck or a square of one unit.
    if to < SPECK_EXTENT && ring_area2(ring).abs() <= 2 {
        return false;
    }
    if let Some(moved) = round(true).or_else(|| round(false)) {
        *ring = moved;
        return true;
    }
    if to < SPECK_EXTENT {
        return false;
    }
    let (x, y) = (scaled(ring[0].0, true), scaled(ring[0].1, true));
    let (a, b) = ((x + 1, y), (x, y + 1));
    let (a, b) = if outer { (a, b) } else { (b, a) };
    *ring = vec![(x, y), a, b, (x, y)];
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diagnostics::Diagnostics;

    const SIDE: i32 = 120;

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
                &HashSet::new(),
                &diagnostics,
            );
            assert!(covered(&all) == covered(&[&merged]));
        }
    }

    #[test]
    fn a_ring_that_collapses_on_a_coarser_grid_stays_as_a_speck() {
        let scaled = |mut ring: TileRing| {
            rescale(&mut ring, 4096, 1024, &HashSet::new());
            ring
        };
        assert_eq!(
            scaled(vec![(0, 0), (9, 0), (9, 9), (0, 9), (0, 0)]),
            [(0, 0), (2, 0), (2, 2), (0, 2), (0, 0)]
        );
        let outer = scaled(vec![(8, 8), (9, 8), (9, 9), (8, 8)]);
        assert_eq!(outer, [(2, 2), (3, 2), (2, 3), (2, 2)]);
        let hole = scaled(vec![(8, 8), (9, 9), (9, 8), (8, 8)]);
        assert_eq!(hole, [(2, 2), (2, 3), (3, 2), (2, 2)]);
        let mut ring = vec![(8, 8), (9, 8), (9, 9), (8, 8)];
        assert!(!rescale(&mut ring, 4096, 512, &HashSet::new()));
    }

    /// Half of all coordinates lie midway between two lines of half the grid.
    #[test]
    fn half_the_grid_never_narrows_the_fill() {
        let square =
            |x: i32, y: i32, w: i32| vec![(x, y), (x + w, y), (x + w, y + w), (x, y + w), (x, y)];
        for (x, y) in [(20, 20), (21, 20), (20, 21), (21, 21), (-21, -20)] {
            for w in 5..9 {
                let mut outer = square(x, y, w);
                let mut hole: TileRing = outer.iter().rev().copied().collect();
                rescale(&mut outer, 4096, 2048, &HashSet::new());
                rescale(&mut hole, 4096, 2048, &HashSet::new());
                let exact = i64::from(2 * w * w);
                let (fill, gap) = (4 * ring_area2(&outer), -4 * ring_area2(&hole));
                assert!(gap <= exact && exact <= fill, "{x},{y},{w}: {gap} {fill}");
                assert!(gap > 0, "a gap that shows stays");
            }
        }
    }
}
