//! The Web Mercator world grid (#870): the one owner of the projection onto
//! it, the snap, and the packed form of a geometry on it.
//!
//! **World units.** Geometry is worked on in `f64` with the world `2^32`
//! units wide, tippecanoe's world, centred on lon/lat (0, 0), `x` growing east
//! and `y` growing **north**, so a box or a ring keeps the orientation it has
//! in lon/lat. Tile corners of every zoom up to 32 are integers here.
//!
//! **Grid.** A [`Grid`] cuts the world into `2^exponent` cells per axis. A
//! cell's index counts from the north-west corner, `y` growing **south**, as
//! tile coordinates do. A position is snapped by floor and read back at its
//! cell's centre, which has three uses: a power-of-two tile unit's rounding
//! boundaries lie on cell edges, so rounding the centre equals rounding the
//! position itself; no centre ever ties; and a clip engine may move a centre
//! by just under half a cell and still leave it in its cell.
//!
//! DIVERGENCE FROM TIPPECANOE: tippecanoe rounds to its 2^32 world, then
//! rounds again to tile units (`projection.cpp`, `lonlat2tile`). Rounding
//! twice moves a vertex that lies near a half tile unit by one unit.
//!
//! **Pack.** A kind byte, then counts as varints and coordinates as zigzag
//! varints of each cell index less the one before it, across parts and rings.
//! A ring leaves out its closing vertex. Unpacking trusts nothing.

use std::f64::consts::PI;

use geo::{Coord, Geometry, HasDimensions, LineString, Polygon};

use crate::pmtiles_writer::{decode_varint, encode_varint};
use crate::tile::WEBMERC_HALF_M;
use crate::wkb_column::MAX_NESTING_DEPTH;

/// Width of the world in world units.
pub const WORLD: f64 = 4_294_967_296.0;
/// The world's east and north edge.
pub const HALF_WORLD: f64 = WORLD / 2.0;

/// Latitude is clamped here, only to keep the projection finite. Data between
/// the world's edge (85.05) and this lies outside the world square, where the
/// clip cuts it, as tippecanoe's does; clamping at 85.05 would flatten it onto
/// the edge.
pub(crate) const MAX_LAT: f64 = 89.9;

/// Mercator y of a latitude in half worlds: 1 at the world's north edge.
/// `libm`, as std's functions round differently from one C library to the next.
#[inline]
pub(crate) fn mercator_y(lat: f64) -> f64 {
    let half = lat.clamp(-MAX_LAT, MAX_LAT).to_radians() / 2.0;
    2.0 * libm::atanh(libm::tan(half)) / PI
}

/// The latitude of a Mercator y in half worlds: [`mercator_y`]'s inverse.
#[inline]
pub(crate) fn mercator_lat(y: f64) -> f64 {
    libm::atan(libm::sinh(PI * y)).to_degrees()
}

/// A lon/lat position in world units.
#[inline]
pub fn from_lnglat(lng: f64, lat: f64) -> Coord<f64> {
    Coord {
        x: lng / 360.0 * WORLD,
        y: mercator_y(lat) * HALF_WORLD,
    }
}

/// An EPSG:3857 position in world units. `y` has no limit but the grid's, 8
/// worlds or more, as `x` has: a pole that a writer put 6 worlds out keeps its
/// place, and the edges to it their slope.
#[inline]
pub fn from_metres(x: f64, y: f64) -> Coord<f64> {
    Coord {
        x: x / WEBMERC_HALF_M * HALF_WORLD,
        y: y / WEBMERC_HALF_M * HALF_WORLD,
    }
}

/// A lon/lat position in EPSG:3857 metres.
#[inline]
pub fn lnglat_to_metres(lng: f64, lat: f64) -> (f64, f64) {
    (
        lng / 180.0 * WEBMERC_HALF_M,
        mercator_y(lat) * WEBMERC_HALF_M,
    )
}

/// A position in world units as lon/lat.
#[inline]
pub fn to_lnglat(c: Coord<f64>) -> (f64, f64) {
    corner_to_lnglat(c.x + HALF_WORLD, HALF_WORLD - c.y)
}

/// [`to_lnglat`] of a position counted from the world's north-west corner,
/// `y` growing south: tippecanoe's `tile2lonlat`.
#[inline]
pub(crate) fn corner_to_lnglat(x: f64, y: f64) -> (f64, f64) {
    (
        x / WORLD * 360.0 - 180.0,
        mercator_lat(1.0 - y / HALF_WORLD),
    )
}

/// The finest grid: 16 worlds of its cells still have exact centres in `f64`.
const MAX_EXPONENT: u8 = 48;
/// The coarsest: tippecanoe's world.
const MIN_EXPONENT: u8 = 32;
/// Farthest cell from the world's centre, on every grid.
const CELL_LIMIT: i64 = 1 << 51;

/// A grid of `2^exponent` cells per world axis.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Grid {
    exponent: u8,
}

impl Grid {
    /// The grid for tiles down to `zoom` at `extent` units a tile: two cells
    /// or more per tile unit, so every unit's rounding boundary is a cell
    /// edge. `zoom` is the last zoom *planned*, whatever part of the pyramid
    /// this run writes, so that a shard snaps as the whole build does.
    pub fn for_tiles(zoom: u8, extent: u32) -> Self {
        let units = u64::from(extent.max(1)).next_power_of_two();
        let unit = u32::from(zoom) + units.ilog2() + 1;
        let max = u32::from(MAX_EXPONENT);
        Self {
            exponent: unit.clamp(u32::from(MIN_EXPONENT), max) as u8,
        }
    }

    /// The grid a file names. `None` outside what [`Self::for_tiles`] gives.
    pub fn from_exponent(exponent: u8) -> Option<Self> {
        (MIN_EXPONENT..=MAX_EXPONENT)
            .contains(&exponent)
            .then_some(Self { exponent })
    }

