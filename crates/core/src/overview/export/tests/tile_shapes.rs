//! What the tiles of one feature draw, put back together, against the feature
//! itself: the clip and the encode as the export runs them, and an oracle that
//! works on whole-world tile units and never clips.

use std::collections::BTreeSet;

use proptest::prelude::*;

use super::*;
use crate::mvt::EncodedFeatureGeometry;
use crate::overview::pass2_tests::cases;
use crate::vector_tile::tile::GeomType;

type Xy = (f64, f64);
type Line = Vec<Xy>;

/// Tile units a tile.
const EXTENT: f64 = 4096.0;

/// How far a rounded and repaired outline may lie from the one it draws, in
/// tile units.
const SLACK: f64 = 3.0;

/// World units a tile unit at `zoom`.
fn unit(zoom: u8) -> f64 {
    tile_width(zoom) / EXTENT
}

/// A geometry in tile units from the world's north-west corner, on the plane.
fn on_plane(g: &Geometry<f64>, zoom: u8) -> Geometry<f64> {
    g.map_coords(|c| {
        plane().grid.snap(geo::Coord {
            x: c.x * unit(zoom) - HALF_WORLD,
            y: HALF_WORLD - c.y * unit(zoom),
        })
    })
}

/// What one feature draws in a tile, from the tile's corner.
#[derive(Debug, Default, PartialEq)]
struct Drawn {
    points: Vec<(i32, i32)>,
    lines: Vec<Line>,
    rings: Vec<Line>,
}

type Tiles = BTreeMap<(u32, u32), Drawn>;

/// Decode a command stream as MVT 2.1 (4.3) spells it, refusing what the
/// spec forbids: a `LineTo` that stays in place, a line or ring too short, a
/// ring that repeats its first vertex or has no area.
fn decode(commands: &[u32], kind: GeomType, out: &mut Drawn) -> Result<(), String> {
    let mut words = commands.iter().copied();
    let (mut x, mut y) = (0i32, 0i32);
    let mut path: Vec<(i32, i32)> = Vec::new();
    let mut paths = Vec::new();
    let mut last = 0;
    while let Some(command) = words.next() {
        let (id, count) = (command & 7, command >> 3);
        let fits = match kind {
            _ if last == 0 => id == 1,
            GeomType::Linestring => matches!((last, id), (1, 2) | (2, 1)),
            GeomType::Polygon => matches!((last, id), (1, 2) | (2, 7) | (7, 1)),
            _ => false,
        };
        let one = kind != GeomType::Point && id != 2;
        if !fits || count == 0 || one && count != 1 {
            return Err(format!("{kind:?}: command {id} x{count} after {last}"));
        }
        last = id;
        if id == 7 {
            paths.push(std::mem::take(&mut path));
            continue;
        }
        if id == 1 && !path.is_empty() {
            paths.push(std::mem::take(&mut path));
        }
        for _ in 0..count {
            let (Some(dx), Some(dy)) = (words.next(), words.next()) else {
                return Err("cut short".into());
            };
            let back = |v: u32| (v >> 1) as i32 ^ -((v & 1) as i32);
            if id == 2 && dx == 0 && dy == 0 {
                return Err(format!("{kind:?}: a LineTo of (0, 0)"));
            }
            (x, y) = (x + back(dx), y + back(dy));
            path.push((x, y));
        }
    }
    if last != if kind == GeomType::Polygon { 7 } else { 2 } && kind != GeomType::Point {
        return Err(format!("{kind:?}: ends on command {last}"));
    }
    let float = |p: &Vec<(i32, i32)>| p.iter().map(|&(x, y)| (x.into(), y.into())).collect();
    match kind {
        GeomType::Point => out.points.extend(path),
        GeomType::Linestring => {
            paths.push(path);
            out.lines.extend(paths.iter().map(float));
        }
        _ => {
            for ring in &paths {
                if ring.len() < 3 || ring.first() == ring.last() {
                    return Err(format!("a ring of {ring:?}"));
                }
                let mut ring: Line = float(ring);
                ring.push(ring[0]);
                if area(&ring) == 0.0 {
                    return Err(format!("a ring without area: {ring:?}"));
                }
                out.rings.push(ring);
            }
        }
    }
    Ok(())
}