    /// `log2` of the cells per world axis.
    pub fn exponent(self) -> u8 {
        self.exponent
    }

    /// Cells per world unit: a power of two, so scaling by it is exact.
    #[inline]
    fn scale(self) -> f64 {
        (1u64 << (self.exponent - MIN_EXPONENT)) as f64
    }

    /// Index of the world's centre on both axes.
    #[inline]
    fn half(self) -> i64 {
        1 << (self.exponent - 1)
    }

    /// The cell holding a position. The world's east and south edges belong
    /// to its last cells, so a feature that ends on the date line does not
    /// cross it. Total: a position past [`CELL_LIMIT`] goes to the limit, a
    /// NaN to the world's centre.
    #[inline]
    pub fn cell(self, c: Coord<f64>) -> (i64, i64) {
        (self.index(c.x), self.index(-c.y))
    }

    /// Whether a cell index is one [`Self::cell`] gives.
    #[inline(always)]
    fn holds(self, i: i64) -> bool {
        (self.half() - CELL_LIMIT..=self.half() + CELL_LIMIT).contains(&i)
    }

    /// Runs for every vertex decoded and packed. The cast saturates.
    #[inline(always)]
    fn index(self, v: f64) -> i64 {
        let edge = i64::from(v == HALF_WORLD);
        ((v * self.scale()).floor() as i64).clamp(-CELL_LIMIT, CELL_LIMIT) + self.half() - edge
    }

    /// Half a cell, in world units: how far a snap moves a position at most.
    pub fn half_cell(self) -> f64 {
        0.5 / self.scale()
    }

    /// The centre of a cell, in world units: exact.
    #[inline]
    pub fn centre(self, (x, y): (i64, i64)) -> Coord<f64> {
        let at = |i: i64| ((i - self.half()) as f64 + 0.5) / self.scale();
        Coord {
            x: at(x),
            y: -at(y),
        }
    }

    /// A position moved to its cell's centre.
    #[inline]
    pub fn snap(self, c: Coord<f64>) -> Coord<f64> {
        self.centre(self.cell(c))
    }

    /// Append `g`, in world units, to `buf`. Any geometry that is already on
    /// cell centres comes back from [`Self::unpack`] bit for bit, except a
    /// ring of one vertex, which comes back closed by itself, and the members
    /// and interiors with no vertex, which are left out.
    pub fn pack(self, buf: &mut Vec<u8>, g: &Geometry<f64>) {
        self.pack_from(buf, g, |c| c);
    }

    /// [`Self::pack`] of `g` with each position moved by `to_world`, which
    /// keeps the order on each axis. The cells spanned, as [`Self::span`]
    /// gives them; `None` when `g` has no vertex.
    pub(crate) fn pack_from(
        self,
        buf: &mut Vec<u8>,
        g: &Geometry<f64>,
        to_world: impl Fn(Coord<f64>) -> Coord<f64>,
    ) -> Option<[i64; 4]> {
        let mut p = Packer {
            grid: self,
            buf,
            at: (0, 0),
            to_world,
            span: [i64::MAX, i64::MAX, i64::MIN, i64::MIN],
        };
        p.geometry(g);
        (p.span[0] <= p.span[2]).then_some(p.span)
    }

    /// The geometry `bytes` holds, whole.
    ///
    /// # Errors
    ///
    /// Any [`GridError`], including bytes left over.
    pub fn unpack(self, bytes: &[u8]) -> Result<Geometry<f64>, GridError> {
        let mut u = Unpacker {
            grid: self,
            rest: bytes,
            at: (0, 0),
        };
        let g = u.geometry(0)?;
        if u.rest.is_empty() {
            Ok(g)
        } else {
            Err(GridError::TrailingBytes(u.rest.len()))
        }
    }

    /// The cells the vertices of the geometry `bytes` holds span, `[xmin,
    /// ymin, xmax, ymax]` inclusive; `None` when it has none. It builds
    /// nothing, and fails if [`Self::unpack`] does. Of two faults in one line
    /// it may name the other.
    ///
    /// # Errors
    ///
    /// As [`Self::unpack`].
    pub fn span(self, bytes: &[u8]) -> Result<Option<[i64; 4]>, GridError> {
        self.walk(bytes).map(|(span, _)| span)
    }

    /// [`Self::span`], and whether a vertex repeats the one before it in its
    /// line or ring, or a ring's last its first.
    ///
    /// # Errors
    ///
    /// As [`Self::unpack`].
    pub fn walk(self, bytes: &[u8]) -> Result<(Option<[i64; 4]>, bool), GridError> {
        let mut u = Unpacker {
            grid: self,
            rest: bytes,
            at: (0, 0),
        };
        let mut walked = (None, false);
        u.walk(0, &mut walked)?;
        if u.rest.is_empty() {
            Ok(walked)
        } else {
            Err(GridError::TrailingBytes(u.rest.len()))
        }
    }
}

impl Grid {
    /// The cells each part of a multi-geometry and each member of a collection
    /// spans, nested ones too, as [`Self::span`] has it for one geometry. A
    /// geometry of another kind is its one member.
    ///
    /// # Errors
    ///
    /// As [`Self::unpack`].
    pub(crate) fn member_spans(self, bytes: &[u8]) -> Result<Vec<[i64; 4]>, GridError> {
        let mut u = Unpacker {
            grid: self,
            rest: bytes,
            at: (0, 0),
        };
        let mut spans = Vec::new();
        u.member_spans(0, &mut spans)?;
        Ok(spans)
    }
}

/// Whether [`Grid::pack`] wrote `bytes` for a point or multipoint.
pub(crate) fn is_packed_point(bytes: &[u8]) -> bool {
    matches!(bytes.first(), Some(0 | 4))
}

/// Why bytes are no packed geometry.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum GridError {
    /// The bytes end inside a value, or a varint does not fit 64 bits.
    #[error("packed geometry is cut short or holds an invalid varint")]
    Varint,
    /// An unknown geometry kind.
    #[error("packed geometry has unknown kind {0}")]
    Kind(u8),
    /// A count of vertices the bytes left cannot hold, or a polygon with no
    /// exterior.
    #[error("packed geometry has an impossible count {0}")]
    Count(u64),
    /// A coordinate off the grid.
    #[error("packed geometry has a coordinate off the grid")]
    OutOfRange,
    /// Collections nested past the reader's own cap.
    #[error("packed geometry nests collections too deep")]
    TooDeep,
    /// Bytes after the geometry.
    #[error("packed geometry has {0} trailing bytes")]
    TrailingBytes(usize),
}

struct Packer<'a, F> {
    grid: Grid,
    buf: &'a mut Vec<u8>,
    at: (i64, i64),
    to_world: F,
    /// `[xmin, ymin, xmax, ymax]` of the cells packed.
    span: [i64; 4],
}

impl<F: Fn(Coord<f64>) -> Coord<f64>> Packer<'_, F> {
    fn count(&mut self, n: usize) {
        encode_varint(n as u64, self.buf);
    }

    fn coords<'c>(&mut self, coords: impl IntoIterator<Item = &'c Coord<f64>>) {
        let zigzag = |d: i64| ((d << 1) ^ (d >> 63)) as u64;
        for c in coords {
            let (x, y) = self.grid.cell((self.to_world)(*c));
            let [x0, y0, x1, y1] = self.span;
            self.span = [x0.min(x), y0.min(y), x1.max(x), y1.max(y)];
            encode_varint(zigzag(x - self.at.0), self.buf);
            encode_varint(zigzag(y - self.at.1), self.buf);
            self.at = (x, y);
        }
    }

    fn line(&mut self, l: &LineString<f64>) {
        self.count(l.0.len());
        self.coords(&l.0);
    }

    fn polygon(&mut self, p: &Polygon<f64>) {
        self.count(1 + p.interiors().len());
        for r in std::iter::once(p.exterior()).chain(p.interiors()) {
            // `geo` closes every ring, so the last vertex repeats the first.
            let open = &r.0[..r.0.len() - usize::from(r.0.len() > 1)];
            self.count(open.len());
            self.coords(open);
        }
    }

    fn geometry(&mut self, g: &Geometry<f64>) {
        match g {
            Geometry::Point(p) => {
                self.buf.push(0);
                self.coords([&p.0]);
            }
            Geometry::Line(l) => {
                self.buf.push(1);
                self.coords([&l.start, &l.end]);
            }
            Geometry::LineString(l) => {
                self.buf.push(2);
                self.line(l);
            }
            Geometry::Polygon(p) => {
                self.buf.push(3);
                self.polygon(p);
            }
            Geometry::MultiPoint(m) => {
                self.buf.push(4);
                self.count(m.0.len());
                self.coords(m.0.iter().map(|p| &p.0));
            }
            Geometry::MultiLineString(m) => {
                self.buf.push(5);
                self.count(m.0.len());
                m.0.iter().for_each(|l| self.line(l));
            }
            Geometry::MultiPolygon(m) => {
                self.buf.push(6);
                self.count(m.0.len());
                m.0.iter().for_each(|p| self.polygon(p));
            }
            Geometry::GeometryCollection(m) => {
                self.buf.push(7);
                self.count(m.0.len());
                m.0.iter().for_each(|g| self.geometry(g));
            }
            Geometry::Rect(r) => {
                self.buf.push(8);
                self.coords([&r.min(), &r.max()]);
            }
            Geometry::Triangle(t) => {
                self.buf.push(9);
                self.coords([&t.v1(), &t.v2(), &t.v3()]);
            }
        }
    }
}

struct Unpacker<'a> {
    grid: Grid,
    rest: &'a [u8],
    at: (i64, i64),
}