/// What `parts` draw once their tile is an MLT.
#[cfg(feature = "mlt")]
fn through_mlt(parts: &[(Vec<u32>, GeomType)]) -> Result<Drawn, String> {
    use crate::tile_format::{finish_tile, mlt_to_mvt, MltProfile, TileFormat};
    let mut layer = crate::mvt::LayerBuilder::new("l").build();
    layer.features = (parts.iter())
        .map(|(commands, kind)| crate::vector_tile::tile::Feature {
            geometry: commands.clone(),
            r#type: Some(*kind as i32),
            ..Default::default()
        })
        .collect();
    let tile = crate::vector_tile::Tile {
        layers: vec![layer],
    };
    let mlt = finish_tile(tile.encode_to_vec(), TileFormat::Mlt, MltProfile::Web)?;
    let mut out = Drawn::default();
    for f in &decode_tile(&mlt_to_mvt(&mlt)?).layers[0].features {
        decode(&f.geometry, f.r#type(), &mut out)?;
    }
    Ok(out)
}

/// What `g`, on the plane, draws in each tile, and the tiles the scan counts
/// it in: from its packed bytes, as an export reads it.
fn draw(
    g: &Geometry<f64>,
    zoom: u8,
    opts: &ExportOptions,
) -> Result<(Tiles, BTreeSet<u64>), String> {
    let diagnostics = crate::diagnostics::Diagnostics::silent();
    let plane = plane();
    let mut bytes = Vec::new();
    plane.grid.pack(&mut bytes, g);
    let all = (0, u64::MAX);
    let (_, members) =
        file::packed_tile_members(&bytes, None, zoom, (plane, opts), all, &diagnostics)
            .map_err(|e| e.to_string())?;
    let column = arrow_array::BinaryArray::from_vec(vec![&bytes]);
    let mut boxes = Vec::new();
    file::packed_boxes(&[&column], (plane, zoom), &mut boxes).map_err(|e| e.to_string())?;
    let (_, counts) = super::super::size_bboxes(&boxes, zoom, opts, true);
    let counted: BTreeSet<u64> = counts.keys().copied().collect();
    if counts.values().any(|&n| n != 1) {
        return Err("one feature counts once a tile".into());
    }
    let mut out = BTreeMap::new();
    for (key, member) in members {
        if !counted.contains(&key) {
            return Err(format!("tile {key} is drawn but was not counted"));
        }
        let member = match member.to_store(&bytes) {
            NewGeom::Point(p) => Geometry::Point(p),
            NewGeom::Packed(b, _) => plane.grid.unpack(b).map_err(|e| e.to_string())?,
        };
        let (x, y) = key_to_xy(key, zoom);
        let tile = tile_box(TileCoord::new(x, y, zoom));
        let extent = opts.extent;
        let mut drawn = Drawn::default();
        match EncodedFeatureGeometry::encode(&member, &tile, extent, &diagnostics) {
            EncodedFeatureGeometry::Parts(parts) => {
                #[cfg(feature = "mlt")]
                let again = through_mlt(&parts)?;
                for (commands, kind) in parts {
                    decode(&commands, kind, &mut drawn)?;
                }
                #[cfg(feature = "mlt")]
                if again != drawn {
                    return Err(format!("as MLT {again:?}, not {drawn:?}"));
                }
            }
            // Counted by the ledger: it draws nothing here.
            _ => continue,
        }
        if out.insert((x, y), drawn).is_some() {
            return Err(format!("two members in {x}/{y}"));
        }
    }
    Ok((out, counted))
}

/// The feature itself, in tile units from the world's corner, in every place
/// the world repeats it.
#[derive(Default)]
struct Source {
    points: Vec<Xy>,
    lines: Vec<Line>,
    /// Each ring, and what it adds to the count where it winds once its own
    /// way: 1 for an exterior, -1 for a hole. No way of its own: 0.
    rings: Vec<(Line, i32, bool)>,
    /// A ring that is nearly balanced: rounding decides which way it winds.
    unsure: bool,
}

impl Source {
    fn of(g: &Geometry<f64>, zoom: u8) -> Self {
        let mut out = Self::default();
        let world = EXTENT * f64::from(1u32 << zoom);
        for shift in [-world, 0.0, world] {
            out.add(g, &|c| {
                let x = (c.x + HALF_WORLD) / unit(zoom) + shift;
                (x, (HALF_WORLD - c.y) / unit(zoom))
            });
        }
        out
    }

    fn add(&mut self, g: &Geometry<f64>, at: &dyn Fn(geo::Coord<f64>) -> Xy) {
        let line = |l: &LineString<f64>| -> Line { l.0.iter().map(|c| at(*c)).collect() };
        let mut polygon = |p: &geo::Polygon<f64>| {
            let rings = std::iter::once((p.exterior(), 1));
            for (ring, role) in rings.chain(p.interiors().iter().map(|r| (r, -1))) {
                let ring = line(ring);
                let (net, gross) = (area(&ring), gross_area(&ring));
                let long: f64 = ring.windows(2).map(|w| length(w[0], w[1])).sum();
                self.unsure |= net.abs() < 2.0 * long && gross > 2.0 * long;
                self.rings.push((ring, role, net > 0.0));
            }
        };
        match g {
            Geometry::Point(p) => self.points.push(at(p.0)),
            Geometry::MultiPoint(m) => self.points.extend(m.0.iter().map(|p| at(p.0))),
            Geometry::Line(l) => self.lines.push(vec![at(l.start), at(l.end)]),
            Geometry::LineString(l) => self.lines.push(line(l)),
            Geometry::MultiLineString(m) => self.lines.extend(m.0.iter().map(line)),
            Geometry::Polygon(p) => polygon(p),
            Geometry::MultiPolygon(m) => m.0.iter().for_each(polygon),
            Geometry::Rect(r) => polygon(&r.to_polygon()),
            Geometry::Triangle(t) => polygon(&t.to_polygon()),
            Geometry::GeometryCollection(m) => m.0.iter().for_each(|g| self.add(g, at)),
        }
    }

    /// Whether the feature covers `p` in one of its three places: tippecanoe's
    /// `fill_type_positive` over all its rings, each turned its role's way.
    fn covers(&self, p: Xy) -> bool {
        let count = |(ring, role, positive): &(Line, i32, bool)| {
            winding(ring, p) * role * if *positive { 1 } else { -1 }
        };
        let mut places = self.rings.chunks(self.rings.len() / 3);
        places.any(|rings| rings.iter().map(count).sum::<i32>() > 0)
    }

    fn off_outline(&self, p: Xy) -> bool {
        let far = |(ring, ..): &(Line, i32, bool)| distance(ring, p) > SLACK;
        self.rings.iter().all(far)
    }
}

/// The shoelace area, positive clockwise on a map whose y grows south.
fn area(ring: &[Xy]) -> f64 {
    let Some(&(ox, oy)) = ring.first() else {
        return 0.0;
    };
    let terms = ring
        .windows(2)
        .map(|w| (w[0].0 - ox) * (w[1].1 - oy) - (w[1].0 - ox) * (w[0].1 - oy));
    terms.sum::<f64>() / 2.0
}

fn gross_area(ring: &[Xy]) -> f64 {
    let (x, y) = (ring.iter().map(|p| p.0), ring.iter().map(|p| p.1));
    let span = |v: &mut dyn Iterator<Item = f64>| {
        let (lo, hi) = v.fold((f64::MAX, f64::MIN), |(l, h), v| (l.min(v), h.max(v)));
        hi - lo
    };
    span(&mut x.into_iter()) * span(&mut y.into_iter())
}

/// How often a closed `ring` winds round `p`, by the sum of the angles.
fn winding(ring: &[Xy], p: Xy) -> i32 {
    let turn = |w: &[Xy]| {
        let (a, b) = ((w[0].0 - p.0, w[0].1 - p.1), (w[1].0 - p.0, w[1].1 - p.1));
        libm::atan2(a.0 * b.1 - a.1 * b.0, a.0 * b.0 + a.1 * b.1)
    };
    let turns = ring.windows(2).map(turn).sum::<f64>() / std::f64::consts::TAU;
    turns.round() as i32
}

fn length(a: Xy, b: Xy) -> f64 {
    libm::hypot(a.0 - b.0, a.1 - b.1)
}

/// From `p` to the nearest place of `line`.
fn distance(line: &[Xy], p: Xy) -> f64 {
    let to = |w: &[Xy]| {
        let (a, b) = (w[0], w[1]);
        let d = (b.0 - a.0, b.1 - a.1);
        let along = ((p.0 - a.0) * d.0 + (p.1 - a.1) * d.1) / (d.0 * d.0 + d.1 * d.1);
        let t = if along.is_finite() {
            along.clamp(0.0, 1.0)
        } else {
            0.0
        };
        length((a.0 + t * d.0, a.1 + t * d.1), p)
    };
    line.windows(2).map(to).fold(f64::MAX, f64::min)
}

/// The tile that holds `p`, and `p` from its corner, if the world has one.
fn home((x, y): Xy, zoom: u8) -> Option<((u32, u32), Xy)> {
    let last = f64::from((1u32 << zoom) - 1);
    let (tx, ty) = ((x / EXTENT).floor(), (y / EXTENT).floor());
    let there = (0.0..=last).contains(&tx) && (0.0..=last).contains(&ty);
    let from = (x - tx * EXTENT, y - ty * EXTENT);
    there.then_some(((tx as u32, ty as u32), from))
}

/// Everything that must hold of the tiles of `g`, given in tile units from
/// the world's corner.
fn assert_tiles_draw(g: &Geometry<f64>, zoom: u8, tile_buffer: u32) -> Result<(), String> {
    let opts = ExportOptions {
        tile_buffer,
        ..Default::default()
    };
    let g = &on_plane(g, zoom);
    let (tiles, counted) = draw(g, zoom, &opts)?;
    let source = Source::of(g, zoom);
    let buffer = f64::from(tile_buffer) * EXTENT / 256.0;

    // Points: each in every tile whose buffered box holds it, and no other.
    let mut want: BTreeMap<(u32, u32), Vec<(i32, i32)>> = BTreeMap::new();
    let last = i64::from((1u32 << zoom) - 1);
    for &(x, y) in &source.points {
        let near = |v: f64| {
            let at = |v: f64| (v / EXTENT).floor() as i64;
            (at(v - buffer) - 1).max(0)..=(at(v + buffer) + 1).min(last)
        };
        for (tx, ty) in near(x).flat_map(|tx| near(y).map(move |ty| (tx, ty))) {
            let (x, y) = (x - tx as f64 * EXTENT, y - ty as f64 * EXTENT);
            let inside = |v: f64| (-buffer..=EXTENT + buffer).contains(&v);
            if inside(x) && inside(y) {
                let at = ((x + 0.5).floor() as i32, (y + 0.5).floor() as i32);
                want.entry((tx as u32, ty as u32)).or_default().push(at);
            }
        }
    }
    let mut got: BTreeMap<(u32, u32), Vec<(i32, i32)>> = BTreeMap::new();
    for (&tile, drawn) in tiles.iter().filter(|(_, d)| !d.points.is_empty()) {
        got.insert(tile, drawn.points.clone());
    }
    let sorted = |all: BTreeMap<(u32, u32), Vec<(i32, i32)>>| {
        let each = all.into_iter().map(|(tile, mut points)| {
            points.sort_unstable();
            (tile, points)
        });
        each.collect::<Vec<_>>()
    };
    let (got, want) = (sorted(got), sorted(want));
    if got != want {
        return Err(format!("points: {got:?}, not {want:?}"));
    }

    // A point is drawn wherever it is counted. North or south of the world and
    // its buffer there is no tile: such a point is counted in the edge row
    // (rows are clamped) and drawn nowhere, as in tippecanoe.
    if matches!(g, Geometry::Point(_) | Geometry::MultiPoint(_)) {
        let world = EXTENT * f64::from(1u32 << zoom);
        let north = source.points.iter().any(|p| p.1 < -buffer);
        let south = source.points.iter().any(|p| p.1 > world + buffer);
        for (x, y) in counted.iter().map(|&key| key_to_xy(key, zoom)) {
            let beyond = (y == 0 && north) || (i64::from(y) == last && south);
            if !tiles.contains_key(&(x, y)) && !beyond {
                return Err(format!("{x}/{y} is counted, not drawn"));
            }
        }
    }

    // Nothing past the buffer, and no line where the source has none.
    for (tile, drawn) in &tiles {
        let corner = (f64::from(tile.0) * EXTENT, f64::from(tile.1) * EXTENT);
        for &(x, y) in drawn.lines.iter().chain(&drawn.rings).flatten() {
            let inside = |v: f64| (-buffer - 1.0..=EXTENT + buffer + 1.0).contains(&v);
            if !inside(x) || !inside(y) {
                return Err(format!("{tile:?}: ({x}, {y}) is past the buffer"));
            }
        }
        for &(x, y) in drawn.lines.iter().flatten() {
            let p = (x + corner.0, y + corner.1);
            if !source.lines.iter().any(|l| distance(l, p) < SLACK) {
                return Err(format!("{tile:?}: the line goes by {p:?}"));
            }
        }
    }

    // Every place of a line is drawn in the tile that holds it. A piece too
    // short to draw is left out: none that reaches `SLACK` past the place.
    for line in &source.lines {
        for w in line.windows(2).filter(|w| length(w[0], w[1]) > 4.0 * SLACK) {
            for i in 1..8 {
                let t = f64::from(i) / 8.0;
                let p = (
                    w[0].0 + t * (w[1].0 - w[0].0),
                    w[0].1 + t * (w[1].1 - w[0].1),
                );
                let Some((tile, at)) = home(p, zoom) else {
                    continue;
                };
                let inside = |v: f64| (SLACK..EXTENT - SLACK).contains(&v);
                let drawn = tiles.get(&tile).map_or(&[][..], |d| &d.lines);
                if inside(at.0) && inside(at.1) && !drawn.iter().any(|l| distance(l, at) < SLACK) {
                    return Err(format!("no line at {p:?} in {tile:?}"));
                }
            }
        }
    }

    // Polygons: over a lattice of places, the tile that holds one fills it if
    // the source does.
    if source.rings.is_empty() || source.unsure {
        return Ok(());
    }
    const PLACES: i32 = 40;
    for (ring, ..) in &source.rings {
        let bounds = |v: &dyn Fn(&Xy) -> f64| {
            let v = ring.iter().map(v);
            v.fold((f64::MAX, f64::MIN), |(l, h), v| (l.min(v), h.max(v)))
        };
        let (x, y) = (bounds(&|p| p.0), bounds(&|p| p.1));
        for (i, j) in (0..PLACES).flat_map(|i| (0..PLACES).map(move |j| (i, j))) {
            let at = |(lo, hi): (f64, f64), i: i32| {
                lo - 20.0 + (hi - lo + 40.0) * (f64::from(i) + 0.37) / f64::from(PLACES)
            };
            let p = (at(x, i), at(y, j));
            let Some((tile, at)) = home(p, zoom) else {
                continue;
            };
            if !source.off_outline(p) {
                continue;
            }
            let odd = tiles.get(&tile).is_some_and(|d| {
                let inside = d.rings.iter().filter(|r| winding(r, at) != 0);
                inside.count() % 2 == 1
            });
            if odd != source.covers(p) {
                return Err(format!("{p:?} in {tile:?}: filled is {odd}"));
            }
        }
    }
    Ok(())
}

/// Offsets from a tile corner, in tile units: over the buffer, over a tile or
/// two, or within one unit.
fn offsets(points: std::ops::Range<usize>) -> impl Strategy<Value = Line> {
    let reach =
        prop_oneof![1 => Just(0.4f64), 2 => Just(200.0), 4 => Just(1500.0), 2 => Just(6000.0)];
    let one = (-1.0f64..1.0, -1.0f64..1.0);
    (
        reach,
        (-0.5f64..0.5, -0.5f64..0.5),
        prop::collection::vec(one, points),
    )
        .prop_map(|(reach, (cx, cy), all)| {
            all.into_iter()
                .map(|(x, y)| ((x + cx) * reach, (y + cy) * reach))
                .collect()
        })
}

fn string(points: &Line) -> LineString<f64> {
    LineString::from(points.clone())
}

/// A star round its first point, whose rays the rest set: a valid polygon,
/// with a hole or not, wound either way.
fn star() -> impl Strategy<Value = geo::Polygon<f64>> {
    let rays = prop::collection::vec(0.25f64..1.0, 5..40);
    let reach = prop_oneof![Just(3.0f64), Just(300.0), Just(3000.0), Just(5000.0)];
    let centre = (-0.7f64..0.7, -0.7f64..0.7);
    (rays, reach, centre, any::<[bool; 3]>()).prop_map(|(rays, reach, (cx, cy), [hole, a, b])| {
        let ring = |scale: f64, back: bool| {
            let n = rays.len() as f64;
            let mut ring: Vec<Xy> = (rays.iter().zip(0..))
                .map(|(ray, i)| {
                    let turn = std::f64::consts::TAU * f64::from(i) / n;
                    let far = reach * ray * scale;
                    (
                        cx * reach + far * libm::cos(turn),
                        cy * reach + far * libm::sin(turn),
                    )
                })
                .collect();
            if back {
                ring.reverse();
            }
            LineString::from(ring)
        };
        let holes = hole.then(|| ring(0.5, b));
        geo::Polygon::new(ring(1.0, a), holes.into_iter().collect())
    })
}

/// Any geometry round the corner of a tile, in tile units from it.
fn near_corner() -> impl Strategy<Value = Geometry<f64>> {
    let tangle = || offsets(3..9).prop_map(|p| geo::Polygon::new(string(&p), vec![]));
    let polygon = || prop_oneof![3 => star(), 2 => tangle()];
    let corner = |p: &Line, i: usize| geo::Coord::from(p[i]);
    let one = prop_oneof![
        offsets(1..2).prop_map(|p| Point::from(p[0]).into()),
        offsets(1..12).prop_map(|p| Geometry::MultiPoint(p.into())),
        offsets(2..12).prop_map(|p| string(&p).into()),
        prop::collection::vec(offsets(2..6), 1..4).prop_map(|all| {
            Geometry::MultiLineString(geo::MultiLineString(all.iter().map(string).collect()))
        }),
        polygon().prop_map(Geometry::Polygon),
        prop::collection::vec(polygon(), 1..5)
            .prop_map(|all| Geometry::MultiPolygon(geo::MultiPolygon(all))),
        offsets(2..3).prop_map(move |p| geo::Line::new(corner(&p, 0), corner(&p, 1)).into()),
        offsets(2..3).prop_map(move |p| geo::Rect::new(corner(&p, 0), corner(&p, 1)).into()),
        offsets(3..4).prop_map(|p| geo::Triangle::from([p[0], p[1], p[2]]).into()),
    ];
    one.prop_recursive(2, 8, 4, |inner| {
        prop::collection::vec(inner, 1..4)
            .prop_map(|all| Geometry::GeometryCollection(geo::GeometryCollection(all)))
    })
}

/// A corner of the tiles at `zoom`, half the time on the date line.
fn at_corner(zoom: u8, (x, y): (prop::sample::Index, prop::sample::Index), edge: u8) -> Xy {
    let side = 1usize << zoom;
    let column = match edge {
        0 => 0,
        1 => side,
        _ => x.index(side + 1),
    };
    // Off the poles, where nothing is on the other side.
    let row = if zoom == 0 {
        0.5
    } else {
        (1 + y.index(side.max(2) - 1)) as f64
    };
    (column as f64 * EXTENT, row * EXTENT)
}

fn moved(g: &Geometry<f64>, (x, y): Xy) -> Geometry<f64> {
    g.map_coords(|c| geo::Coord {
        x: c.x + x,
        y: c.y + y,
    })
}

/// `g` with each part of a multipolygon or multilinestring `gap` east of the
/// part before it.
fn spread(g: Geometry<f64>, gap: f64) -> Geometry<f64> {
    fn apart<T: MapCoords<f64, f64, Output = T>>(parts: Vec<T>, gap: f64) -> Vec<T> {
        let east = |(i, part): (usize, T)| {
            let by = i as f64 * gap;
            part.map_coords(|c| geo::Coord { x: c.x + by, ..c })
        };
        parts.into_iter().enumerate().map(east).collect()
    }
    match g {
        Geometry::MultiPolygon(m) => geo::MultiPolygon(apart(m.0, gap)).into(),
        Geometry::MultiLineString(m) => geo::MultiLineString(apart(m.0, gap)).into(),
        g => g,
    }
}

proptest! {
    #![proptest_config(cases(80))]

    /// The tiles of any geometry, near any corner, put back together, are it.
    #[test]
    fn the_tiles_of_a_feature_draw_the_feature(
        g in near_corner(),
        zoom in 0u8..=14,
        corner in any::<(prop::sample::Index, prop::sample::Index)>(),
        edge in 0u8..4,
        gap in 0u8..12,
        tile_buffer in prop_oneof![2 => Just(5u32), 1 => Just(0), 1 => 1u32..70],
    ) {
        let g = if zoom < 6 { g } else { spread(g, f64::from(gap) * EXTENT) };
        let g = moved(&g, at_corner(zoom, corner, edge));
        if let Err(e) = assert_tiles_draw(&g, zoom, tile_buffer) {
            prop_assert!(false, "z{} buffer {}: {}", zoom, tile_buffer, e);
        }
    }

    /// A ring that crosses itself covers as much where tile edges cut it as
    /// inside one tile.
    #[test]
    fn a_tangled_ring_keeps_its_area_across_a_tile_edge(
        ring in prop::collection::vec((-400i32..400, -400i32..400), 4..9),
        (dx, dy) in (-300i32..300, -300i32..300),
    ) {
        let ring: Line = ring.iter().map(|&(x, y)| (x.into(), y.into())).collect();
        let g: Geometry<f64> = geo::Polygon::new(string(&ring), vec![]).into();
        // On a tile's corner, and in the middle of one.
        let corner = moved(&g, (6.0 * EXTENT + f64::from(dx), 5.0 * EXTENT + f64::from(dy)));
        let middle = moved(&g, (6.5 * EXTENT, 5.5 * EXTENT));
        prop_assume!(!Source::of(&on_plane(&g, 4), 4).unsure);
        let whole = covered(&middle, 4);
        let cut = covered(&corner, 4);
        let long: f64 = ring.windows(2).map(|w| length(w[0], w[1])).sum::<f64>() + 800.0;
        prop_assert!((whole - cut).abs() < 2.0 * long, "{} whole, {} cut", whole, cut);
    }
}

/// The area the tiles of `g` fill between their edges, in square tile units.
fn covered(g: &Geometry<f64>, zoom: u8) -> f64 {
    let (tiles, _) = draw(&on_plane(g, zoom), zoom, &ExportOptions::default()).unwrap();
    let tile = |d: &Drawn| {
        let rings = d.rings.iter().map(|r| {
            // Clamped to the tile, a ring keeps its area inside it.
            let clamp = |v: f64| v.clamp(0.0, EXTENT);
            let mut inside: Line = Vec::new();
            for w in r.windows(2) {
                let cut = |a: f64, b: f64, at: f64| (at - a) / (b - a);
                let ((x0, y0), (x1, y1)) = (w[0], w[1]);
                let mut at: Vec<f64> = vec![0.0];
                for edge in [0.0, EXTENT] {
                    at.extend([cut(x0, x1, edge), cut(y0, y1, edge)]);
                }
                at.retain(|t| (0.0..1.0).contains(t));
                at.sort_by(f64::total_cmp);
                let place = |t: f64| (clamp(x0 + t * (x1 - x0)), clamp(y0 + t * (y1 - y0)));
                inside.extend(at.into_iter().map(place));
            }
            inside.push(inside[0]);
            area(&inside)
        });
        rings.sum::<f64>()
    };
    tiles.values().map(tile).sum()
}

/// Two points a world apart are in the tiles of the points alone, alone or in
/// collections in collections.
#[test]
fn points_far_apart_are_drawn_in_their_own_tiles() {
    let points = vec![Point::new(700.0, 300.0), Point::new(900_000.0, 700_000.0)];
    let many = Geometry::MultiPoint(points.clone().into());
    let nest = |g| Geometry::GeometryCollection(geo::GeometryCollection(vec![g]));
    let apart = Geometry::GeometryCollection(points.into_iter().map(Geometry::Point).collect());
    for g in [many.clone(), nest(nest(many)), nest(apart)] {
        let g = on_plane(&g, 8);
        let (tiles, _) = draw(&g, 8, &ExportOptions::default()).unwrap();
        assert_eq!(tiles.keys().collect::<Vec<_>>(), [&(0, 0), &(219, 170)]);
        assert!(tiles.values().all(|d| d.points.len() == 1));
    }
}

/// The scan counts a row of two small parts a world apart in the tiles of the
/// parts, not in the 37,620 of its box, from its packed bytes and from its
/// geometry.
#[test]
fn parts_far_apart_are_counted_in_their_own_tiles() {
    let ring = |x: f64, y: f64| {
        let ring = [(0.0, 0.0), (900.0, 0.0), (900.0, 900.0), (0.0, 0.0)];
        LineString::from(ring.map(|(dx, dy)| (x + dx, y + dy)).to_vec())
    };
    let rings = [ring(700.0, 300.0), ring(900_000.0, 698_000.0)];
    let lines = Geometry::MultiLineString(rings.iter().cloned().collect());
    let polygons = rings.map(|r| geo::Polygon::new(r, vec![]));
    let polygons = Geometry::MultiPolygon(polygons.into_iter().collect());
    let opts = ExportOptions::default();
    for g in [lines, polygons] {
        for g in [
            g.clone(),
            Geometry::GeometryCollection(geo::GeometryCollection(vec![g])),
        ] {
            let g = on_plane(&g, 8);
            let (tiles, counted) = draw(&g, 8, &opts).unwrap();
            assert_eq!(tiles.keys().collect::<Vec<_>>(), [&(0, 0), &(219, 170)]);
            assert_eq!(counted.len(), 2);
            let mut of_geometry = BTreeSet::new();
            let row = RowBox::of(&g, 8).unwrap();
            for_each_member_key(&row, 8, &opts, |key| {
                of_geometry.insert(key);
            });
            assert_eq!(of_geometry, counted);
            assert_eq!(member_tiles_bound(&row, 8, &opts), 2);
        }
    }
}

/// A window of an export lists the tiles of the parts in that window: a big
/// part beside a small one costs a tile's window a path down the pyramid, and
/// all the windows together about one listing.
#[test]
fn a_window_lists_its_own_tiles_of_the_parts() {
    let square = |x: f64, y: f64, side: f64| {
        let corner = |v: f64| v * EXTENT + 100.0;
        geo::Rect::new(
            (corner(x), corner(y)),
            (corner(x + side) - 200.0, corner(y + side) - 200.0),
        )
        .to_polygon()
    };
    let (zoom, opts) = (
        10,
        ExportOptions {
            tile_buffer: 0,
            ..Default::default()
        },
    );
    let parts = vec![square(100.0, 100.0, 100.0), square(900.0, 600.0, 1.0)];
    let g = on_plane(&Geometry::MultiPolygon(parts.into()), zoom);
    let row = RowBox::of(&g, zoom).unwrap();
    let mut keys: Vec<u64> = (100..200)
        .flat_map(|x| (100..200).map(move |y| tile_key(x, y, zoom)))
        .collect();
    keys.push(tile_key(900, 600, zoom));
    keys.sort_unstable();
    let diagnostics = crate::diagnostics::Diagnostics::silent();
    let drawn = |(lo, hi), wanted: Option<&[u64]>| {
        let before = PART_NODES.with(std::cell::Cell::get);
        let mut out: Vec<u64> =
            feature_tile_pieces((&g, &g), zoom, &opts, lo, hi, wanted, &diagnostics)
                .into_iter()
                .map(|(key, _)| key)
                .collect();
        out.sort_unstable();
        (out, PART_NODES.with(std::cell::Cell::get) - before)
    };
    // Four children a level, and the root.
    let path = 4 * usize::from(zoom) + 1;
    for key in [keys[0], keys[5_000], *keys.last().unwrap()] {
        for (window, wanted) in [((key, key), None), ((0, u64::MAX), Some(&[key][..]))] {
            let (out, nodes) = drawn(window, wanted);
            assert_eq!(out, [key]);
            assert!(nodes <= path, "{nodes} nodes for one tile");
        }
    }
    let (mut all, mut nodes) = (Vec::new(), 0);
    let mut windows = 0;
    for window in keys.chunks(100) {
        let (out, n) = drawn((window[0], window[window.len() - 1]), None);
        all.extend(out);
        nodes += n;
        windows += 1;
    }
    assert_eq!(all, keys);
    assert_eq!(row.parts().len(), 2);
    // Two ends a window, and four nodes tested for each one kept.
    let bound = 4 * 2 * keys.len() + windows * 2 * path;
    assert!(nodes <= bound, "{nodes} nodes, {} tiles", keys.len());
}

/// Boxes that lie on one another are not listed one by one, in a collection
/// as in a multilinestring.
#[test]
fn lines_across_one_box_are_listed_once() {
    let line = |i: i32| {
        let at = 100.0 + f64::from(i) * 37.0;
        LineString::from(vec![(at, 0.0), (at + 200.0 * EXTENT, 200.0 * EXTENT)])
    };
    let lines: Vec<_> = (0..300).map(line).collect();
    let all = Geometry::GeometryCollection(lines.iter().cloned().map(Geometry::from).collect());
    let nested = Geometry::GeometryCollection(geo::GeometryCollection(vec![all.clone()]));
    let (zoom, opts) = (10, ExportOptions::default());
    for g in [
        Geometry::MultiLineString(lines.into_iter().collect()),
        all,
        nested,
    ] {
        let row = RowBox::of(&on_plane(&g, zoom), zoom).unwrap();
        // The box: 203 tiles and the buffers' one more, by 201.
        let bound = member_tiles_bound(&row, zoom, &opts);
        assert!(bound < 42_000, "{bound} tiles");
        let before = PART_NODES.with(std::cell::Cell::get);
        for_each_member_key(&row, zoom, &opts, |_| {});
        let nodes = PART_NODES.with(std::cell::Cell::get) - before;
        assert!(nodes <= 2 * 42_000, "{nodes} nodes");
        assert!(row.parts().is_empty());
    }
}

/// Parts that fill their box are counted by it: a box a part buys nothing.
#[test]
fn parts_side_by_side_are_one_box() {
    let parts = (0..400).map(|i| {
        let (x, y) = (f64::from(i % 20) * EXTENT, f64::from(i / 20) * EXTENT);
        geo::Rect::new((x, y), (x + 4000.0, y + 4000.0)).to_polygon()
    });
    let g = on_plane(&Geometry::MultiPolygon(parts.collect()), 8);
    assert!(RowBox::of(&g, 8).unwrap().parts().is_empty());
}

/// tippecanoe drops a line that rounds to one place, and a vertex that repeats
/// the one before it (`remove_noop`).
#[test]
fn a_line_repeats_no_vertex_and_is_more_than_one() {
    let at = |points: &[Xy]| {
        let g = LineString::from(points.to_vec()).into();
        draw(&on_plane(&g, 6), 6, &ExportOptions::default())
            .unwrap()
            .0
    };
    assert!(at(&[(700.1, 300.1), (700.2, 300.2)]).is_empty());
    let tiles = at(&[
        (700.1, 300.1),
        (700.2, 300.2),
        (750.0, 300.0),
        (750.1, 300.0),
    ]);
    assert_eq!(tiles[&(0, 0)].lines, [[(700.0, 300.0), (750.0, 300.0)]]);
}