impl Unpacker<'_> {
    /// PERF: a step of a small geometry takes one to three bytes.
    #[inline(always)]
    fn varint(&mut self) -> Result<u64, GridError> {
        match *self.rest {
            [a, ref rest @ ..] if a < 0x80 => {
                self.rest = rest;
                return Ok(u64::from(a));
            }
            [a, b, ref rest @ ..] if b < 0x80 => {
                self.rest = rest;
                return Ok(u64::from(a & 0x7f) | u64::from(b) << 7);
            }
            [a, b, c, ref rest @ ..] if c < 0x80 => {
                self.rest = rest;
                return Ok(u64::from(a & 0x7f) | u64::from(b & 0x7f) << 7 | u64::from(c) << 14);
            }
            _ => {}
        }
        let (v, n) = decode_varint(self.rest).ok_or(GridError::Varint)?;
        self.rest = &self.rest[n..];
        Ok(v)
    }

    /// The next cell index on one axis, `at` being the last.
    #[inline(always)]
    fn step(&mut self, at: i64) -> Result<i64, GridError> {
        at.checked_add(self.delta()?)
            .filter(|&i| self.grid.holds(i))
            .ok_or(GridError::OutOfRange)
    }

    /// A zigzag varint.
    #[inline(always)]
    fn delta(&mut self) -> Result<i64, GridError> {
        let z = self.varint()?;
        Ok((z >> 1) as i64 ^ -((z & 1) as i64))
    }

    #[inline(always)]
    fn coord(&mut self) -> Result<Coord<f64>, GridError> {
        self.next()?;
        Ok(self.grid.centre(self.at))
    }

    #[inline(always)]
    fn next(&mut self) -> Result<(), GridError> {
        self.at = (self.step(self.at.0)?, self.step(self.at.1)?);
        Ok(())
    }

    /// A count of vertices. One takes two bytes or more, so the count is
    /// checked against the bytes left before it sizes anything.
    fn vertices(&mut self) -> Result<u64, GridError> {
        let n = self.varint()?;
        if n > self.rest.len() as u64 / 2 {
            return Err(GridError::Count(n));
        }
        Ok(n)
    }

    /// [`Grid::walk`] of the next geometry, added to `walked`.
    fn walk(
        &mut self,
        depth: usize,
        walked: &mut (Option<[i64; 4]>, bool),
    ) -> Result<(), GridError> {
        let (&kind, rest) = self.rest.split_first().ok_or(GridError::Varint)?;
        self.rest = rest;
        self.walk_as(kind, depth, walked)
    }

    /// [`Self::walk`] past the byte that names the `kind`.
    fn walk_as(
        &mut self,
        kind: u8,
        depth: usize,
        walked: &mut (Option<[i64; 4]>, bool),
    ) -> Result<(), GridError> {
        let mut run = |u: &mut Self, n: u64, ring: bool| {
            if n == 0 {
                return Ok(());
            }
            u.next()?;
            let first = u.at;
            let (mut x, mut y) = first;
            let [mut x0, mut y0, mut x1, mut y1] = walked.0.unwrap_or([x, y, x, y]);
            (x0, y0, x1, y1) = (x0.min(x), y0.min(y), x1.max(x), y1.max(y));
            // PERF: the box says whether a vertex was off the grid, so the
            // steps need no check: a sum that saturates is off it.
            for _ in 1..n {
                let (dx, dy) = (u.delta()?, u.delta()?);
                (x, y) = (x.saturating_add(dx), y.saturating_add(dy));
                walked.1 |= (dx | dy) == 0;
                (x0, y0, x1, y1) = (x0.min(x), y0.min(y), x1.max(x), y1.max(y));
            }
            if [x0, y0, x1, y1].iter().any(|&i| !u.grid.holds(i)) {
                return Err(GridError::OutOfRange);
            }
            u.at = (x, y);
            walked.0 = Some([x0, y0, x1, y1]);
            walked.1 |= ring && n > 1 && u.at == first;
            Ok(())
        };
        let mut lines = |u: &mut Self, n: u64, ring: bool| {
            (0..n).try_for_each(|_| {
                let n = u.vertices()?;
                run(u, n, ring)
            })
        };
        let rings = |u: &mut Self| match u.varint()? {
            0 => Err(GridError::Count(0)),
            n => Ok(n),
        };
        match kind {
            0 => run(self, 1, false),
            1 | 8 => run(self, 2, false),
            2 | 4 => lines(self, 1, false),
            3 => {
                let n = rings(self)?;
                lines(self, n, true)
            }
            5 => {
                let n = self.varint()?;
                lines(self, n, false)
            }
            6 => (0..self.varint()?).try_for_each(|_| {
                let n = rings(self)?;
                lines(self, n, true)
            }),
            7 if depth > MAX_NESTING_DEPTH => Err(GridError::TooDeep),
            7 => (0..self.varint()?).try_for_each(|_| self.walk(depth + 1, walked)),
            9 => run(self, 3, false),
            k => Err(GridError::Kind(k)),
        }
    }

    /// [`Grid::member_spans`] of the next geometry.
    fn member_spans(&mut self, depth: usize, out: &mut Vec<[i64; 4]>) -> Result<(), GridError> {
        match self.rest.split_first() {
            Some((4, rest)) => {
                self.rest = rest;
                for _ in 0..self.vertices()? {
                    self.next()?;
                    let (x, y) = self.at;
                    out.push([x, y, x, y]);
                }
                Ok(())
            }
            // A part is packed as a line or a polygon is, without its kind.
            Some((&kind @ (5 | 6), rest)) => {
                self.rest = rest;
                for _ in 0..self.varint()? {
                    let mut walked = (None, false);
                    self.walk_as(kind - 3, depth, &mut walked)?;
                    out.extend(walked.0);
                }
                Ok(())
            }
            Some((7, _)) if depth > MAX_NESTING_DEPTH => Err(GridError::TooDeep),
            Some((7, rest)) => {
                self.rest = rest;
                (0..self.varint()?).try_for_each(|_| self.member_spans(depth + 1, out))
            }
            _ => {
                let mut walked = (None, false);
                self.walk(depth, &mut walked)?;
                out.extend(walked.0);
                Ok(())
            }
        }
    }

    /// Vertices, `closed` by the first one if they are a ring.
    fn coords(&mut self, closed: bool) -> Result<Vec<Coord<f64>>, GridError> {
        let n = self.vertices()?;
        let mut out = Vec::with_capacity(n as usize + usize::from(closed));
        for _ in 0..n {
            out.push(self.coord()?);
        }
        if closed {
            out.extend(out.first().copied());
        }
        Ok(out)
    }

    /// The members of `n` read by `one` that have a vertex. The vector grows
    /// as they are read, so a false count reserves nothing, and an empty
    /// member, a byte or two here and up to 56 built, costs nothing.
    fn many<T: HasDimensions>(
        &mut self,
        n: u64,
        mut one: impl FnMut(&mut Self) -> Result<T, GridError>,
    ) -> Result<Vec<T>, GridError> {
        let mut members = Vec::new();
        for _ in 0..n {
            let member = one(self)?;
            if member.is_empty() {
                continue;
            }
            // Doubled from one, as a vector starts at four: 224 bytes for each
            // of the two-byte collections of one that a crafted file nests.
            if members.len() == members.capacity() {
                members.reserve_exact(members.len().max(1));
            }
            members.push(member);
        }
        Ok(members)
    }

    fn polygon(&mut self) -> Result<Polygon<f64>, GridError> {
        let rings = self.varint()?;
        if rings == 0 {
            return Err(GridError::Count(0));
        }
        let exterior = LineString(self.coords(true)?);
        let interiors = self.many(rings - 1, |u| u.coords(true).map(LineString))?;
        Ok(Polygon::new(exterior, interiors))
    }

    fn geometry(&mut self, depth: usize) -> Result<Geometry<f64>, GridError> {
        let (&kind, rest) = self.rest.split_first().ok_or(GridError::Varint)?;
        self.rest = rest;
        Ok(match kind {
            0 => Geometry::Point(self.coord()?.into()),
            1 => Geometry::Line(geo::Line::new(self.coord()?, self.coord()?)),
            2 => Geometry::LineString(LineString(self.coords(false)?)),
            3 => Geometry::Polygon(self.polygon()?),
            4 => Geometry::MultiPoint(self.coords(false)?.into_iter().map(geo::Point).collect()),
            5 => {
                let n = self.varint()?;
                let lines = self.many(n, |u| u.coords(false).map(LineString))?;
                Geometry::MultiLineString(geo::MultiLineString(lines))
            }
            6 => {
                let n = self.varint()?;
                Geometry::MultiPolygon(geo::MultiPolygon(self.many(n, Self::polygon)?))
            }
            7 => {
                // One more than the reader takes: the export wraps a date-line
                // feature's two copies in a collection of their own.
                if depth > MAX_NESTING_DEPTH {
                    return Err(GridError::TooDeep);
                }
                let n = self.varint()?;
                let members = self.many(n, |u| u.geometry(depth + 1))?;
                Geometry::GeometryCollection(geo::GeometryCollection(members))
            }
            8 => Geometry::Rect(geo::Rect::new(self.coord()?, self.coord()?)),
            9 => Geometry::Triangle(geo::Triangle::new(
                self.coord()?,
                self.coord()?,
                self.coord()?,
            )),
            k => return Err(GridError::Kind(k)),
        })
    }
}

/// Fuzz hook: `bytes` as a packed geometry, the first byte picking the grid.
/// What unpacks must pack and unpack to itself.
///
/// # Errors
///
/// Any [`GridError`].
#[cfg(feature = "fuzzing")]
#[doc(hidden)]
pub fn fuzz_unpack(bytes: &[u8]) -> Result<(), GridError> {
    let (&e, bytes) = bytes.split_first().ok_or(GridError::Varint)?;
    let grid = Grid::for_tiles(e % 32, 4096);
    let g = grid.unpack(bytes);
    assert_eq!(grid.span(bytes).is_err(), g.is_err());
    let g = g?;
    let mut again = Vec::new();
    grid.pack(&mut again, &g);
    assert_eq!(grid.unpack(&again).as_ref(), Ok(&g));
    Ok(())
}

#[cfg(test)]
mod tests {
    use geo::{coord, line_string, point, polygon, CoordsIter, GeometryCollection, MapCoords};
    use proptest::prelude::*;

    use super::*;
    use crate::{mvt::TileProjector, tile::TileBounds};

    #[test]
    fn a_ring_of_one_vertex_keeps_it() {
        let grid = Grid::for_tiles(14, 4096);
        let at = grid.snap(from_lnglat(1.0, 2.0));
        let one = Polygon::new(LineString(vec![at]), vec![]);
        assert_eq!(one.exterior().0.len(), 1);
        let mut buf = Vec::new();
        grid.pack(&mut buf, &one.into());
        let Ok(Geometry::Polygon(back)) = grid.unpack(&buf) else {
            panic!("no polygon");
        };
        assert_eq!(back.exterior().0, [at, at]);
    }

    fn round_trip(grid: Grid, g: &Geometry<f64>) -> Geometry<f64> {
        let mut buf = Vec::new();
        grid.pack(&mut buf, g);
        for cut in 0..buf.len() {
            assert!(grid.unpack(&buf[..cut]).is_err(), "cut at {cut}");
        }
        buf.push(0);
        assert_eq!(grid.unpack(&buf), Err(GridError::TrailingBytes(1)));
        buf.pop();
        grid.unpack(&buf).unwrap()
    }

    /// Positions the export meets: date-line copies a world to either side,
    /// both poles, and the world's own corners.
    fn position() -> impl Strategy<Value = Coord<f64>> {
        let lng = prop_oneof![
            8 => -540.0..540.0f64,
            1 => prop::sample::select(vec![-540.0, -180.0, 0.0, 180.0, 540.0]),
        ];
        let lat = prop_oneof![
            8 => -90.0..=90.0f64,
            1 => prop::sample::select(vec![-90.0, -89.9, 0.0, crate::tile::MAX_LATITUDE, 90.0]),
        ];
        (lng, lat).prop_map(|(x, y)| from_lnglat(x, y))
    }

    fn grid() -> impl Strategy<Value = Grid> {
        (0..=30u8, 9..=16u32).prop_map(|(z, e)| Grid::for_tiles(z, 1 << e))
    }

    fn leaf() -> impl Strategy<Value = Geometry<f64>> {
        let coords = |n| prop::collection::vec(position(), n);
        // Closed by `geo`, so no ring has one vertex, which comes back twice.
        let ring = || coords(0..6).prop_filter("one vertex", |c| c.len() != 1);
        let poly = move || {
            (ring(), prop::collection::vec(ring(), 0..3)).prop_map(|(e, i)| {
                Polygon::new(LineString(e), i.into_iter().map(LineString).collect())
            })
        };
        let line = move || coords(0..6).prop_map(LineString);
        prop_oneof![
            position().prop_map(|c| Geometry::Point(c.into())),
            (position(), position()).prop_map(|(a, b)| Geometry::Line(geo::Line::new(a, b))),
            line().prop_map(Geometry::LineString),
            poly().prop_map(Geometry::Polygon),
            coords(0..6).prop_map(|c| Geometry::MultiPoint(c.into_iter().collect())),
            prop::collection::vec(line(), 0..4)
                .prop_map(|l| Geometry::MultiLineString(geo::MultiLineString(l))),
            prop::collection::vec(poly(), 0..4)
                .prop_map(|p| Geometry::MultiPolygon(geo::MultiPolygon(p))),
            (position(), position()).prop_map(|(a, b)| Geometry::Rect(geo::Rect::new(a, b))),
            (position(), position(), position())
                .prop_map(|(a, b, c)| Geometry::Triangle(geo::Triangle::new(a, b, c))),
        ]
    }

    fn without_empties(g: &Geometry<f64>) -> Geometry<f64> {
        let full = |l: &&LineString<f64>| !l.0.is_empty();
        let polygon = |p: &Polygon<f64>| {
            let holes = p.interiors().iter().filter(full).cloned().collect();
            Polygon::new(p.exterior().clone(), holes)
        };
        match g {
            Geometry::Polygon(p) => polygon(p).into(),
            Geometry::MultiLineString(m) => Geometry::MultiLineString(geo::MultiLineString(
                m.iter().filter(full).cloned().collect(),
            )),
            Geometry::MultiPolygon(m) => {
                let some = m.iter().filter(|p| !p.is_empty()).map(polygon);
                Geometry::MultiPolygon(some.collect())
            }
            Geometry::GeometryCollection(m) => {
                let some = m.iter().map(without_empties).filter(|g| !g.is_empty());
                Geometry::GeometryCollection(some.collect())
            }
            g => g.clone(),
        }
    }

    fn geometry() -> impl Strategy<Value = Geometry<f64>> {
        leaf().prop_recursive(3, 12, 4, |g| {
            prop::collection::vec(g, 0..4)
                .prop_map(|v| Geometry::GeometryCollection(GeometryCollection(v)))
        })
    }

    proptest! {
        /// Every kind of geometry comes back snapped, and only snapped, but
        /// for its members with no vertex.
        #[test]
        fn a_packed_geometry_comes_back_snapped(grid in grid(), g in geometry()) {
            let snapped = g.map_coords(|c| grid.snap(c));
            prop_assert_eq!(round_trip(grid, &g), without_empties(&snapped));
            let span = snapped.coords_iter().map(|c| grid.cell(c)).fold(None, |s, (x, y)| {
                let [x0, y0, x1, y1] = s.unwrap_or([x, y, x, y]);
                Some([x0.min(x), y0.min(y), x1.max(x), y1.max(y)])
            });
            let mut bytes = Vec::new();
            grid.pack(&mut bytes, &g);
            prop_assert_eq!(grid.span(&bytes), Ok(span));
        }

        /// A centre is inside its own cell, up to just under half a cell away:
        /// a world out, the finest cells are 16 steps of an `f64` wide, so an
        /// offset over 7.5 of them rounds to the edge.
        #[test]
        fn a_snapped_position_stays_in_its_cell(
            grid in grid(), c in position(), dx in -0.46..0.46f64, dy in -0.46..0.46f64,
        ) {
            let s = grid.snap(c);
            prop_assert_eq!(grid.cell(s), grid.cell(c));
            prop_assert_eq!(grid.snap(s), s);
            let moved = coord! { x: s.x + dx / grid.scale(), y: s.y + dy / grid.scale() };
            prop_assert_eq!(grid.cell(moved), grid.cell(c));
        }

        /// Snap, then round to tile units: the same unit as rounding once, at
        /// every zoom of the pyramid the grid was cut for, and in each tile
        /// that may hold the position in its buffer.
        #[test]
        fn a_snap_never_changes_the_tile_unit(
            zoom in 0..=30u8, up in 0..=30u8, bits in 9..=12u32, c in position(),
            quarters in prop::option::of((-9..=9i32, -9..=9i32)),
        ) {
            let grid = Grid::for_tiles(zoom, 1 << bits);
            let width = WORLD / 2f64.powi(i32::from(zoom.saturating_sub(up)));
            let unit = width / f64::from(1u32 << bits);
            // The tile corner by `c`, and maybe a position on quarter units by it.
            let near = |v: f64| (v / width).round() * width;
            let corner = coord! { x: near(c.x), y: near(c.y) };
            let c = quarters.map_or(c, |(x, y)| {
                corner + coord! { x: f64::from(x), y: f64::from(y) } * (unit / 4.0)
            });
            let units = |west: f64, south: f64, c: Coord<f64>| {
                let tile = TileBounds::new(west, south, west + width, south + width);
                TileProjector::new(&tile, 1 << bits).round(c.x, c.y)
            };
            let (east, south) = units(corner.x, corner.y - width, c);
            for (dx, dy) in [(0, 0), (1, 0), (0, 1), (1, 1)] {
                let west = corner.x - f64::from(dx) * width;
                let bottom = corner.y - f64::from(1 - dy) * width;
                let got = units(west, bottom, c);
                prop_assert_eq!(units(west, bottom, grid.snap(c)), got);
                // The tiles that share the corner draw the position in one place.
                prop_assert_eq!(got, (east + (dx << bits), south + (dy << bits)));
            }
        }

        /// Data that reached the export as metres lands where the same data
        /// in lon/lat does, to a thousandth of a world unit (9 micrometres).
        #[test]
        fn metres_and_lnglat_agree(lng in -540.0..540.0f64, lat in -90.0..=90.0f64) {
            let a = from_lnglat(lng, lat);
            let (x, y) = lnglat_to_metres(lng, lat);
            let b = from_metres(x, y);
            prop_assert!((a.x - b.x).abs() < 1e-3 && (a.y - b.y).abs() < 1e-3, "{:?} {:?}", a, b);
            let (lng2, lat2) = to_lnglat(a);
            prop_assert!((lng - lng2).abs() < 1e-9);
            prop_assert!((lat.clamp(-MAX_LAT, MAX_LAT) - lat2).abs() < 1e-9);
        }

        /// Metres keep straight lines straight: no vertex the grid holds is
        /// moved on one axis alone.
        #[test]
        fn metres_scale_alike_on_both_axes(x in -3e8..3e8f64, y in -3e8..3e8f64) {
            let (a, b) = (from_metres(x, y), from_metres(y, x));
            prop_assert_eq!((a.x, a.y), (b.y, b.x));
            let grid = Grid::for_tiles(30, 1 << 20);
            let s = grid.snap(a);
            prop_assert!((s.x - a.x).abs() <= 1e-5 && (s.y - a.y).abs() <= 1e-5, "{:?} {:?}", s, a);
        }

        /// The short varints read by hand are the ones [`decode_varint`] reads.
        #[test]
        fn a_varint_reads_as_an_archives_does(
            bytes in prop::collection::vec(prop_oneof![any::<u8>(), 0x7e..0x82u8], 0..12),
        ) {
            let mut u = Unpacker { grid: Grid::for_tiles(14, 4096), rest: &bytes, at: (0, 0) };
            let want = decode_varint(&bytes);
            prop_assert_eq!(u.varint().ok(), want.map(|(v, _)| v));
            prop_assert_eq!(u.rest.len(), bytes.len() - want.map_or(0, |(_, n)| n));
        }

        /// Any bytes give an error or a geometry, and never a panic.
        #[test]
        fn hostile_bytes_do_not_panic(
            grid in grid(), kind in 0..12u8, rest in prop::collection::vec(any::<u8>(), 0..64),
        ) {
            let mut bytes = vec![kind];
            bytes.extend(rest);
            if let Ok(g) = grid.unpack(&bytes) {
                let mut again = Vec::new();
                grid.pack(&mut again, &g);
                prop_assert_eq!(grid.unpack(&again), Ok(g));
            }
        }
    }

    #[test]
    fn the_grid_is_two_cells_a_tile_unit_and_no_coarser_than_tippecanoes() {
        for (zoom, extent, exponent) in [
            (0, 4096, 32),
            (19, 4096, 32),
            (20, 4096, 33),
            (30, 4096, 43),
            (19, 8192, 33),
            (19, 5000, 33),
            (30, u32::MAX, 48),
            (0, 0, 32),
        ] {
            let grid = Grid::for_tiles(zoom, extent);
            assert_eq!(grid.exponent(), exponent, "z{zoom} at {extent}");
            assert_eq!(Grid::from_exponent(exponent), Some(grid));
        }
        assert_eq!(Grid::from_exponent(31), None);
        assert_eq!(Grid::from_exponent(49), None);
    }

    /// The same bits on every platform (#870): std's `asinh` calls the C
    /// library, whose last bit differs between glibc 2.39 and 2.43.
    #[test]
    fn the_projection_is_pinned_to_the_bit() {
        for (lat, y, back) in [
            (0.0, 0x0000_0000_0000_0000, 0x0000_0000_0000_0000),
            (1e-7, 0x3e03_16b7_e580_7ca5, 0x3e7a_d7f2_9abc_af48),
            (2.0, 0x3f86_c29b_0890_a463, 0x4000_0000_0000_0000),
            (33.3, 0x3fc9_2359_7dfb_6744, 0x4040_a666_6666_6666),
            (47.0105, 0x3fd2_fc09_6012_6771, 0x4047_8158_1062_4dd3),
            (51.4778, 0x3fd5_6b79_f258_4559, 0x4049_bd28_8ce7_03b0),
            (66.51326, 0x3fdf_ffff_f95e_1976, 0x4050_a0d9_4078_9614),
            (85.0511287798, 0x3fef_ffff_ffff_f10e, 0x4055_4345_b1a5_4806),
            (89.95, 0x4001_eff2_8448_ec16, 0x4056_7999_9999_999a),
        ] {
            let got = mercator_y(lat);
            assert_eq!(got.to_bits(), y, "{lat}: {:#x}", got.to_bits());
            assert_eq!(mercator_y(-lat).to_bits(), (-got).to_bits());
            let got = mercator_lat(got);
            assert_eq!(got.to_bits(), back, "{lat}: {:#x}", got.to_bits());
        }
    }

    /// Index 0 is the north-west corner; the far edge is in the last cell,
    /// and what lies past it keeps its own.
    #[test]
    fn cells_count_from_the_north_west_corner() {
        let grid = Grid::for_tiles(14, 4096);
        let n = 1i64 << 32;
        assert_eq!(grid.cell(from_lnglat(-180.0, 0.0)), (0, n / 2));
        assert_eq!(grid.cell(from_lnglat(180.0, 0.0)), (n - 1, n / 2));
        assert_eq!(
            grid.cell(coord! { x: HALF_WORLD + 0.1, y: -HALF_WORLD }),
            (n, n - 1)
        );
        assert_eq!(grid.cell(from_lnglat(360.0, 0.0)).0, n + n / 2);
        let north = grid.cell(from_lnglat(0.0, 90.0)).1;
        let south = grid.cell(from_lnglat(0.0, -90.0)).1;
        assert!(north < -n / 2 && south > n + n / 2, "{north} {south}");
        assert_eq!(grid.centre((0, 0)).y, HALF_WORLD - 0.5);
    }

    #[test]
    fn a_position_that_is_no_number_or_too_far_still_has_a_cell() {
        let grid = Grid::for_tiles(30, 4096);
        let far = grid.half() + CELL_LIMIT;
        for (c, cell) in [
            (
                coord! { x: f64::NAN, y: f64::INFINITY },
                (grid.half(), grid.half() - CELL_LIMIT),
            ),
            (coord! { x: 1e300, y: -1e300 }, (far, far)),
        ] {
            assert_eq!(grid.cell(c), cell);
            round_trip(grid, &Geometry::Point(c.into()));
        }
    }

    /// A part without a vertex takes a byte or two packed and up to 56 built,
    /// and draws nothing.
    #[test]
    fn parts_without_a_vertex_are_left_out() {
        let grid = Grid::for_tiles(14, 4096);
        let n = 100_000;
        let many = |head: &[u8], part: &[u8]| {
            let mut b = head.to_vec();
            encode_varint(n + 1, &mut b);
            (0..n).for_each(|_| b.extend(part));
            b
        };
        // An exterior of three vertices, then the empty interiors.
        let mut holes = many(&[3], &[]);
        holes.extend([3, 2, 2, 4, 0, 0, 0xc6, 1]);
        holes.resize(holes.len() + n as usize, 0);
        let Ok(Geometry::Polygon(p)) = grid.unpack(&holes) else {
            panic!("no polygon");
        };
        assert!(p.interiors().is_empty(), "{}", p.interiors().len());
        assert_eq!(p.exterior().0.len(), 4);

        let one = |mut b: Vec<u8>, last: &[u8]| {
            b.extend(last);
            grid.span(&b).unwrap().expect("a vertex");
            grid.unpack(&b).unwrap()
        };
        let Geometry::MultiLineString(m) = one(many(&[5], &[0]), &[1, 0, 0]) else {
            panic!("no lines");
        };
        assert_eq!(m.0.len(), 1);
        for empty in [&[1, 0][..], &[3, 0, 0, 0]] {
            let Geometry::MultiPolygon(m) = one(many(&[6], empty), &[1, 1, 0, 0]) else {
                panic!("no polygons");
            };
            assert_eq!(m.0.len(), 1);
        }
        let Geometry::GeometryCollection(nested) = one(vec![7, 1], &[7, 1, 0, 0, 0]) else {
            panic!("no collection");
        };
        assert_eq!(nested.0.capacity(), 1);
        let Geometry::GeometryCollection(two) = one(vec![7, 2], &[0, 0, 0, 0, 0, 0]) else {
            panic!("no collection");
        };
        assert_eq!(two.0.capacity(), 2);
        for empty in [
            &[2, 0][..],
            &[3, 2, 0, 0],
            &[4, 0],
            &[5, 1, 0],
            &[6, 0],
            &[7, 1, 7, 0],
        ] {
            let Geometry::GeometryCollection(m) = one(many(&[7], empty), &[0, 0, 0]) else {
                panic!("no collection");
            };
            assert_eq!(m.0.len(), 1, "{empty:?}");
        }
    }

    #[test]
    fn false_counts_ranges_and_nesting_are_refused() {
        let grid = Grid::for_tiles(14, 4096);
        let huge = |head: &[u8]| {
            let mut b = head.to_vec();
            encode_varint(u64::MAX, &mut b);
            grid.unpack(&b)
        };
        assert_eq!(huge(&[2]), Err(GridError::Count(u64::MAX)));
        assert_eq!(huge(&[4]), Err(GridError::Count(u64::MAX)));
        assert_eq!(huge(&[7]), Err(GridError::Varint));
        assert_eq!(huge(&[0]), Err(GridError::OutOfRange));
        // Off the grid at a line's second vertex, and cut short there.
        let mut off = vec![2, 2, 0, 0];
        encode_varint(u64::MAX, &mut off);
        assert_eq!(grid.unpack(&off), Err(GridError::OutOfRange));
        assert!(grid.span(&off).is_err());
        off.push(0);
        assert_eq!(grid.span(&off), Err(GridError::OutOfRange));
        assert_eq!(grid.unpack(&[3, 0]), Err(GridError::Count(0)));
        assert_eq!(grid.unpack(&[]), Err(GridError::Varint));
        assert_eq!(grid.unpack(&[10]), Err(GridError::Kind(10)));

        let nest = |n: usize| {
            let point = Geometry::Point(point! { x: 1.0, y: 1.0 });
            let g = (0..n).fold(point, |g, _| {
                Geometry::GeometryCollection(GeometryCollection(vec![g]))
            });
            let mut b = Vec::new();
            grid.pack(&mut b, &g);
            grid.unpack(&b)
        };
        assert!(nest(MAX_NESTING_DEPTH + 1).is_ok());
        assert_eq!(nest(MAX_NESTING_DEPTH + 2), Err(GridError::TooDeep));
    }

    /// The bytes themselves, which a file will hold.
    #[test]
    fn the_packed_bytes_are_pinned() {
        let grid = Grid::for_tiles(14, 4096);
        let nw = |x: f64, y: f64| coord! { x: x - HALF_WORLD, y: HALF_WORLD - y };
        let pack = |g: Geometry<f64>| {
            let mut b = Vec::new();
            grid.pack(&mut b, &g);
            b
        };
        let square = polygon![nw(1.0, 1.0), nw(3.0, 1.0), nw(3.0, 100.0), nw(1.0, 1.0)];
        // kind, rings, vertices, (1,1), (+2,0), (0,+99)
        assert_eq!(pack(square.into()), [3, 1, 3, 2, 2, 4, 0, 0, 0xc6, 1]);
        let line = line_string![nw(-1.0, 0.0), nw(0.0, 0.0)];
        assert_eq!(pack(line.into()), [2, 2, 1, 0, 2, 0]);
    }
}
